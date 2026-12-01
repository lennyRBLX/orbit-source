use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint},
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
};

use super::{fs, http::lan_address, public_feed::running_version, state_lock::OrbitLock};

const HANDOFF: &CStr = c"restart-handoff";
const HANDOFF_SECONDS: i64 = 30;
const CURL_GLOBAL_DEFAULT: libc::c_long = 3;

#[repr(C)]
pub(super) struct ServiceConfig {
    pub(super) state_directory: *const c_char,
    pub(super) runtime: *const u8,
    pub(super) runtime_size: usize,
    pub(super) worker_stack: usize,
    pub(super) workers: c_uint,
    pub(super) port: c_int,
    pub(super) desktop: bool,
    pub(super) launcher: bool,
}

unsafe extern "C" {
    fn orbit_service_log(message: *const c_char, stderr: bool);
    fn orbit_service_trace(step: *const c_char, status: c_int);
    fn orbit_service_trace_seconds() -> c_uint;
    fn orbit_service_trace_fs(fd: RawFd) -> c_int;
    fn orbit_service_state_fd(fd: RawFd);
    fn orbit_service_configure_signals(callback: extern "C" fn(c_int));
    fn orbit_service_identity() -> bool;
    fn orbit_service_pairing(instance: *const c_char, code: *const c_char);
    fn orbit_service_firmware() -> u32;
    fn orbit_service_launcher_state() -> *const c_char;
    fn orbit_service_launcher_prepare();
    fn orbit_service_launcher_install() -> c_int;
    fn orbit_service_stop_workers();
    fn orbit_service_ready();
    fn orbit_service_clear_catalogue();
    fn random_hex(output: *mut c_char, length: usize);
    fn diagnostics_begin();
    fn diagnostics_stage(phase: *const c_char, status: *const c_char, result: c_int);
    fn catalog_load_cache();
    fn curl_global_init(flags: libc::c_long) -> c_int;
    fn curl_global_cleanup();
    fn state_load() -> c_int;
    fn storage_mark_jobs_locked();
    fn notify_console(message: *const c_char) -> c_int;
    fn autoboot_sync(runtime: *const u8, size: usize) -> c_int;
    fn debrid_start() -> c_int;
    fn archive_account_load();
    fn viking_pass_load();
    fn ntfy_load();
    fn packages_init();
    fn receive_start() -> c_int;
    fn zero_probe_start() -> c_int;
    fn zero_link_start() -> c_int;
    fn links_start() -> c_int;
    fn bundle_start() -> c_int;
    fn api_start() -> c_int;
    fn download_workers_start(count: c_uint, stack: usize) -> c_int;
    fn download_workers_join();
    fn catalog_start() -> c_int;
    fn remote_sources_start() -> c_int;
    fn updates_start() -> c_int;
    fn browser_start() -> c_int;
    fn library_start() -> c_int;
    fn packages_start() -> c_int;
    fn art_start() -> c_int;
    fn power_tick();
    fn receive_stop();
    fn zero_probe_stop();
    fn zero_link_stop();
    fn links_stop();
    fn space_stop();
    fn art_stop();
    fn debrid_stop();
    fn archive_account_clear();
    fn viking_pass_clear();
    fn bundle_stop();
    fn browser_stop();
    fn history_stop();
    fn files_stop();
    fn packages_stop();
    fn library_stop();
    fn updates_stop();
    fn remote_sources_stop();
    fn catalog_stop();
    fn ntfy_stop();
    fn api_stop();
    fn updates_restart_send(loader: c_int, runtime: *const u8, size: usize) -> c_int;
    fn power_finish();
}

static SIGNALLED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static RESTART_LOADER: AtomicI32 = AtomicI32::new(-1);

extern "C" fn stop_signal(_: c_int) {
    SIGNALLED.store(true, Relaxed);
}

#[unsafe(no_mangle)]
extern "C" fn orbit_restart_after_stop(loader: c_int) {
    RESTART_LOADER.store(loader, Relaxed);
}

