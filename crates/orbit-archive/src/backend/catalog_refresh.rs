use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::ptr::{self, NonNull};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::{
    catalog_index::{
        self, catalog_archive_count_locked, catalog_archive_decode, catalog_archive_free,
        catalog_archive_matches_locked, catalog_archive_replace_locked,
    },
    catalog_wire::{self, Manifest, Wire},
    fs,
    json::{self, Json},
    retry_after::RetryAfter,
    state_file,
    transfer_curl::{Easy, ResponseBody},
};

use super::state_lock::OrbitLock;
use crate::catalog_wire::{COMPRESSED_LIMIT, MANIFEST_LIMIT, PART_NAMES};

const FILES: usize = PART_NAMES.len() + 1;
const CACHE_HEADER: usize = 8 + 4 * FILES;
const CACHE_LIMIT: usize = CACHE_HEADER + MANIFEST_LIMIT + (FILES - 1) * COMPRESSED_LIMIT;
const CACHE_MAGIC: &[u8; 8] = b"ORBITPB1";
const CACHE_NAME: &CStr = c"catalogue.pb.cache";
const CONNECT_ERROR: &str = "Could not connect to the catalogue.";
const CACHE_ERROR: &str = "The saved catalogue could not be read.";
const INVALID: &str = "The catalogue files are invalid or belong to different revisions.";
const SAVE_ERROR: &str = "Could not save the new catalogue.";

const FEED_URL: &CStr =
    c"https://raw.githubusercontent.com/lennyRBLX/orbit-store-ps5/main/data/manifest.json";

unsafe extern "C" {
    fn orbit_queue_stopping() -> bool;
    fn orbit_queue_action_count() -> usize;
    fn state_save_locked() -> c_int;
    fn orbit_backend_test_mode() -> bool;
    fn orbit_catalog_startup_complete() -> bool;
    fn orbit_catalog_desktop_url() -> *const c_char;
    fn orbit_catalog_user_agent() -> *const c_char;
    fn orbit_catalog_revision_locked() -> u32;
    fn orbit_state_dir() -> RawFd;
}

fn feed_url() -> Option<CString> {
    let desktop = unsafe { orbit_catalog_desktop_url() };
    if !desktop.is_null() {
        let desktop = unsafe { CStr::from_ptr(desktop) };
        if !desktop.is_empty() {
            return Some(desktop.to_owned());
        }
    }
    if !unsafe { orbit_backend_test_mode() } {
        return Some(FEED_URL.to_owned());
    }
    let configured = std::env::var_os("ORBIT_TEST_CATALOG_MANIFEST_URL")
        .or_else(|| std::env::var_os("ORBIT_TEST_CATALOG_URL"))?;
    let url = configured.as_os_str().as_bytes();
    (url.starts_with(b"http://127.0.0.1:") && !url.iter().any(|&byte| matches!(byte, b'?' | b'#')))
        .then(|| CString::new(url).ok())
        .flatten()
}

fn decode(manifest: &Manifest, parts: [&[u8]; FILES]) -> Option<Archive> {
    let files = parts.map(Wire::from_slice);
    NonNull::new(unsafe { catalog_archive_decode(&files, manifest) }).map(Archive)
}

struct Archive(NonNull<catalog_index::Archive>);
impl Archive {
    fn publish(self) {
        let old = {
            let _orbit = OrbitLock::acquire();
            let mut state = catalog_state();
            if orbit_catalog_worker_stopped() || unsafe { orbit_queue_stopping() } {
                return;
            }
            let raw = self.0.as_ptr();
            std::mem::forget(self);
            let old = unsafe { catalog_archive_replace_locked(raw) };
            state.cached = true;
            state.updated = now();
            old
        };
        unsafe { catalog_archive_free(old) };
    }
}
impl Drop for Archive {
    fn drop(&mut self) {
        unsafe { catalog_archive_free(self.0.as_ptr()) };
    }
}

