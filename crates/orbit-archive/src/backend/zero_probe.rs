//! A bounded provider preflight for the user's Prefer PS5 setting.
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    content_range,
    extract::copy_text,
    json::{self, Json},
    release::{Release, text},
    state_lock::OrbitLock,
    transfer_curl::Easy,
    zero_worker::{SubmitError, Worker},
};

const UNAVAILABLE_OPTION: &CStr = /* i18n */ c"This download option is no longer available.";
const UNAVAILABLE_PROBE: &CStr = /* i18n */ c"Source preflight is unavailable.";
const BUSY: &CStr = c"A source check is already running. Try again shortly.";

unsafe extern "C" {
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn provider_supported(release: *const c_void) -> bool;
    fn orbit_backend_test_mode() -> bool;
}

#[derive(Clone, Copy)]
struct Status {
    release_id: [c_char; 24],
    reachable: bool,
}

static WORKER: Worker<Release, Status> = Worker::new(Status {
    release_id: [0; 24],
    reachable: false,
});

struct Probe {
    bytes: usize,
    range: bool,
    total: i64,
}

impl Probe {
    fn collect_header(&mut self, header: &[u8]) {
        if header
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"HTTP/"))
        {
            self.range = false;
            self.bytes = 0;
        }
        if header
            .get(..14)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"Content-Range:"))
            && content_range::parse(&header[14..header.len().min(159)]) == Some([0, 0, self.total])
        {
            self.range = true;
        }
    }

    fn collect_body(&mut self, count: usize) -> usize {
        if count > 1 - self.bytes {
            return 0;
        }
        self.bytes += count;
        count
    }
}

unsafe extern "C" fn header(
    bytes: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    if length != 0 {
        let probe = unsafe { &mut *context.cast::<Probe>() };
        let header = unsafe { std::slice::from_raw_parts(bytes.cast(), length) };
        probe.collect_header(header);
    }
    length
}

unsafe extern "C" fn body(
    _: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    let probe = unsafe { &mut *context.cast::<Probe>() };
    probe.collect_body(length)
}

fn preflight(release: &Release) -> bool {
    if !unsafe { provider_supported(ptr::from_ref(release).cast()) } {
        return false;
    }
    let mut probe = Probe {
        bytes: 0,
        range: false,
        total: release.size,
    };
    let Some(easy) = (unsafe {
        Easy::source_preflight(
            release,
            orbit_backend_test_mode(),
            ptr::from_mut(&mut probe).cast(),
            header,
            body,
        )
    }) else {
        return false;
    };
    easy.perform() == 0
        && easy.status() == 206
        && probe.range
        && probe.bytes == 1
        && easy.content_type().is_none_or(|kind| {
            let bytes = kind.to_bytes();
            ![b"text/html".as_slice(), b"application/json"]
                .into_iter()
                .any(|mime| bytes.windows(mime.len()).any(|part| part == mime))
        })
}

fn run(release: Release, cancel: &AtomicBool) -> Status {
    Status {
        release_id: release.id,
        reachable: !cancel.load(Ordering::SeqCst) && preflight(&release),
    }
}

#[unsafe(no_mangle)]
extern "C" fn zero_probe_start() -> c_int {
    WORKER.start(run)
}

#[unsafe(no_mangle)]
extern "C" fn zero_probe_stop() {
    WORKER.stop();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn zero_probe_request(
    id: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let fail = |code, message: &CStr| {
        unsafe { copy_text(error, capacity, message.to_bytes()) };
        code
    };
    let release = {
        let _lock = OrbitLock::acquire();
        let mut storage = Release::empty();
        let found = unsafe { release_find_into_locked(id, &mut storage) };
        if found.is_null() || !unsafe { source_enabled_locked(found.cast()) } {
            return fail(409, UNAVAILABLE_OPTION);
        }
        unsafe { *found }
    };
    match WORKER.submit(|| {
        (
            release,
            Status {
                release_id: release.id,
                reachable: false,
            },
        )
    }) {
        Ok(()) => 202,
        Err(SubmitError::Unavailable) => fail(503, UNAVAILABLE_PROBE),
        Err(SubmitError::Busy) => fail(409, BUSY),
    }
}

#[unsafe(no_mangle)]
extern "C" fn zero_probe_status() -> *mut Json {
    let (status, checking) = WORKER.status();
    let release_id = text(&status.release_id);
    let state = if checking {
        c"checking"
    } else if release_id.is_empty() {
        c"idle"
    } else {
        c"complete"
    };
    let object = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::add_text(object, c"releaseId", release_id);
        json::add_text(object, c"state", state);
        json::cJSON_AddBoolToObject(object, c"reachable".as_ptr(), status.reachable.into());
    }
    object
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_requires_one_byte_and_exact_range_in_the_final_response() {
        let mut probe = Probe {
            bytes: 0,
            range: false,
            total: 123,
        };
        probe.collect_header(b"content-range: bytes 0-0/123\r\n");
        assert!(probe.range);
        assert_eq!(probe.collect_body(2), 0);
        assert_eq!(probe.collect_body(1), 1);
        assert_eq!(probe.collect_body(1), 0);
        probe.collect_header(b"HTTP/1.1 206 Partial Content\r\n");
        assert!(!probe.range);
        assert_eq!(probe.bytes, 0);
        probe.collect_header(b"Content-Range: bytes 0-1/123\r\n");
        probe.collect_header(b"Content-Range: bytes 0-0/120\r\n");
        assert!(!probe.range);
        probe.collect_header(b"Content-Range: bytes 0-0/123\r\n");
        assert!(probe.range);
    }
}
