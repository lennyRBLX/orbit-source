use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    extract::copy_text,
    release::{Release, set, text},
    transfer_curl::Easy,
    transfer_http::{Response, page_content, strong_etag},
    transfer_validation::orbit_transfer_no_answer,
};

type Transfer = c_void;

#[repr(u32)]
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Range = 0,
    Capture = 1,
    Link = 2,
}

#[repr(C)]
pub(super) struct State {
    pub(super) response: *mut Response,
    pub(super) written: i64,
    pub(super) probe: bool,
    pub(super) guarded: bool,
    pub(super) verified: bool,
}

#[repr(C)]
pub(super) struct LinkProbe {
    pub(super) size: i64,
    pub(super) etag: [c_char; 256],
    pub(super) modified: [c_char; 128],
    pub(super) disposition: [c_char; 512],
    pub(super) final_url: [c_char; 2048],
}

unsafe extern "C" {
    fn orbit_transfer_probe_alloc(
        owner: *const Transfer,
        release: *mut Release,
        cancel: *const AtomicBool,
        mode: Kind,
    ) -> *mut Transfer;
    fn orbit_transfer_probe_free(transfer: *mut Transfer);
    fn orbit_transfer_probe_state(transfer: *mut Transfer) -> State;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn link_url_allowed(url: *const c_char) -> bool;
    fn curl_getdate(text: *const c_char, now: *const libc::time_t) -> libc::time_t;
    fn curl_easy_strerror(code: c_uint) -> *const c_char;
}

struct Probe(NonNull<Transfer>);

impl Probe {
    fn new(
        owner: *const Transfer,
        release: *mut Release,
        cancel: *const AtomicBool,
        kind: Kind,
    ) -> Option<Self> {
        NonNull::new(unsafe { orbit_transfer_probe_alloc(owner, release, cancel, kind) }).map(Self)
    }

    fn ptr(&self) -> *mut Transfer {
        self.0.as_ptr()
    }

    fn state(&self) -> State {
        unsafe { orbit_transfer_probe_state(self.ptr()) }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        unsafe { orbit_transfer_probe_free(self.ptr()) };
    }
}

fn curl_error(code: c_uint) -> &'static CStr {
    unsafe { CStr::from_ptr(curl_easy_strerror(code)) }
}

fn date_valid(value: &CStr) -> bool {
    !value.is_empty() && unsafe { curl_getdate(value.as_ptr(), ptr::null()) } >= 0
}

