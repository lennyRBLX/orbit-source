//! Official release checks and the queue-safe service restart handoff.
use std::{
    cmp::Ordering as VersionOrder,
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream},
    os::fd::{FromRawFd, IntoRawFd},
    ptr::{self, NonNull},
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use libc::time_t;

use super::{
    extract::copy_text,
    http_response::Request,
    json::{self, Json},
    public_feed::{loopback_url, orbit_user_agent, running_version},
    queue,
    release::{set, text},
    retry_after::RetryAfter,
    state_lock::OrbitLock,
    transfer_curl::{ResponseBody, update_request},
};

const LATEST_RELEASE: &CStr =
    c"https://api.github.com/repos/lennyRBLX/orbit-store-ps5/releases/latest";
const FIRST_CHECK_DELAY: time_t = 10 * 60;
const AUTO_CHECK_INTERVAL: time_t = 6 * 60 * 60;
const MAX_RELEASE_METADATA: usize = 1024 * 1024;
const UPDATE_NOTIFICATIONS: c_uint = 1 << 4;
const LOADER_PORT: u16 = 9021;
const LOADER_TIMEOUT: Duration = Duration::from_secs(10);
const INVALID_RELEASE: &CStr = /* i18n */ c"Invalid official Orbit release.";
const INTERRUPTED: &CStr = /* i18n */ c"Update interrupted. Try again.";
const START_FAILED: &CStr = /* i18n */
    c"Could not start the update worker. Restart Orbit to retry.";
const SAVE_FAILED: &CStr = /* i18n */ c"Could not save the queue. Orbit has not been stopped.";
const BAD_AUTO: &CStr = /* i18n */ c"Automatic mode is only valid for release checks.";
const BAD_ACTION: &CStr = /* i18n */ c"Unknown update action.";
const UNAVAILABLE: &CStr = /* i18n */ c"Updates are available from Orbit running on your PS5.";
const BUSY: &CStr = /* i18n */ c"An Orbit update is in progress. Wait for it to finish.";
const COOLDOWN: &CStr = /* i18n */ c"Please wait before checking again.";
const CONFIRM: &CStr = /* i18n */ c"Confirm stopping Orbit and pausing downloads first.";
const NO_LOADER: &CStr = /* i18n */ c"Orbit can't restart itself because no ELF loader answers on port 9021. Stop Orbit, then start it from your payload manager.";

#[repr(C)]
struct Runtime {
    instance_id: *const c_char,
    autoboot: bool,
    desktop: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JobView {
    status: [c_char; 24],
    pause: bool,
    resume: bool,
    has_id: bool,
    retry_worker: bool,
}

unsafe extern "C" {
    fn orbit_updates_runtime() -> Runtime;
    fn orbit_updates_job_locked(job: *const c_void) -> JobView;
    fn orbit_updates_write_job_locked(job: *mut c_void, view: *const JobView);
    fn orbit_updates_stop_queue_locked();
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_backend_test_mode() -> bool;
    fn orbit_request_stop();
    fn orbit_restart_after_stop(loader: c_int);
    fn autoboot_saved_version(version: *mut c_char, capacity: usize);
    fn autoboot_saved_image(data: *mut *mut u8, length: *mut usize) -> c_int;
    fn state_save_locked() -> c_int;
    fn notify_wanted(event: c_uint) -> bool;
    fn notify_update(version: *const c_char);
    fn notify_restart_failed();
    fn curl_easy_strerror(code: c_uint) -> *const c_char;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Checking,
    Error,
    Checked,
    Stopping,
    Restarting,
}

impl Phase {
    fn text(self) -> &'static CStr {
        match self {
            Self::Idle => c"idle",
            Self::Checking => c"checking",
            Self::Error => c"error",
            Self::Checked => c"checked",
            Self::Stopping => c"stopping",
            Self::Restarting => c"restarting",
        }
    }
}