#[unsafe(no_mangle)]
extern "C" fn orbit_request_stop() {
    STOP_REQUESTED.store(true, Relaxed);
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_is_stopping() -> bool {
    SIGNALLED.load(Relaxed) || STOP_REQUESTED.load(Relaxed)
}

fn log(message: &CStr, stderr: bool) {
    unsafe { orbit_service_log(message.as_ptr(), stderr) };
}

fn perror(label: &CStr, error: &io::Error) {
    let message = CString::new(format!("{}: {error}", label.to_string_lossy()))
        .expect("system error contains no NUL");
    log(&message, true);
}

fn notify(message: &CStr) -> c_int {
    unsafe { notify_console(message.as_ptr()) }
}

fn stage(phase: &CStr, status: &CStr, result: c_int) {
    unsafe { diagnostics_stage(phase.as_ptr(), status.as_ptr(), result) };
}

fn stage_result(phase: &CStr, result: c_int, failed: bool) {
    stage(phase, if failed { c"error" } else { c"ok" }, result);
}

fn start(phase: &CStr, worker: unsafe extern "C" fn() -> c_int, warning: Option<&CStr>) {
    stage(phase, c"started", 0);
    let result = unsafe { worker() };
    stage_result(phase, result, result != 0);
    if result != 0
        && let Some(message) = warning
    {
        log(message, false);
    }
}

fn trace(step: &CStr, result: c_int) {
    unsafe { orbit_service_trace(step.as_ptr(), result) };
}

fn open_directory(path: &CStr) -> io::Result<OwnedFd> {
    if unsafe { libc::mkdir(path.as_ptr(), 0o700) } != 0
        && unsafe { libc::access(path.as_ptr(), libc::F_OK) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    trace(c"main: open state directory", 0);
    let directory = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
    };
    if directory < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(directory) })
}

fn handoff_recent(modified: i64, now: i64) -> bool {
    modified <= now && now.saturating_sub(modified) < HANDOFF_SECONDS
}

fn handoff_pending(dir: RawFd) -> bool {
    fs::metadata(dir, Some(HANDOFF)).is_ok_and(|stamp| {
        stamp.is_file()
            && handoff_recent(stamp.modified.seconds, unsafe {
                libc::time(ptr::null_mut())
            })
    })
}

fn mark_handoff(dir: RawFd) {
    // Create a fresh inode even if the former marker was linked.
    let _ = fs::unlink(dir, HANDOFF, false);
    if let Ok(marker) = fs::open_at(
        dir,
        HANDOFF,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    ) {
        let _ = unsafe { libc::fsync(marker.as_raw_fd()) };
    }
}

fn wait_quarter_second() {
    let quarter = libc::timespec {
        tv_sec: 0,
        tv_nsec: 250_000_000,
    };
    unsafe { libc::nanosleep(&quarter, ptr::null_mut()) };
}

