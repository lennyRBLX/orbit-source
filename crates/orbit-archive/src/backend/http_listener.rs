use std::ffi::{c_char, c_int, c_uint, c_void};
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::announcements;

unsafe extern "C" {
    fn orbit_http_bind_local() -> bool;
    fn orbit_http_bind_port() -> c_uint;
    fn orbit_http_tune_receive_buffer() -> bool;
    fn orbit_http_fixture_drop_listener() -> bool;
    fn orbit_http_daemon_open(port: u16, loopback: bool) -> *mut c_void;
    fn orbit_http_daemon_fd(daemon: *mut c_void) -> c_int;
    fn orbit_http_daemon_poll(daemon: *mut c_void) -> bool;
    fn orbit_http_daemon_detach(daemon: *mut c_void) -> c_int;
    fn diagnostics_stage(phase: *const c_char, status: *const c_char, result: c_int);
    fn catalog_view_clear();
}

static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static STOPPING: AtomicBool = AtomicBool::new(false);
static RECEIVE_BUFFER: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Copy)]
struct Binding {
    port: u16,
    loopback: bool,
}

impl Binding {
    fn address(self) -> Ipv4Addr {
        if self.loopback {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        }
    }

    fn sockaddr(self) -> libc::sockaddr_in {
        let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        address.sin_family = libc::AF_INET as _;
        address.sin_port = self.port.to_be();
        address.sin_addr.s_addr = u32::from_ne_bytes(self.address().octets());
        address
    }

    fn matches(self, fd: RawFd) -> bool {
        let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of_val(&address) as libc::socklen_t;
        let status = unsafe {
            libc::getsockname(
                fd,
                (&mut address as *mut libc::sockaddr_in).cast(),
                &mut size,
            )
        };
        status == 0
            && c_int::from(address.sin_family) == libc::AF_INET
            && size as usize >= std::mem::size_of::<libc::sockaddr_in>()
            && u16::from_be(address.sin_port) == self.port
            && address.sin_addr.s_addr.to_ne_bytes() == self.address().octets()
    }
}

struct Daemon {
    handle: NonNull<c_void>,
    binding: Binding,
}

// libmicrohttpd runs in external-polling mode. The worker takes exclusive
// ownership before polling and no reference to the daemon survives that move.
unsafe impl Send for Daemon {}

impl Daemon {
    fn open(binding: Binding) -> Option<Self> {
        let handle =
            NonNull::new(unsafe { orbit_http_daemon_open(binding.port, binding.loopback) })?;
        let daemon = Self { handle, binding };
        if let Some(fd) = daemon.listener() {
            tune(fd, unsafe { orbit_http_tune_receive_buffer() });
        }
        Some(daemon)
    }

    fn listener(&self) -> Option<RawFd> {
        let fd = unsafe { orbit_http_daemon_fd(self.handle.as_ptr()) };
        (fd >= 0).then_some(fd)
    }

    fn valid(&self) -> bool {
        self.listener()
            .is_some_and(|fd| listener_valid(fd, self.binding))
    }

    fn poll(&self) -> bool {
        unsafe { orbit_http_daemon_poll(self.handle.as_ptr()) }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Quiesce first. The original descriptor may be gone or reassigned
        // after a network reset, so close it only if it retains our binding.
        let fd = unsafe { orbit_http_daemon_detach(self.handle.as_ptr()) };
        if fd >= 0 && self.binding.matches(fd) {
            unsafe { libc::close(fd) };
        }
    }
}

fn get_option(fd: RawFd, option: c_int) -> io::Result<c_int> {
    let mut value: c_int = 0;
    let mut length = std::mem::size_of_val(&value) as libc::socklen_t;
    let code = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            option,
            (&mut value as *mut c_int).cast(),
            &mut length,
        )
    };
    if code == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn listener_valid(fd: RawFd, binding: Binding) -> bool {
    match get_option(fd, libc::SO_ACCEPTCONN) {
        Ok(accepting) => accepting != 0 && binding.matches(fd),
        // Darwin doesn't implement SO_ACCEPTCONN. The kernel handshake
        // checks the real listener there.
        Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT) => binding.matches(fd),
        Err(_) => false,
    }
}