struct Update {
    thread: Option<JoinHandle<()>>,
    started: bool,
    busy: bool,
    pending: bool,
    phase: Phase,
    error: [c_char; 256],
    version: [c_char; 64],
    checked: time_t,
    retry_at: time_t,
    check_after: time_t,
    automatic_check_after: time_t,
    background_after: time_t,
    restart_unavailable: bool,
    wake_generation: u64,
}

impl Update {
    fn schedule(&mut self, now: time_t) {
        self.busy = true;
        self.pending = true;
        self.error[0] = 0;
        self.check_after = now.saturating_add(60);
        self.automatic_check_after = now.saturating_add(AUTO_CHECK_INTERVAL);
        self.phase = Phase::Checking;
    }

    fn wake(&mut self) {
        self.wake_generation = self.wake_generation.wrapping_add(1);
        CHANGED.notify_one();
    }

    fn due(&self) -> time_t {
        self.background_after
            .max(self.automatic_check_after)
            .max(self.check_after)
            .max(self.retry_at)
    }
}

static UPDATE: Mutex<Update> = Mutex::new(Update {
    thread: None,
    started: false,
    busy: false,
    pending: false,
    phase: Phase::Idle,
    error: [0; 256],
    version: [0; 64],
    checked: 0,
    retry_at: 0,
    check_after: 0,
    automatic_check_after: 0,
    background_after: 0,
    restart_unavailable: false,
    wake_generation: 0,
});
static CHANGED: Condvar = Condvar::new();
static STOP: AtomicBool = AtomicBool::new(false);

fn update() -> MutexGuard<'static, Update> {
    UPDATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

fn available(runtime: &Runtime) -> bool {
    runtime.autoboot && (!runtime.desktop || unsafe { orbit_backend_test_mode() })
}

fn test_setting(key: &CStr) -> Option<&'static CStr> {
    if !unsafe { orbit_backend_test_mode() } {
        return None;
    }
    let value = unsafe { libc::getenv(key.as_ptr()) };
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
}

fn version_part(bytes: &[u8]) -> Option<u32> {
    if !(1..=6).contains(&bytes.len()) || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(
        bytes
            .iter()
            .fold(0, |part, byte| part * 10 + u32::from(byte - b'0')),
    )
}

fn version_parts(bytes: &[u8]) -> Option<[u32; 5]> {
    let bytes = bytes.strip_prefix(b"v").unwrap_or(bytes);
    let mut split = bytes.splitn(2, |&byte| byte == b'-');
    let mut main = split.next()?.split(|&byte| byte == b'.');
    let major = version_part(main.next()?)?;
    let minor = version_part(main.next()?)?;
    let patch = version_part(main.next()?)?;
    if main.next().is_some() {
        return None;
    }
    let (stable, beta) = match split.next() {
        None => (1, 0),
        Some(suffix) => {
            if let Some(beta) = suffix.strip_prefix(b"beta.") {
                (0, version_part(beta)?)
            } else {
                // Community Fork builds count up after their upstream release.
                (1, version_part(suffix.strip_prefix(b"community.")?)?)
            }
        }
    };
    Some([major, minor, patch, stable, beta])
}

fn compare_version(left: &CStr, right: &CStr) -> c_int {
    let (Some(left), Some(right)) = (
        version_parts(left.to_bytes()),
        version_parts(right.to_bytes()),
    ) else {
        return -2;
    };
    match left.cmp(&right) {
        VersionOrder::Less => -1,
        VersionOrder::Equal => 0,
        VersionOrder::Greater => 1,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_version_compare(left: *const c_char, right: *const c_char) -> c_int {
    compare_version(unsafe { CStr::from_ptr(left) }, unsafe {
        CStr::from_ptr(right)
    })
}

struct Buffer {
    body: ResponseBody,
    retry: time_t,
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    size: usize,
    count: usize,
    ctx: *mut c_void,
) -> usize {
    if STOP.load(Ordering::SeqCst) {
        return 0;
    }
    let buffer = unsafe { &mut *ctx.cast::<Buffer>() };
    unsafe { buffer.body.collect(data, size, count) }.unwrap_or(0)
}

unsafe extern "C" fn header(
    data: *mut c_char,
    size: usize,
    count: usize,
    ctx: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count).filter(|&len| len > 0) else {
        return 0;
    };
    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) };
    if let Some(retry) = RetryAfter::from_header(bytes) {
        let buffer = unsafe { &mut *ctx.cast::<Buffer>() };
        buffer.retry = buffer.retry.max(retry.delay(now()));
    }
    length
}

