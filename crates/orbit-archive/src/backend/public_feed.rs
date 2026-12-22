// Shared transport and bounded cache reads for Orbit's fixed public feeds.
use std::borrow::Cow;
use std::ffi::{CStr, c_char, c_long, c_void};
use std::fs::File;
use std::io::Read;
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use super::{
    fs, state_file,
    transfer_curl::{ResponseBody, public_feed_request},
};

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
}

struct State<T> {
    current: Option<Arc<T>>,
    checked: Option<libc::time_t>,
    worker: Option<JoinHandle<()>>,
    retry_write: bool,
}

/// Each feed has one independent refresh window and one worker. Readers
/// own a snapshot while building their response outside the state lock.
pub(super) struct Refresh<T>(Mutex<State<T>>);

impl<T: Send + Sync + 'static> Refresh<T> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(State {
            current: None,
            checked: None,
            worker: None,
            retry_write: false,
        }))
    }

    pub(super) fn publish(&self, value: T) -> Arc<T> {
        let value = Arc::new(value);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .current = Some(Arc::clone(&value));
        value
    }

    pub(super) fn poll(
        &'static self,
        name: &'static str,
        now: libc::time_t,
        interval: libc::time_t,
        initial: impl FnOnce() -> T,
        refresh: impl FnOnce(Arc<T>, bool) -> Option<T> + Send + 'static,
    ) -> (Arc<T>, bool) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.worker.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(worker) = state.worker.take()
        {
            let _ = worker.join();
        }
        let current = state
            .current
            .get_or_insert_with(|| Arc::new(initial()))
            .clone();
        let due = state
            .checked
            .is_none_or(|checked| now < checked || now.saturating_sub(checked) >= interval);
        if state.worker.is_none() && due {
            let previous = Arc::clone(&current);
            let first = state.checked.is_none();
            state.checked = Some(now);
            state.worker = thread::Builder::new()
                .name(name.into())
                .stack_size(1024 * 1024)
                .spawn(move || {
                    if let Some(next) = refresh(previous, first) {
                        self.publish(next);
                    }
                })
                .ok();
        }
        (current, state.worker.is_some())
    }

    /// Only the refresh worker writes this feed. A failed directory sync can
    /// leave matching bytes visible, so retry that write even on a byte hit.
    pub(super) fn persist(&self, dir: RawFd, name: &CStr, temp: &CStr, bytes: &[u8]) {
        let retry = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retry_write;
        if !retry && read_cache(dir, name, bytes.len()).as_deref() == Some(bytes) {
            return;
        }
        let failed = state_file::replace_and_sync(dir, name, temp, bytes).is_err();
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retry_write = failed;
    }

    pub(super) fn stop(&self) {
        // The listener is quiescent. Let a worker publish before joining it.
        let worker = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .worker
            .take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

pub(super) fn running_version() -> &'static CStr {
    CStr::from_bytes_with_nul(concat!(env!("ORBIT_BACKEND_VERSION"), "\0").as_bytes())
        .expect("compiled version contains no NUL")
}

pub(super) fn orbit_user_agent() -> &'static CStr {
    CStr::from_bytes_with_nul(
        concat!("Orbit-Store/", env!("ORBIT_BACKEND_VERSION"), "\0").as_bytes(),
    )
    .expect("compiled version contains no NUL")
}

pub(super) fn read_cache(directory: RawFd, name: &CStr, limit: usize) -> Option<Vec<u8>> {
    let (fd, _) = fs::open_regular_at(directory, name).ok()?;
    let mut bytes = Vec::new();
    File::from(fd)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

pub(super) fn loopback_url(fixture: &CStr) -> bool {
    let Some(authority) = fixture.to_bytes().strip_prefix(b"http://127.0.0.1:") else {
        return false;
    };
    authority
        .split(|byte| matches!(byte, b'/' | b'?' | b'#'))
        .next()
        .and_then(|port| std::str::from_utf8(port).ok())
        .and_then(|port| port.parse::<u16>().ok())
        .is_some_and(|port| port != 0)
}

fn address<'a>(url: &'a CStr, test_env: &CStr) -> (Cow<'a, CStr>, &'static CStr) {
    if unsafe { orbit_backend_test_mode() } {
        let fixture = unsafe { libc::getenv(test_env.as_ptr()) };
        if !fixture.is_null() {
            let fixture = unsafe { CStr::from_ptr(fixture) };
            if loopback_url(fixture) {
                return (Cow::Owned(fixture.to_owned()), c"http");
            }
        }
    }
    (Cow::Borrowed(url), c"https")
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    size: usize,
    count: usize,
    ctx: *mut c_void,
) -> usize {
    let body = unsafe { &mut *ctx.cast::<ResponseBody>() };
    unsafe { body.collect(data, size, count) }.unwrap_or(0)
}

pub(super) fn fetch(url: &CStr, test_env: &CStr, limit: usize) -> (c_long, Vec<u8>) {
    let (url, protocols) = address(url, test_env);
    let mut body = ResponseBody::new(limit);
    let status = unsafe {
        public_feed_request(
            &url,
            protocols,
            orbit_user_agent(),
            collect,
            std::ptr::from_mut(&mut body).cast(),
        )
    };
    (status, body.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

    #[test]
    fn feed_cache_skips_identical_bytes_and_recovers_after_write_failure() {
        let folder = tempfile::tempdir().unwrap();
        let directory = File::open(folder.path()).unwrap();
        let dir = directory.as_raw_fd();
        let feed = Refresh::<()>::new();
        let name = c"funding.yml";
        let temp = c"funding.yml.tmp";
        let path = folder.path().join("funding.yml");
        let staged = folder.path().join("funding.yml.tmp");
        let original = b"github: user1";
        let changed = b"github: user2";
        feed.persist(dir, name, temp, original);
        let first = File::open(&path).unwrap();
        feed.persist(dir, name, temp, original);
        assert_eq!(
            first.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );

        // A blocked staging path leaves the original intact. A later refresh
        // must publish the same-length edit and repair a removed cache file.
        std::fs::create_dir(&staged).unwrap();
        feed.persist(dir, name, temp, changed);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir(&staged).unwrap();
        feed.persist(dir, name, temp, changed);
        assert_eq!(std::fs::read(&path).unwrap(), changed);
        std::fs::remove_file(&path).unwrap();
        feed.persist(dir, name, temp, changed);
        assert_eq!(std::fs::read(&path).unwrap(), changed);
    }
}