fn tune(fd: RawFd, increase: bool) {
    let Ok(original) = get_option(fd, libc::SO_RCVBUF) else {
        return;
    };
    if increase {
        for value in [2 * 1024 * 1024, 1024 * 1024, 512 * 1024, 256 * 1024] {
            let value: c_int = value;
            if value <= original {
                break;
            }
            let result = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&value as *const c_int).cast(),
                    std::mem::size_of_val(&value) as libc::socklen_t,
                )
            };
            if result == 0 {
                break;
            }
        }
    }
    RECEIVE_BUFFER.store(
        get_option(fd, libc::SO_RCVBUF).unwrap_or(original),
        Ordering::Relaxed,
    );
}

fn tcp_socket() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn listener_refused(port: u16) -> bool {
    let Ok(socket) = tcp_socket() else {
        return false;
    };
    let fd = socket.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return false;
    }
    let address = Binding {
        port,
        loopback: true,
    }
    .sockaddr();
    let status = unsafe {
        libc::connect(
            fd,
            (&address as *const libc::sockaddr_in).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    if status == 0 {
        return false;
    }
    let error = io::Error::last_os_error().raw_os_error();
    if matches!(error, Some(libc::EINPROGRESS | libc::EWOULDBLOCK)) {
        let mut event = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        return unsafe { libc::poll(&mut event, 1, 50) } > 0
            && get_option(fd, libc::SO_ERROR).is_ok_and(|error| error == libc::ECONNREFUSED);
    }
    // A full backlog and resource exhaustion do not prove the listener is lost.
    error == Some(libc::ECONNREFUSED)
}

fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

fn retry_wait(delay: Duration) {
    let until = Instant::now() + delay;
    while !stopping() {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::park_timeout(remaining);
    }
}

fn recover_stage(recovered: bool) {
    let status = if recovered { c"ok" } else { c"started" };
    unsafe { diagnostics_stage(c"listener-recovery".as_ptr(), status.as_ptr(), 0) };
}

fn worker(initial: Daemon) {
    const FIRST_RETRY: Duration = Duration::from_millis(500);
    if unsafe { orbit_http_fixture_drop_listener() }
        && let Some(fd) = initial.listener()
    {
        unsafe { libc::close(fd) };
    }
    let binding = initial.binding;
    let (mut daemon, mut recovering) = (Some(initial), false);
    let mut retry = FIRST_RETRY;
    let mut next_check = Instant::now();
    let mut refused = 0;
    while !stopping() {
        if daemon.is_none() {
            retry_wait(retry);
            if stopping() {
                break;
            }
            daemon = Daemon::open(binding);
            if daemon.is_none() {
                retry = (retry * 2).min(Duration::from_secs(8));
                continue;
            }
            retry = FIRST_RETRY;
            refused = 0;
            next_check = Instant::now();
        }
        let listener = daemon.as_ref().expect("daemon was opened");
        let now = Instant::now();
        let mut healthy = true;
        if now >= next_check {
            next_check = now + Duration::from_secs(2);
            healthy = listener.valid();
            if healthy {
                refused = if listener_refused(binding.port) {
                    refused + 1
                } else {
                    0
                };
                healthy = refused < 3;
            }
        }
        if healthy && listener.poll() {
            if recovering {
                recover_stage(true);
                recovering = false;
            }
        } else {
            if !recovering {
                recover_stage(false);
                recovering = true;
            }
            daemon = None;
        }
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_http_listener_receive_buffer() -> c_int {
    RECEIVE_BUFFER.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn api_start() -> c_int {
    let mut worker_handle = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if worker_handle.is_some() {
        return -1;
    }
    let binding = Binding {
        port: unsafe { orbit_http_bind_port() } as u16,
        loopback: unsafe { orbit_http_bind_local() },
    };
    let Some(initial) = Daemon::open(binding) else {
        return -1;
    };
    STOPPING.store(false, Ordering::Release);
    match thread::Builder::new()
        .name("Orbit HTTP".into())
        .stack_size(1024 * 1024)
        .spawn(move || worker(initial))
    {
        Ok(thread) => {
            *worker_handle = Some(thread);
            0
        }
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn api_stop() {
    let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(worker_handle) = worker.take() else {
        return;
    };
    STOPPING.store(true, Ordering::Release);
    worker_handle.thread().unpark();
    let _ = worker_handle.join();
    unsafe { catalog_view_clear() };
    announcements::stop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn probes_the_expected_binding_on_a_live_listener() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(listener_valid(
            listener.as_raw_fd(),
            Binding {
                port,
                loopback: true
            }
        ));
        assert!(!listener_refused(port));
        assert!(
            !Binding {
                port,
                loopback: false
            }
            .matches(listener.as_raw_fd())
        );

        assert!(!listener_valid(
            -1,
            Binding {
                port,
                loopback: true
            }
        ));
    }
}