fn feed_address() -> Option<(CString, &'static CStr)> {
    let Some(base) = test_setting(c"ORBIT_TEST_UPDATE_BASE") else {
        return Some((LATEST_RELEASE.to_owned(), c"https"));
    };
    if !loopback_url(base) || base.count_bytes() + b"/feed".len() >= 512 {
        return None;
    }
    let mut url = base.to_bytes().to_vec();
    url.extend_from_slice(b"/feed");
    CString::new(url).ok().map(|url| (url, c"http"))
}

fn official_version(feed: &Request) -> Result<[c_char; 64], Vec<u8>> {
    let version = feed.text(c"tag_name").to_bytes();
    if unsafe { json::cJSON_IsFalse(feed.field(c"draft")) } == 0
        || unsafe { json::cJSON_IsFalse(feed.field(c"prerelease")) } == 0
        // A stable upstream tag (v1.9.7) or a Community Fork build
        // (v1.9.7-community.10); prerelease tags are not offered.
        || (version.contains(&b'-') && !version.windows(11).any(|part| part == b"-community."))
        || version_parts(version).is_none()
    {
        return Err(INVALID_RELEASE.to_bytes().to_vec());
    }
    let mut stored = [0; 64];
    set(&mut stored, version.strip_prefix(b"v").unwrap_or(version));
    Ok(stored)
}

fn check() -> Result<[c_char; 64], Vec<u8>> {
    let interrupted = || INTERRUPTED.to_bytes().to_vec();
    let (url, protocol) = feed_address().ok_or_else(interrupted)?;
    let mut buffer = Buffer {
        body: ResponseBody::new(MAX_RELEASE_METADATA),
        retry: 0,
    };
    let (result, status) = unsafe {
        update_request(
            &url,
            protocol,
            orbit_user_agent(),
            collect,
            header,
            ptr::from_mut(&mut buffer).cast(),
            &STOP,
        )
    }
    .ok_or_else(interrupted)?;
    if matches!(status, 403 | 429 | 503) {
        update().retry_at = now().saturating_add(buffer.retry.max(60));
    }
    if result != 0 || status != 200 {
        let error = unsafe { CStr::from_ptr(curl_easy_strerror(result)) }.to_string_lossy();
        return Err(
            format!("Release check failed (HTTP {status}, {error}). Try again later.").into_bytes(),
        );
    }
    let body = buffer.body.into_nul_terminated().ok_or_else(interrupted)?;
    let body = CStr::from_bytes_until_nul(&body).expect("response has terminator");
    official_version(&Request::parse(body))
}