struct Download {
    body: ResponseBody,
    retry: libc::time_t,
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    size: usize,
    count: usize,
    buffer: *mut c_void,
) -> usize {
    let buffer = unsafe { &mut *buffer.cast::<Download>() };
    unsafe { buffer.body.collect(data, size, count) }.unwrap_or(0)
}

unsafe extern "C" fn header(
    data: *mut c_char,
    size: usize,
    count: usize,
    buffer: *mut c_void,
) -> usize {
    let Some(len) = size.checked_mul(count).filter(|&len| len != 0) else {
        return 0;
    };
    let header = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
    if let Some(retry) = RetryAfter::from_header(header) {
        let buffer = unsafe { &mut *buffer.cast::<Download>() };
        buffer.retry = buffer.retry.max(retry.delay(now()).min(7 * 86_400));
    }
    len
}

unsafe extern "C" fn progress(_: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    c_int::from(orbit_catalog_worker_stopped() || unsafe { orbit_queue_stopping() })
}

fn fetch(
    transport: &Easy,
    url: &CStr,
    limit: usize,
    local: bool,
    retry: &mut libc::time_t,
) -> Result<Vec<u8>, String> {
    let mut buffer = Download {
        body: ResponseBody::new(limit),
        retry: 0,
    };
    let (ok, status) =
        unsafe { transport.catalogue_fetch(url, limit as i64, ptr::from_mut(&mut buffer).cast()) };
    *retry = (*retry).max(buffer.retry);
    let expected_status = if local { 0 } else { 200 };
    let body = buffer.body.into_bytes();
    if ok && status == expected_status && !body.is_empty() {
        return Ok(body);
    }
    Err(if local {
        CACHE_ERROR.into()
    } else if status == 0 {
        CONNECT_ERROR.into()
    } else {
        format!("Could not download the catalogue (HTTP {status}).")
    })
}

fn write_cache(dir: RawFd, parts: [&[u8]; FILES]) -> io::Result<()> {
    let mut header = [0; CACHE_HEADER];
    let (magic, lengths) = header.split_at_mut(CACHE_MAGIC.len());
    magic.copy_from_slice(CACHE_MAGIC);
    for (field, part) in lengths.chunks_exact_mut(4).zip(parts) {
        let length = u32::try_from(part.len()).map_err(io::Error::other)?;
        field.copy_from_slice(&length.to_le_bytes());
    }
    let mut slices = [&header[..]; FILES + 1];
    slices[1..].copy_from_slice(&parts);
    state_file::replace_parts_and_sync(dir, CACHE_NAME, c"catalogue.pb.new", &slices)
}

fn cache_parts(bytes: &[u8]) -> Option<[&[u8]; FILES]> {
    let lengths = bytes.get(8..CACHE_HEADER)?;
    if !bytes.starts_with(CACHE_MAGIC) {
        return None;
    }
    let mut rest = &bytes[CACHE_HEADER..];
    let mut parts = [&[][..]; FILES];
    for (part, length) in parts.iter_mut().zip(lengths.as_chunks::<4>().0) {
        let length = u32::from_le_bytes(*length) as usize;
        if length == 0 || length > rest.len() {
            return None;
        }
        (*part, rest) = rest.split_at(length);
    }
    rest.is_empty().then_some(parts)
}

fn load_cache(dir: RawFd) -> io::Result<Option<Archive>> {
    let Some(bytes) = fs::read_snapshot(dir, CACHE_NAME, CACHE_HEADER..=CACHE_LIMIT, false)? else {
        return Ok(None);
    };
    let parts = cache_parts(&bytes).ok_or_else(|| io::Error::other(CACHE_ERROR))?;
    catalog_wire::read_manifest(parts[0])
        .and_then(|manifest| decode(&manifest, parts))
        .map(Some)
        .ok_or_else(|| io::Error::other(CACHE_ERROR))
}