fn identity(owner: &mut Response, probe: &Response, length: i64) {
    owner.status = probe.status;
    owner.length = length;
    owner.etag = probe.etag;
    owner.modified = probe.modified;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeCheck {
    Accepted,
    Unsupported,
    LocalFailure,
    NoAnswer,
    TransportFailure,
    HttpFailure,
}

impl RangeCheck {
    fn code(self) -> c_int {
        match self {
            Self::Accepted => 1,
            Self::Unsupported => 0,
            Self::NoAnswer => -2,
            Self::LocalFailure | Self::TransportFailure | Self::HttpFailure => -1,
        }
    }

    fn failure(response: &Response, code: c_uint) -> Self {
        if response.status != 0 {
            Self::HttpFailure
        } else if response.error[0] == 0 && orbit_transfer_no_answer(code) {
            Self::NoAnswer
        } else {
            Self::TransportFailure
        }
    }

    fn banned(self, cancel: Option<&AtomicBool>, check: impl FnOnce() -> bool) -> bool {
        matches!(self, Self::Unsupported | Self::HttpFailure)
            && !cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
            && check()
    }
}

fn range_support(owner: *mut Transfer, conditions: *mut c_void, result: &mut c_uint) -> RangeCheck {
    range_check(owner, conditions, result, false)
}

/// A one-byte GET in place of HEAD. Presigned storage URLs (S3 and similar)
/// are signed for GET only and answer HEAD with 403, so the file identity is
/// read from the ranged response instead.
pub(super) fn range_identity(owner: *mut Transfer, result: &mut c_uint) -> c_int {
    range_check(owner, ptr::null_mut(), result, true).code()
}

fn range_check(
    owner: *mut Transfer,
    conditions: *mut c_void,
    result: &mut c_uint,
    record: bool,
) -> RangeCheck {
    let owner_state = unsafe { orbit_transfer_probe_state(owner) };
    let Some(probe) = Probe::new(owner, ptr::null_mut(), ptr::null(), Kind::Range) else {
        set(
            unsafe { &mut (*owner_state.response).error },
            b"Could not initialize range check.",
        );
        return RangeCheck::LocalFailure;
    };
    let Some(easy) = Easy::new(probe.ptr()) else {
        set(
            unsafe { &mut (*owner_state.response).error },
            b"Could not initialize range check.",
        );
        return RangeCheck::LocalFailure;
    };
    easy.range(0, 1, conditions);
    easy.timeout(30);
    *result = easy.perform();
    drop(easy);

    let state = probe.state();
    let response = unsafe { &*state.response };
    let owner = unsafe { &mut *owner_state.response };
    if response.unsupported_range {
        if record || (owner_state.probe && owner_state.verified) {
            identity(owner, response, response.length);
        }
        *result = 0;
        return RangeCheck::Unsupported;
    }
    if *result == 0 && response.accepted && state.written == 1 {
        if record || (owner_state.probe && owner_state.guarded) {
            identity(owner, response, response.total);
        }
        return RangeCheck::Accepted;
    }
    owner.status = response.status;
    owner.challenge = response.challenge;
    owner.kind = response.kind;
    owner.retry_at = response.retry_at;
    if response.error[0] != 0 {
        owner.error = response.error;
    } else {
        let message = format!(
            "Range check failed (HTTP {}, {}).",
            response.status,
            curl_error(*result).to_string_lossy()
        );
        set(&mut owner.error, message.as_bytes());
    }
    RangeCheck::failure(response, *result)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_range_support(
    owner: *mut Transfer,
    conditions: *mut c_void,
    result: *mut c_uint,
) -> c_int {
    range_support(owner, conditions, unsafe { &mut *result }).code()
}

struct ErrorBuffer {
    target: *mut c_char,
    capacity: usize,
}

impl ErrorBuffer {
    fn fail(&self, message: &[u8]) -> c_int {
        unsafe { copy_text(self.target, self.capacity, message) };
        -1
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn transfer_validate_capture(
    release: *mut Release,
    cancel: *const AtomicBool,
    etag: *mut c_char,
    modified: *mut c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let buffer = ErrorBuffer {
        target: error,
        capacity,
    };
    if !unsafe { provider_capture_url(release, (*release).url.as_ptr()) } {
        return buffer.fail(b"Captured link does not match this download option.");
    }
    let Some(owner) = Probe::new(ptr::null(), release, cancel, Kind::Capture) else {
        return buffer.fail(b"Could not initialize range check.");
    };
    let mut result = 0;
    let checked = range_support(owner.ptr(), ptr::null_mut(), &mut result);
    let response = unsafe { &*owner.state().response };
    if checked != RangeCheck::Accepted {
        if checked.banned(unsafe { cancel.as_ref() }, || unsafe {
            super::remote_probe::remote_download_banned((*release).url.as_ptr(), cancel)
        }) {
            buffer.fail(super::remote_probe::BANNED_TEXT.to_bytes());
            return super::remote_probe::BANNED;
        }
        let reason = text(&response.error);
        return buffer.fail(if reason.is_empty() {
            b"Provider did not return the expected file byte."
        } else {
            reason.to_bytes()
        });
    }
    let validator = text(&response.etag).to_bytes();
    let strong = strong_etag(validator);
    let changed = text(&response.modified);
    if !strong && !date_valid(changed) {
        return buffer
            .fail(b"The provider did not supply a stable file identity. Nothing was queued.");
    }
    unsafe {
        copy_text(etag, 256, if strong { validator } else { b"" });
        copy_text(modified, 128, changed.to_bytes());
    }
    0
}

fn probed_size(response: &Response) -> Option<i64> {
    let size = match response.status {
        200 => response.length,
        206 if response.start == 0 => response.total,
        _ => return None,
    };
    (1..=9_007_199_254_740_991).contains(&size).then_some(size)
}

fn finish_link(
    response: &Response,
    result: c_uint,
    cancelled: bool,
    output: &mut LinkProbe,
    error: ErrorBuffer,
) -> c_int {
    if !response.link_answered {
        if response.error[0] != 0 {
            return error.fail(text(&response.error).to_bytes());
        }
        if cancelled {
            return error.fail(b"Orbit is stopping. Nothing was added to Downloads.");
        }
        let message = format!(
            "Orbit couldn't reach this link ({}).",
            curl_error(result).to_string_lossy()
        );
        return error.fail(message.as_bytes());
    }
    if matches!(response.status, 401 | 403 | 404 | 410) {
        return error.fail(b"The server refused this link. Check that it's a direct download link that hasn't expired.");
    }
    if response.status == 429 || response.status >= 500 {
        return error.fail(b"The server is busy. Try again shortly.");
    }
    if !matches!(response.status, 200 | 206) {
        let message = format!(
            "The server answered HTTP {} instead of a file.",
            response.status
        );
        return error.fail(message.as_bytes());
    }
    if page_content(text(&response.kind).to_bytes()) {
        return error.fail(b"This link opens a web page, not a file. Copy the file's direct download link instead.");
    }
    let Some(size) = probed_size(response) else {
        return error
            .fail(b"The server didn't say how big the file is, so Orbit can't download it.");
    };
    output.size = size;
    if strong_etag(text(&response.etag).to_bytes()) {
        output.etag = response.etag;
    }
    if date_valid(text(&response.modified)) {
        output.modified = response.modified;
    }
    output.disposition = response.disposition;
    0
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn transfer_probe_link(
    release: *mut Release,
    cancel: *const AtomicBool,
    output: *mut LinkProbe,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    unsafe { output.write(std::mem::zeroed()) };
    let output = unsafe { &mut *output };
    let error = ErrorBuffer {
        target: error,
        capacity,
    };
    if !unsafe { link_url_allowed((*release).url.as_ptr()) } {
        return error.fail(b"Paste a download link that starts with https://.");
    }
    let Some(probe) = Probe::new(ptr::null(), release, cancel, Kind::Link) else {
        return error.fail(b"Could not start the link check.");
    };
    let Some(easy) = Easy::new(probe.ptr()) else {
        return error.fail(b"Could not start the link check.");
    };
    easy.range(0, 1, ptr::null_mut());
    easy.timeout(30);
    let result = easy.perform();
    if let Some(final_url) = easy
        .effective()
        .filter(|url| url.count_bytes() < output.final_url.len())
    {
        set(&mut output.final_url, final_url.to_bytes());
    }
    drop(easy);
    let response = unsafe { &*probe.state().response };
    let cancelled = unsafe { cancel.as_ref() }.is_some_and(|flag| flag.load(Ordering::SeqCst));
    finish_link(response, result, cancelled, output, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_checks_only_ambiguous_http_failures() {
        let mut response: Response = unsafe { std::mem::zeroed() };
        let cancel = AtomicBool::new(false);
        let mut requests = 0;
        let mut check = || {
            requests += 1;
            true
        };
        let timeout = RangeCheck::failure(&response, 28);
        assert_eq!(timeout.code(), -2);
        for result in [
            RangeCheck::Accepted,
            RangeCheck::LocalFailure,
            timeout,
            RangeCheck::failure(&response, 1),
        ] {
            assert!(!result.banned(Some(&cancel), &mut check));
        }
        response.status = 403;
        let rejected = RangeCheck::failure(&response, 0);
        assert_eq!(rejected.code(), -1);
        assert!(rejected.banned(Some(&cancel), &mut check));
        assert!(RangeCheck::Unsupported.banned(None, &mut check));
        cancel.store(true, Ordering::SeqCst);
        assert!(!rejected.banned(Some(&cancel), &mut check));
        assert_eq!(requests, 2);
    }

    #[test]
    fn link_size_uses_the_full_file_for_partial_probe_responses() {
        let mut response: Response = unsafe { std::mem::zeroed() };
        response.status = 206;
        response.length = 1;
        response.total = 5_000_000_000;
        assert_eq!(probed_size(&response), Some(5_000_000_000));
        response.start = 2;
        assert_eq!(probed_size(&response), None);
        response.status = 200;
        response.length = -1;
        assert_eq!(probed_size(&response), None);
        response.length = 512;
        assert_eq!(probed_size(&response), Some(512));
    }
}