fn lock_instance(fd: RawFd) -> io::Result<()> {
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn lock_busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

fn existing_session(config: &ServiceConfig) -> c_int {
    let synced = unsafe { autoboot_sync(config.runtime, config.runtime_size) };
    unsafe { orbit_service_launcher_install() };
    if !config.runtime.is_null() && synced >= 0 {
        let message = CString::new(format!(
            "Orbit {} saved. The previous session is still running. Stop Orbit, then run the saved payload to apply it.",
            running_version().to_string_lossy()
        )).expect("compiled version contains no NUL");
        log(&message, false);
        notify(&message);
    } else if !config.runtime.is_null() {
        notify(c"Orbit is running, but the replacement could not be fully saved. Retry the update; the current session is unchanged.");
    } else {
        log(
            c"Orbit is already running. Open the Orbit Store icon; the current queue is unchanged.",
            false,
        );
        notify(c"Orbit Store is already running. Open its home-screen icon.");
    }
    0
}

fn initialize() -> bool {
    unsafe { diagnostics_begin() };
    stage(c"startup", c"started", 0);
    stage(c"catalogue-cache", c"started", 0);
    unsafe { catalog_load_cache() };
    stage(c"catalogue-cache", c"ok", 0);
    stage(c"https", c"started", 0);
    let https = unsafe { curl_global_init(CURL_GLOBAL_DEFAULT) };
    trace(c"curl_global_init", https);
    stage_result(c"https", https, https != 0);
    if https != 0 {
        return false;
    }

    stage(c"saved-state", c"started", 0);
    let saved = unsafe { state_load() };
    trace(c"state_load", saved);
    stage_result(c"saved-state", saved, saved != 0);
    if saved != 0 {
        return false;
    }
    let lock = OrbitLock::acquire();
    unsafe { storage_mark_jobs_locked() };
    drop(lock);
    true
}

fn pairing(config: &ServiceConfig) -> CString {
    stage(c"process-identity", c"started", 0);
    if unsafe { orbit_service_identity() } {
        stage(c"process-identity", c"ok", 0);
    } else {
        stage(c"process-identity", c"skipped", 0);
    }
    stage(c"pairing", c"started", 0);
    let mut instance = [0; 33];
    let mut random = [0; 9];
    unsafe { random_hex(instance.as_mut_ptr(), 16) };
    trace(c"main: secure randomness", 0);
    unsafe { random_hex(random.as_mut_ptr(), 4) };
    let value = unsafe { libc::strtoul(random.as_ptr(), ptr::null_mut(), 16) };
    let code = CString::new(format!("{:06}", value % 1_000_000)).expect("decimal pairing code");
    unsafe { orbit_service_pairing(instance.as_ptr(), code.as_ptr()) };

    let mode = if config.desktop {
        "DESKTOP PREVIEW (game transfers disabled)"
    } else {
        "PS5"
    };
    let title = CString::new(format!(
        "Orbit Store {} | {mode} | port {}",
        running_version().to_string_lossy(),
        config.port
    ))
    .expect("compiled version contains no NUL");
    log(&title, false);
    let message = CString::new(format!("Pairing code: {}", code.to_string_lossy()))
        .expect("decimal pairing code");
    log(&message, false);
    stage(c"pairing", c"ok", 0);
    code
}

fn start_listener(handoff: bool) -> c_int {
    trace(c"main: HTTP server", 0);
    stage(c"listener", c"started", 0);
    unsafe {
        debrid_start();
        archive_account_load();
        viking_pass_load();
        ntfy_load();
        packages_init();
        receive_start();
        zero_probe_start();
    }
    let zero_link = unsafe { zero_link_start() };
    stage_result(c"zero-link", zero_link, zero_link != 0);
    if unsafe { links_start() } != 0 {
        log(
            c"Link downloads could not start; the server remains available.",
            false,
        );
    }
    // Get everything must be ready before the listener accepts requests.
    if unsafe { bundle_start() } != 0 {
        log(
            c"Orbit Get everything could not start; the server remains available.",
            false,
        );
    }
    let mut listener = unsafe { api_start() };
    if handoff {
        for _ in 0..40 {
            if listener == 0 {
                break;
            }
            wait_quarter_second();
            listener = unsafe { api_start() };
        }
    }
    stage_result(c"listener", listener, listener != 0);
    listener
}

fn start_workers(config: &ServiceConfig) -> bool {
    stage(c"download-worker", c"started", 0);
    trace(c"main: worker thread", 0);
    let failed = unsafe { download_workers_start(config.workers, config.worker_stack) } != 0;
    stage_result(c"download-worker", if failed { -1 } else { 0 }, failed);
    if failed {
        unsafe {
            orbit_service_stop_workers();
            download_workers_join();
            api_stop();
        }
        return false;
    }

    if config.launcher {
        stage(c"launcher", c"started", 0);
        let launcher = unsafe { orbit_service_launcher_install() };
        stage_result(c"launcher", launcher, launcher < 0);
    }
    if config.launcher || config.desktop {
        stage(c"integrations", c"started", 0);
        let integrations = unsafe { autoboot_sync(config.runtime, config.runtime_size) };
        stage_result(c"integrations", integrations, integrations < 0);
    }

    start(
        c"catalogue",
        catalog_start,
        Some(c"Catalogue refresh could not start; the saved catalogue remains available."),
    );
    let remote = unsafe { remote_sources_start() };
    stage_result(c"remote-refresh", remote, remote != 0);
    start(
        c"updates",
        updates_start,
        Some(c"Orbit update worker could not start; the server remains available."),
    );
    start(c"browser", browser_start, None);
    start(
        c"library",
        library_start,
        Some(c"Library worker could not start; the server remains available."),
    );
    let packages = unsafe { packages_start() };
    stage_result(c"packages", packages, packages != 0);
    start(
        c"artwork",
        art_start,
        Some(c"Artwork workers could not start."),
    );
    true
}

fn ready(config: &ServiceConfig, code: &CStr) {
    unsafe { orbit_service_ready() };
    let endpoint = if let Some(address) = lan_address() {
        format!("http://{address}:{}", config.port)
    } else {
        format!("IP address unavailable; port {}", config.port)
    };
    let launcher = unsafe { CStr::from_ptr(orbit_service_launcher_state()) };
    let description = match launcher.to_bytes() {
        b"ready" => "Open the Orbit Store icon",
        b"error" => "Icon setup failed; server is running",
        _ => "Server ready",
    };
    let ready = CString::new(format!(
        "Orbit Store {endpoint} | Orbit Zero code: {} | {description}",
        code.to_string_lossy()
    ))
    .expect("ready message contains no NUL");
    stage(c"notification", c"started", 0);
    let result = notify(&ready);
    stage_result(c"notification", result, result != 0);
    stage(c"ready", c"ok", 0);
}

fn run() {
    trace(c"main: ready", 0);
    let trace_seconds = unsafe { orbit_service_trace_seconds() };
    for seconds in 0.. {
        if SIGNALLED.load(Relaxed) || (trace_seconds != 0 && seconds >= trace_seconds) {
            break;
        }
        unsafe {
            libc::sleep(1);
            power_tick()
        };
        if STOP_REQUESTED.load(Relaxed) {
            unsafe { libc::sleep(1) }; // Flush the acknowledgement to the browser.
            break;
        }
    }
}

fn shutdown() {
    stage(c"shutdown", c"started", 0);
    // Keep HTTP status reachable until jobs have durable checkpoints.
    unsafe {
        receive_stop();
        zero_probe_stop();
        zero_link_stop();
        links_stop();
        space_stop();
        orbit_service_stop_workers();
        art_stop();
        debrid_stop();
        archive_account_clear();
        viking_pass_clear();
        bundle_stop();
        browser_stop();
        history_stop();
        files_stop();
        packages_stop();
        library_stop();
        updates_stop();
        remote_sources_stop();
        catalog_stop();
        download_workers_join();
        ntfy_stop();
        api_stop();
        curl_global_cleanup();
        orbit_service_clear_catalogue();
    }
    stage(c"shutdown", c"ok", 0);
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_service_run(config: *const ServiceConfig) -> c_int {
    let config = unsafe { &*config };
    let path = unsafe { CStr::from_ptr(config.state_directory) };
    trace(c"main: state directory", 0);
    let directory = match open_directory(path) {
        Ok(directory) => directory,
        Err(error) => {
            perror(c"state directory", &error);
            return 1;
        }
    };
    unsafe { orbit_service_state_fd(directory.as_raw_fd()) };
    if unsafe { orbit_service_trace_fs(directory.as_raw_fd()) } != 0 {
        return 1;
    }

    trace(c"main: open instance lock", 0);
    let lock = match fs::open_at(
        directory.as_raw_fd(),
        c"instance.lock",
        libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW,
        0o600,
    ) {
        Ok(lock) => lock,
        Err(error) => {
            perror(c"Orbit state lock", &error);
            return 1;
        }
    };
    trace(c"main: lock instance", 0);
    let mut locked = lock_instance(lock.as_raw_fd());
    let handoff = handoff_pending(directory.as_raw_fd());
    if handoff {
        for _ in 0..60 {
            if !locked.as_ref().is_err_and(lock_busy) {
                break;
            }
            wait_quarter_second();
            locked = lock_instance(lock.as_raw_fd());
        }
    }
    if let Err(error) = locked {
        drop(lock);
        if lock_busy(&error) {
            return existing_session(config);
        }
        log(c"Orbit state cannot be locked.", true);
        return 1;
    }
    if handoff {
        let _ = fs::unlink(directory.as_raw_fd(), HANDOFF, false);
    }
    if !initialize() {
        log(
            c"Failed to initialize HTTPS or read saved state. Preserving state for recovery.",
            true,
        );
        return 1;
    }

    let code = pairing(config);
    if !config.desktop {
        stage(c"firmware", c"started", 0);
        let firmware = unsafe { orbit_service_firmware() };
        let message =
            CString::new(format!("Firmware raw: 0x{firmware:08x}")).expect("firmware is hex");
        log(&message, false);
        stage(c"firmware", c"ok", 0);
    }
    unsafe {
        orbit_service_launcher_prepare();
        orbit_service_configure_signals(stop_signal)
    };
    if start_listener(handoff) != 0 {
        let message = CString::new(format!(
            "Orbit Store cannot listen on TCP port {}. Check for another service using this port. No launcher changes were made.", config.port
        )).expect("port is decimal");
        log(&message, true);
        notify(&message);
        return 1;
    }
    if !start_workers(config) {
        return 1;
    }

    ready(config, &code);
    run();
    shutdown();
    let loader = RESTART_LOADER.load(Relaxed);
    let loader = if loader >= 0 && SIGNALLED.load(Relaxed) {
        unsafe { libc::close(loader) };
        -1
    } else {
        loader
    };
    if loader >= 0 {
        mark_handoff(directory.as_raw_fd());
    }
    drop(lock);
    drop(directory);
    if loader >= 0 {
        unsafe { updates_restart_send(loader, config.runtime, config.runtime_size) };
    } else if !SIGNALLED.load(Relaxed) {
        unsafe { power_finish() };
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_age_rejects_future_and_expired_markers() {
        assert!(handoff_recent(70, 70));
        assert!(handoff_recent(70, 99));
        assert!(!handoff_recent(70, 100));
        assert!(!handoff_recent(70, 69));
    }
}