fn load_remote(url: &CStr, dir: RawFd, retry: &mut libc::time_t) -> Result<(), String> {
    let url_bytes = url.to_bytes();
    let local = url_bytes.starts_with(b"file:///");
    let separator = url_bytes
        .iter()
        .rposition(|&byte| byte == b'/')
        .ok_or(CONNECT_ERROR)?;
    let prefix = &url_bytes[..=separator];
    if prefix.len() + 64 >= 2048 {
        return Err(CONNECT_ERROR.into());
    }
    let protocols = if local {
        c"file"
    } else if unsafe { orbit_backend_test_mode() } {
        c"http"
    } else {
        c"https"
    };
    let agent = unsafe { CStr::from_ptr(orbit_catalog_user_agent()) };
    let transport =
        Easy::catalogue(protocols, agent, collect, header, progress).ok_or(CONNECT_ERROR)?;
    let raw_manifest = fetch(&transport, url, MANIFEST_LIMIT, local, retry)?;
    let manifest = catalog_wire::read_manifest(&raw_manifest).ok_or(INVALID)?;
    let current = {
        let _orbit = OrbitLock::acquire();
        if unsafe { catalog_archive_matches_locked(&manifest) } {
            return Ok(());
        }
        unsafe { orbit_catalog_revision_locked() }
    };
    if manifest.revision <= current {
        return Err(if manifest.revision < current {
            "The server returned an older catalogue revision."
        } else {
            "The server changed the catalogue without advancing its revision."
        }
        .into());
    }

    let mut files = [raw_manifest, Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for (index, (filename, length)) in PART_NAMES.into_iter().zip(manifest.lengths()).enumerate() {
        let mut url = prefix.to_vec();
        url.extend_from_slice(filename.as_bytes());
        let url = CString::new(url).map_err(|_| CONNECT_ERROR)?;
        files[index + 1] = fetch(&transport, &url, length, local, retry)?;
    }
    let files = std::array::from_fn(|index| files[index].as_slice());
    let archive = decode(&manifest, files).ok_or(INVALID)?;
    if !save_queue() || write_cache(dir, files).is_err() {
        return Err(SAVE_ERROR.into());
    }
    archive.publish();
    Ok(())
}

fn save_queue() -> bool {
    let _orbit = OrbitLock::acquire();
    !orbit_catalog_worker_stopped()
        && !unsafe { orbit_queue_stopping() }
        && unsafe { orbit_queue_action_count() == 0 || state_save_locked() == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, os::fd::AsRawFd};

    #[test]
    fn cache_round_trip_rejects_truncation_and_trailing_data() {
        let directory = tempfile::tempdir().unwrap();
        let fd = File::open(directory.path()).unwrap();
        let parts: [&[u8]; FILES] = [b"manifest", b"one", b"two", b"three", b"four"];
        write_cache(fd.as_raw_fd(), parts).unwrap();
        let mut bytes = std::fs::read(directory.path().join("catalogue.pb.cache")).unwrap();
        // The sliced writer must preserve every byte of the previous format.
        let mut expected = b"ORBITPB1".to_vec();
        for part in parts {
            expected.extend_from_slice(&(part.len() as u32).to_le_bytes());
        }
        expected.extend(parts.concat());
        assert_eq!(bytes, expected);
        assert_eq!(cache_parts(&bytes), Some(parts));

        // A blocked staging path leaves the last good catalogue readable.
        std::fs::create_dir(directory.path().join("catalogue.pb.new")).unwrap();
        assert!(write_cache(fd.as_raw_fd(), [b"different"; FILES]).is_err());
        assert_eq!(
            std::fs::read(directory.path().join("catalogue.pb.cache")).unwrap(),
            bytes
        );

        assert!(cache_parts(&bytes[..bytes.len() - 1]).is_none());
        bytes.push(0);
        assert!(cache_parts(&bytes).is_none());
    }
}

#[derive(Default)]
struct Timing {
    failures: u32,
    checked: libc::time_t,
    check_after: libc::time_t,
    startup_retry_at: libc::time_t,
    next_check: libc::time_t,
}

impl Timing {
    const EMPTY: Self = Self {
        failures: 0,
        checked: 0,
        check_after: 0,
        startup_retry_at: 0,
        next_check: 0,
    };

    fn record(&mut self, now: libc::time_t, retry: libc::time_t, ok: bool, skip_cooldown: bool) {
        self.checked = now;
        self.failures = if ok { 0 } else { (self.failures + 1).min(9) };
        let delay = if ok {
            6 * 60 * 60
        } else {
            15 << (self.failures - 1)
        };
        self.next_check = now.saturating_add(delay.max(retry));
        self.check_after = if skip_cooldown {
            0
        } else {
            now.saturating_add(retry.max(60))
        };
        self.startup_retry_at = if skip_cooldown {
            0
        } else {
            now.saturating_add(retry.max(5))
        };
    }
}

struct CatalogState {
    thread: Option<JoinHandle<()>>,
    started: bool,
    pending: bool,
    busy: bool,
    cached: bool,
    timing: Timing,
    updated: libc::time_t,
    error: CString,
}

static CATALOG: LazyLock<Mutex<CatalogState>> = LazyLock::new(|| {
    Mutex::new(CatalogState {
        thread: None,
        started: false,
        pending: false,
        busy: false,
        cached: false,
        timing: Timing::EMPTY,
        updated: 0,
        error: CString::default(),
    })
});
static CHANGED: Condvar = Condvar::new();
static STOP: AtomicBool = AtomicBool::new(false);

fn catalog_state() -> MutexGuard<'static, CatalogState> {
    CATALOG.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> libc::time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_catalog_worker_stopped() -> bool {
    STOP.load(Ordering::Acquire)
}

#[unsafe(no_mangle)]
extern "C" fn catalog_load_cache() {
    match load_cache(unsafe { orbit_state_dir() }) {
        Ok(Some(archive)) => archive.publish(),
        Ok(None) => (),
        Err(_) => catalog_state().error = CString::from(c"The saved catalogue could not be read."),
    }
}

fn worker(url: CString, directory: RawFd, skip_cooldown: bool) {
    let mut state = catalog_state();
    while !orbit_catalog_worker_stopped() {
        let wait_seconds = state.timing.next_check.saturating_sub(now());
        if !state.pending && wait_seconds > 0 {
            // Recheck the wall clock if it changes during a long timed wait.
            let wait = Duration::from_secs(wait_seconds.min(60) as u64);
            state = CHANGED
                .wait_timeout(state, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        state.pending = false;
        state.busy = true;
        drop(state);
        let mut retry = 0;
        let result = load_remote(&url, directory, &mut retry);
        state = catalog_state();
        state
            .timing
            .record(now(), retry, result.is_ok(), skip_cooldown);
        state.error = result
            .err()
            .and_then(|error| CString::new(error).ok())
            .unwrap_or_default();
        state.busy = false;
    }
}

#[unsafe(no_mangle)]
extern "C" fn catalog_start() -> c_int {
    let Some(url) = feed_url() else {
        return 0;
    };
    let mut state = catalog_state();
    if state.started || orbit_catalog_worker_stopped() {
        return 0;
    }
    let directory = unsafe { orbit_state_dir() };
    let skip_cooldown = unsafe { orbit_backend_test_mode() }
        && std::env::var_os("ORBIT_TEST_CATALOG_NO_COOLDOWN").is_some();
    match thread::Builder::new()
        .name("catalogue refresh".into())
        .stack_size(1024 * 1024)
        .spawn(move || worker(url, directory, skip_cooldown))
    {
        Ok(thread) => {
            state.thread = Some(thread);
            state.started = true;
            0
        }
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn catalog_stop() {
    let join = {
        let mut state = catalog_state();
        STOP.store(true, Ordering::Release);
        CHANGED.notify_one();
        state.thread.take()
    };
    if let Some(thread) = join {
        let _ = thread.join();
    }
    let old = {
        let _orbit = OrbitLock::acquire();
        unsafe { catalog_archive_replace_locked(ptr::null_mut()) }
    };
    unsafe { catalog_archive_free(old) };
}

#[unsafe(no_mangle)]
extern "C" fn catalog_status() -> *mut Json {
    let out = unsafe { json::cJSON_CreateObject() };
    // When a snapshot needs both locks, take the native archive lock first.
    let _orbit = OrbitLock::acquire();
    let state = catalog_state();
    let revision = unsafe { orbit_catalog_revision_locked() };
    let number =
        |key: &CStr, value| unsafe { json::cJSON_AddNumberToObject(out, key.as_ptr(), value) };
    let flag = |key: &CStr, value| unsafe {
        json::cJSON_AddBoolToObject(out, key.as_ptr(), c_int::from(value))
    };
    flag(c"available", state.started);
    flag(c"busy", state.busy || state.pending);
    flag(c"cached", state.cached);
    number(c"revision", f64::from(revision));
    number(c"feedVersion", f64::from(revision != 0));
    number(c"gameCount", catalog_archive_count_locked(false) as f64);
    number(c"addonCount", catalog_archive_count_locked(true) as f64);
    number(c"checkedAt", state.timing.checked as f64);
    number(c"updatedAt", state.updated as f64);
    number(c"checkAfter", state.timing.check_after as f64);
    number(c"nextCheck", state.timing.next_check as f64);
    unsafe { json::add_text(out, c"error", &state.error) };
    out
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_startup_json_locked(out: *mut Json) {
    let state = catalog_state();
    let phase = if state.cached || feed_url().is_none() {
        c"ready"
    } else if !unsafe { orbit_catalog_startup_complete() }
        || state.busy
        || state.pending
        || (state.started && state.timing.checked == 0)
    {
        c"loading"
    } else {
        let error = if state.error.is_empty() {
            c"Catalogue refresh is unavailable."
        } else {
            &state.error
        };
        unsafe {
            json::add_text(out, c"catalogueStartupError", error);
            json::cJSON_AddBoolToObject(
                out,
                c"catalogueRetryAvailable".as_ptr(),
                c_int::from(state.started),
            );
        }
        c"failed"
    };
    unsafe { json::add_text(out, c"catalogueStartup", phase) };
}

fn request_refresh(error: *mut c_char, capacity: usize, startup_only: bool) -> c_int {
    let mut state = catalog_state();
    let deadline = if startup_only {
        state.timing.startup_retry_at
    } else {
        state.timing.check_after
    };
    let (status, message) = if !state.started
        || orbit_catalog_worker_stopped()
        || unsafe { orbit_queue_stopping() }
        || (startup_only && (state.cached || state.timing.checked == 0))
    {
        (409, c"Catalogue refresh is unavailable.")
    } else if state.busy || state.pending {
        (409, c"The catalogue is already refreshing.")
    } else if now() < deadline {
        (429, c"Please wait before refreshing the catalogue again.")
    } else {
        state.pending = true;
        state.error = CString::default();
        CHANGED.notify_one();
        return 202;
    };
    if capacity != 0 {
        let count = message.to_bytes().len().min(capacity - 1);
        unsafe {
            error.copy_from_nonoverlapping(message.as_ptr(), count);
            error.add(count).write(0);
        }
    }
    status
}

#[unsafe(no_mangle)]
extern "C" fn catalog_refresh(error: *mut c_char, capacity: usize) -> c_int {
    request_refresh(error, capacity, false)
}

#[unsafe(no_mangle)]
extern "C" fn catalog_retry_startup(error: *mut c_char, capacity: usize) -> c_int {
    request_refresh(error, capacity, true)
}