fn worker() {
    let mut state = update();
    while !STOP.load(Ordering::SeqCst) {
        if !state.pending {
            // The notification settings lock Orbit state. Do not acquire it under this mutex.
            let generation = state.wake_generation;
            drop(state);
            let wanted = available(&unsafe { orbit_updates_runtime() })
                && unsafe { notify_wanted(UPDATE_NOTIFICATIONS) };
            state = update();
            if state.pending || STOP.load(Ordering::SeqCst) || state.wake_generation != generation {
                continue;
            }
            let current = now();
            let wait = state.due().saturating_sub(current);
            if !wanted || state.busy {
                state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            if wait > 0 {
                // Recheck the wall clock during long cooldowns.
                state = CHANGED
                    .wait_timeout(state, Duration::from_secs(wait.min(60) as u64))
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                continue;
            }
            state.schedule(current);
        }
        state.pending = false;
        drop(state);
        let result = check();
        state = update();
        state.busy = false;
        let announce = match result {
            Ok(version) => {
                state.version = version;
                state.checked = now();
                state.phase = Phase::Checked;
                state.error[0] = 0;
                compare_version(text(&version), running_version()) > 0
            }
            Err(message) => {
                state.phase = Phase::Error;
                set(&mut state.error, &message);
                false
            }
        };
        if announce {
            let version = state.version;
            drop(state);
            unsafe { notify_update(version.as_ptr()) };
            state = update();
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn updates_wake() {
    update().wake();
}

#[unsafe(no_mangle)]
extern "C" fn updates_start() -> c_int {
    let delay = test_setting(c"ORBIT_TEST_UPDATE_DELAY").map_or(FIRST_CHECK_DELAY, |value| {
        time_t::from(unsafe { libc::atoi(value.as_ptr()) })
    });
    let mut state = update();
    if state.thread.is_some() {
        return 0;
    }
    state.background_after = now().saturating_add(delay);
    match thread::Builder::new().stack_size(1024 * 1024).spawn(worker) {
        Ok(thread) => {
            state.thread = Some(thread);
            state.started = true;
            0
        }
        Err(_) => {
            set(&mut state.error, START_FAILED.to_bytes());
            -1
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn updates_stop() {
    let thread = {
        let mut state = update();
        STOP.store(true, Ordering::SeqCst);
        state.wake();
        state.thread.take()
    };
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

fn loader_port() -> Option<u16> {
    if unsafe { orbit_backend_test_mode() } {
        return test_setting(c"ORBIT_TEST_LOADER_PORT")
            .and_then(|value| u16::try_from(unsafe { libc::atoi(value.as_ptr()) }).ok())
            .filter(|&port| port > 0);
    }
    (!unsafe { orbit_updates_runtime() }.desktop).then_some(LOADER_PORT)
}

fn loader_connect() -> Option<TcpStream> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, loader_port()?));
    let socket = TcpStream::connect_timeout(&address, LOADER_TIMEOUT).ok()?;
    socket.set_write_timeout(Some(LOADER_TIMEOUT)).ok()?;
    socket.set_read_timeout(Some(LOADER_TIMEOUT)).ok()?;
    Some(socket)
}

struct SavedImage {
    data: NonNull<u8>,
    length: usize,
}

impl SavedImage {
    fn load() -> Option<Self> {
        let mut data = ptr::null_mut();
        let mut length = 0;
        if unsafe { autoboot_saved_image(&mut data, &mut length) } != 0 {
            return None;
        }
        NonNull::new(data).map(|data| Self { data, length })
    }

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.length) }
    }
}

impl Drop for SavedImage {
    fn drop(&mut self) {
        unsafe { libc::free(self.data.as_ptr().cast()) };
    }
}

fn saved_version() -> [c_char; 64] {
    let mut version = [0; 64];
    unsafe { autoboot_saved_version(version.as_mut_ptr(), version.len()) };
    version
}

fn use_saved_image(has_fallback: bool, saved: &CStr, running: &CStr) -> bool {
    !has_fallback || saved.is_empty() || compare_version(saved, running) >= 0
}

fn send_image(mut loader: TcpStream, image: &[u8]) -> bool {
    if image.is_empty() {
        return false;
    }
    if loader.write_all(image).is_err() {
        // A connection held during shutdown may have been closed by the loader.
        drop(loader);
        let Some(mut retry) = loader_connect() else {
            return false;
        };
        if retry.write_all(image).is_err() {
            return false;
        }
        loader = retry;
    }
    let _ = loader.shutdown(Shutdown::Write);
    let mut ignored = [0; 256];
    while matches!(loader.read(&mut ignored), Ok(count) if count != 0) {}
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn updates_restart_send(
    loader: c_int,
    fallback: *const u8,
    fallback_size: usize,
) -> c_int {
    let fallback = (!fallback.is_null())
        .then(|| unsafe { std::slice::from_raw_parts(fallback, fallback_size) });
    let version = saved_version();
    let saved = use_saved_image(fallback.is_some(), text(&version), running_version())
        .then(SavedImage::load)
        .flatten();
    let bytes = saved
        .as_ref()
        .map(SavedImage::bytes)
        .or(fallback)
        .unwrap_or_default();
    if loader >= 0 && send_image(unsafe { TcpStream::from_raw_fd(loader) }, bytes) {
        0
    } else {
        unsafe { notify_restart_failed() };
        -1
    }
}

fn stop_queue(resume: bool) -> Result<(), ()> {
    let _queue = OrbitLock::acquire();
    let count = unsafe { orbit_queue_action_count() };
    let mut previous = Vec::new();
    previous.try_reserve_exact(count).map_err(|_| ())?;
    for index in 0..count {
        let job = unsafe { orbit_queue_action_at(index) };
        let old = unsafe { orbit_updates_job_locked(job) };
        previous.push((job, old));
        let mut next = old;
        let status = text(&old.status).to_bytes();
        let queued = matches!(status, b"queued" | b"retrying");
        next.resume = resume
            && old.has_id
            && !old.pause
            && (queued || queue::active(status, old.retry_worker));
        if queued {
            set(&mut next.status, b"paused");
        }
        unsafe { orbit_updates_write_job_locked(job, &next) };
    }
    if unsafe { state_save_locked() } != 0 {
        for (job, view) in previous {
            unsafe { orbit_updates_write_job_locked(job, &view) };
        }
        return Err(());
    }
    // Publish pause and stop to transfer workers only after the queue save succeeds.
    for (job, _) in previous {
        let mut current = unsafe { orbit_updates_job_locked(job) };
        if queue::active(text(&current.status).to_bytes(), current.retry_worker) {
            current.pause = true;
            unsafe { orbit_updates_write_job_locked(job, &current) };
        }
    }
    unsafe { orbit_updates_stop_queue_locked() };
    Ok(())
}

fn stop(
    state: &mut Update,
    resume: bool,
    loader: Option<TcpStream>,
) -> Result<(), (c_int, &'static CStr)> {
    stop_queue(resume).map_err(|_| (503, SAVE_FAILED))?;
    if let Some(loader) = loader {
        unsafe { orbit_restart_after_stop(loader.into_raw_fd()) };
    }
    STOP.store(true, Ordering::SeqCst);
    state.phase = if resume {
        Phase::Restarting
    } else {
        Phase::Stopping
    };
    state.wake();
    unsafe { orbit_request_stop() };
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn updates_status() -> *mut Json {
    let runtime = unsafe { orbit_updates_runtime() };
    let saved = if runtime.autoboot {
        saved_version()
    } else {
        [0; 64]
    };
    let saved = text(&saved);
    let running = running_version();
    let activation_needed = !saved.is_empty() && saved != running;
    let state = update();
    let latest = text(&state.version);
    let object = unsafe { json::cJSON_CreateObject() };
    let activation = if state.phase == Phase::Restarting {
        c"restarting"
    } else if activation_needed {
        c"saved"
    } else {
        c"running"
    };
    for (key, value) in [
        (c"runningVersion", running),
        (c"instanceId", unsafe {
            CStr::from_ptr(runtime.instance_id)
        }),
        (c"savedVersion", saved),
        (c"latestVersion", latest),
        (c"phase", state.phase.text()),
        (c"error", text(&state.error)),
        (c"activationState", activation),
    ] {
        unsafe { json::add_text(object, key, value) };
    }
    for (key, value) in [
        (c"available", available(&runtime) && state.started),
        (
            c"updateAvailable",
            state.checked != 0 && compare_version(latest, running) > 0,
        ),
        (c"busy", state.busy),
        (c"restartRequired", activation_needed),
        (
            c"selfRestart",
            loader_port().is_some() && !state.restart_unavailable,
        ),
    ] {
        unsafe { json::cJSON_AddBoolToObject(object, key.as_ptr(), value.into()) };
    }
    for (key, value) in [
        (c"automaticCheckAfter", state.automatic_check_after),
        (c"retryAt", state.retry_at),
        (c"checkedAt", state.checked),
        (c"checkAfter", state.check_after),
    ] {
        unsafe { json::cJSON_AddNumberToObject(object, key.as_ptr(), value as f64) };
    }
    object
}

fn action(input: *const Json) -> Result<(), (c_int, &'static CStr)> {
    let name = unsafe { json::text(input, c"action") }.to_bytes();
    let field = |key: &CStr| unsafe { json::cJSON_GetObjectItemCaseSensitive(input, key.as_ptr()) };
    let is_true = |value| unsafe { json::cJSON_IsTrue(value) } != 0;
    let automatic = field(c"automatic");
    let check = name == b"check";
    if !automatic.is_null()
        && (!check || !is_true(automatic) && unsafe { json::cJSON_IsFalse(automatic) } == 0)
    {
        return Err((400, BAD_AUTO));
    }
    if !matches!(name, b"check" | b"stop" | b"restart") {
        return Err((400, BAD_ACTION));
    }
    let mut state = update();
    if !available(&unsafe { orbit_updates_runtime() }) || !state.started {
        return Err((409, UNAVAILABLE));
    }
    let stopping = STOP.load(Ordering::SeqCst);
    let current = now();
    let cooldown = state.retry_at.max(state.check_after) > current;
    if is_true(automatic)
        && !stopping
        && (state.busy || state.automatic_check_after > current || cooldown)
    {
        return Ok(());
    }
    if state.busy || stopping {
        return Err((409, BUSY));
    }
    if check && cooldown {
        return Err((429, COOLDOWN));
    }
    if !check && !is_true(field(c"confirmed")) {
        return Err((400, CONFIRM));
    }
    match name {
        b"stop" => stop(&mut state, is_true(field(c"resume")), None),
        b"restart" => {
            let Some(loader) = loader_connect() else {
                state.restart_unavailable = true;
                return Err((409, NO_LOADER));
            };
            state.restart_unavailable = false;
            stop(&mut state, true, Some(loader))
        }
        _ => {
            state.schedule(current);
            state.wake();
            Ok(())
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn updates_action(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    match action(input) {
        Ok(()) => 202,
        Err((status, message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            status
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_compare_by_upstream_version_and_prerelease_stage() {
        assert_eq!(compare_version(c"1.9.7-community.30", c"v1.9.7"), 1);
        assert_eq!(compare_version(c"1.9.7-community.11", c"v1.9.7-community.10"), 1);
        assert_eq!(compare_version(c"1.9.7-community.10", c"1.9.7-community.10"), 0);
        assert_eq!(compare_version(c"1.9.8", c"1.9.7-community.99"), 1);
        assert_eq!(compare_version(c"1.9.7-beta.3", c"1.9.7-beta.2"), 1);
        assert_eq!(compare_version(c"1.9.7-beta.30", c"1.9.7-community.1"), -1);
        assert_eq!(compare_version(c"1.10.0", c"1.9.99"), 1);
        for invalid in [
            c"1.2",
            c"1.2.3x",
            c"1.2.3-community.",
            c"1.2.3-community.1234567",
            c"1.2.3.4",
        ] {
            assert_eq!(compare_version(invalid, c"1.2.3"), -2);
        }
    }

    #[test]
    fn restart_uses_current_image_when_saved_is_older_or_unrecognized() {
        assert!(!use_saved_image(true, c"1.9.6", c"1.9.7"));
        assert!(!use_saved_image(true, c"wrong", c"1.9.7"));
        assert!(use_saved_image(true, c"1.9.7-community.3", c"1.9.7"));
        assert!(use_saved_image(true, c"1.9.8", c"1.9.7"));
        assert!(use_saved_image(false, c"1.9.6", c"1.9.7"));
    }
}
