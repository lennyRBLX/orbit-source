//! Capture a bounded provider page or file proof in libcurl callbacks.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr, slice,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::pspkg::{fixture_origin_allowed, page_redirect};

use super::{
    provider_network::{CurlAddress, DISALLOW_USER, Part, Url, provider_open_socket, public_url},
    remote_url::{browser_provider, redirector_route, same_provider_page},
    transfer_curl::effective,
    transfer_validation::{SAMPLE_LIMIT, Sample},
};

const PAGE_LIMIT: usize = 1024 * 1024;
const URL_LIMIT: usize = 2048;
const URL_ENCODE: u32 = 1 << 7;
const ALLOW_SPACE: u32 = 1 << 11;
const SOCKET_BAD: c_int = -1;

#[repr(C)]
#[derive(Default)]
pub(super) struct Capture {
    pub(super) body: *mut c_char,
    capacity: usize,
    pub(super) used: usize,
    pub(super) sample: Sample,
    pub(super) page: bool,
    pub(super) truncated: bool,
    pub(super) challenge: bool,
    pub(super) json: bool,
    pub(super) error_page: bool,
    redirect_status: bool,
    pub(super) plain_text: bool,
    pub(super) redirect_rejected: bool,
}

#[repr(C)]
pub(super) struct Input<'a> {
    pub(super) capture: *mut Capture,
    pub(super) initial: *const c_char,
    pub(super) handle: *mut c_void,
    pub(super) cancel: Option<&'a AtomicBool>,
    pub(super) collect_page: bool,
    pub(super) metadata_only: bool,
    pub(super) direct: bool,
    pub(super) html_only: bool,
    pub(super) expect_json: bool,
}

unsafe extern "C" {
    fn orbit_queue_stopping() -> bool;
}

pub(super) fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    (unsafe { orbit_queue_stopping() }) || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn space(byte: u8) -> bool {
    matches!(byte, b'\t'..=b'\r' | b' ')
}

fn starts_ascii(input: &[u8], prefix: &[u8]) -> bool {
    input
        .get(..prefix.len())
        .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
}

fn authority(url: &[u8]) -> Option<(&[u8], &[u8])> {
    let delimiter = url.windows(3).position(|part| part == b"://")?;
    let authority = url[delimiter + 3..]
        .split(|byte| matches!(*byte, b'/' | b'?'))
        .next()?;
    (!authority.is_empty()).then_some((&url[..delimiter], authority))
}

fn fixture_port(url: &[u8]) -> Option<&[u8]> {
    url.strip_prefix(b"http://127.0.0.1:")?
        .split(|&byte| byte == b'/')
        .next()
}

fn metadata_origin(initial: &CStr, next: &CStr) -> bool {
    if initial == next {
        return true;
    }
    let (initial, next) = (initial.to_bytes(), next.to_bytes());
    let provider = browser_provider(initial);
    if provider == c"pspkg" {
        return std::str::from_utf8(initial)
            .ok()
            .zip(std::str::from_utf8(next).ok())
            .is_some_and(|(initial, next)| page_redirect(initial, next));
    }
    if provider != c"" && provider == browser_provider(next) {
        return true;
    }
    if same_provider_page(initial, next) || redirector_route(initial, next) {
        return true;
    }
    if authority(initial).zip(authority(next)).is_some_and(
        |((scheme, host), (other_scheme, other_host))| {
            scheme.eq_ignore_ascii_case(other_scheme) && host.eq_ignore_ascii_case(other_host)
        },
    ) {
        return true;
    }
    fixture_origin_allowed()
        && fixture_port(initial)
            .zip(fixture_port(next))
            .is_some_and(|(port, other)| port == other)
}

pub(super) fn resolved_url(base: &CStr, href: &CStr, capacity: usize) -> Option<CString> {
    let url = Url::parse(base, 0)?;
    if !url.set(Part::Url, href, ALLOW_SPACE | URL_ENCODE | DISALLOW_USER) {
        return None;
    }
    let target = url.part(Part::Url)?;
    let target = target.as_ref();
    (target.count_bytes() < capacity && public_url(Some(target), false)).then(|| target.to_owned())
}

fn redirect_allowed(input: &Input<'_>, initial: &CStr, location: &[u8]) -> bool {
    // Match the native header's ASCII whitespace handling, including vertical tab.
    let start = location
        .iter()
        .position(|&byte| !space(byte))
        .unwrap_or(location.len());
    let end = location
        .iter()
        .rposition(|&byte| !space(byte))
        .map_or(start, |last| last + 1);
    let address = effective(input.handle);
    if end - start >= URL_LIMIT || address.is_null() {
        return false;
    }
    let base = unsafe { CStr::from_ptr(address) };
    let Ok(location) = CString::new(&location[start..end]) else {
        return false;
    };
    resolved_url(base, &location, URL_LIMIT).is_some_and(|target| {
        metadata_origin(initial, &target)
            && (!input.html_only
                || browser_provider(initial.to_bytes()) == browser_provider(target.to_bytes())
                || same_provider_page(initial.to_bytes(), target.to_bytes()))
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Header<'a> {
    Accept,
    Reject,
    Redirect(&'a [u8]),
}

impl Capture {
    fn release_buffer(&mut self) {
        if !self.body.is_null() {
            // A redirect or growth can retire a sensitive page before the
            // response owner runs its final cleanup. Never let realloc move it.
            unsafe {
                super::private_state::scrub(slice::from_raw_parts_mut(self.body.cast(), self.used));
                libc::free(self.body.cast());
            }
            self.body = ptr::null_mut();
            self.capacity = 0;
        }
    }

    fn reserve(&mut self, size: usize) -> bool {
        if size > PAGE_LIMIT {
            return false;
        }
        if self.capacity >= size && !self.body.is_null() {
            return true;
        }
        let capacity = size.max(4096).next_power_of_two().min(PAGE_LIMIT);
        let next = unsafe { libc::malloc(capacity + 1) }.cast::<c_char>();
        if next.is_null() {
            return false;
        }
        if !self.body.is_null() {
            unsafe { ptr::copy_nonoverlapping(self.body, next, self.used) };
            self.release_buffer();
        }
        self.body = next;
        self.capacity = capacity;
        true
    }

    fn status_line(&mut self, line: &[u8]) {
        self.release_buffer();
        let code = line
            .iter()
            .position(|&byte| byte == b' ')
            .filter(|offset| line.len() - offset >= 4)
            .map(|offset| line[offset + 1]);
        *self = Self {
            error_page: matches!(code, Some(b'4' | b'5')),
            redirect_status: code == Some(b'3'),
            redirect_rejected: self.redirect_rejected,
            ..Self::default()
        };
    }

    fn header<'line>(&mut self, input: &Input<'_>, line: &'line [u8]) -> Header<'line> {
        if line.starts_with(b"HTTP/") {
            self.status_line(line);
        } else if input.metadata_only
            && self.redirect_status
            && line.len() > 9
            && starts_ascii(line, b"Location:")
        {
            return Header::Redirect(&line[9..]);
        } else if input.html_only && starts_ascii(line, b"Content-Disposition:") {
            return Header::Reject;
        } else if starts_ascii(line, b"cf-mitigated:") {
            let value = &line[13..];
            let offset = value
                .iter()
                .position(|byte| !matches!(byte, b' ' | b'\t'))
                .unwrap_or(value.len());
            self.challenge = starts_ascii(&value[offset..], b"challenge");
        } else if starts_ascii(line, b"Content-Type:") {
            let value = &line[13..];
            let offset = value
                .iter()
                .position(|&byte| !space(byte))
                .unwrap_or(value.len());
            let value = &value[offset..];
            self.json = starts_ascii(value, b"application/json");
            self.plain_text = starts_ascii(value, b"text/plain");
            self.page = starts_ascii(value, b"text/html")
                || starts_ascii(value, b"application/xhtml+xml")
                || self.json
                || (input.collect_page && self.plain_text);
        }
        Header::Accept
    }

    fn data(&mut self, input: &Input<'_>, data: &[u8]) -> bool {
        if input.html_only && (!self.page || self.plain_text || self.json != input.expect_json) {
            return false;
        }
        let mut collect = input.collect_page && (self.page || self.error_page || self.plain_text);
        if !collect && input.collect_page && self.used == 0 {
            collect = data.iter().find(|&&byte| !space(byte)) == Some(&b'<');
            self.page = collect;
        }
        let limit = if collect { PAGE_LIMIT } else { SAMPLE_LIMIT };
        let take = data.len().min(limit.saturating_sub(self.used));
        if collect {
            if !self.reserve(self.used + take) {
                return false;
            }
            unsafe {
                let dest = self.body.cast::<u8>().add(self.used);
                ptr::copy_nonoverlapping(data.as_ptr(), dest, take);
                dest.add(take).write(0);
            }
        }
        self.sample.record(self.used, &data[..take]);
        self.used += take;
        self.truncated =
            take != data.len() || (!collect && self.sample.recognized_prefix(self.used));
        !self.truncated
    }
}

/// libcurl owns the callback buffers and keeps the native input and capture valid
/// for the duration of the synchronous request.
unsafe fn bytes<'a>(data: *const c_char, a: usize, b: usize) -> Option<&'a [u8]> {
    let count = a.checked_mul(b)?;
    if count == 0 {
        return Some(&[]);
    }
    (count <= isize::MAX as usize).then(|| unsafe { slice::from_raw_parts(data.cast(), count) })
}

pub(super) unsafe extern "C" fn orbit_remote_capture_header(
    data: *mut c_char,
    a: usize,
    b: usize,
    context: *mut c_void,
) -> usize {
    let Some(line) = (unsafe { bytes(data, a, b) }) else {
        return 0;
    };
    let input = unsafe { &*context.cast::<Input<'_>>() };
    let capture = unsafe { &mut *input.capture };
    match capture.header(input, line) {
        Header::Accept => line.len(),
        Header::Reject => 0,
        Header::Redirect(location) => {
            let initial = unsafe { CStr::from_ptr(input.initial) };
            if redirect_allowed(input, initial, location) {
                line.len()
            } else {
                capture.redirect_rejected = true;
                0
            }
        }
    }
}

pub(super) unsafe extern "C" fn orbit_remote_capture_body(
    data: *mut c_char,
    a: usize,
    b: usize,
    context: *mut c_void,
) -> usize {
    let Some(data) = (unsafe { bytes(data, a, b) }) else {
        return 0;
    };
    let input = unsafe { &*context.cast::<Input<'_>>() };
    let capture = unsafe { &mut *input.capture };
    if !cancelled(input.cancel) && capture.data(input, data) {
        data.len()
    } else {
        0
    }
}

pub(super) unsafe extern "C" fn orbit_remote_capture_progress(
    context: *mut c_void,
    _: i64,
    _: i64,
    _: i64,
    _: i64,
) -> c_int {
    let input = unsafe { &*context.cast::<Input<'_>>() };
    cancelled(input.cancel).into()
}

pub(super) unsafe extern "C" fn orbit_remote_capture_prerequisite(
    context: *mut c_void,
    _: *mut c_char,
    _: *mut c_char,
    _: c_int,
    _: c_int,
) -> c_int {
    let input = unsafe { &*context.cast::<Input<'_>>() };
    let address = effective(input.handle);
    let initial = unsafe { CStr::from_ptr(input.initial) };
    let allowed = !address.is_null() && {
        let address = unsafe { CStr::from_ptr(address) };
        public_url(Some(address), input.direct)
            && (!input.metadata_only || metadata_origin(initial, address))
    };
    if !allowed {
        unsafe { (*input.capture).redirect_rejected = true };
    }
    c_int::from(!allowed)
}

pub(super) unsafe extern "C" fn orbit_remote_capture_socket(
    context: *mut c_void,
    purpose: c_int,
    address: *const CurlAddress,
) -> c_int {
    let input = unsafe { &*context.cast::<Input<'_>>() };
    let socket = unsafe { provider_open_socket(ptr::null_mut(), purpose, address) };
    let capture = unsafe { &mut *input.capture };
    if socket == SOCKET_BAD && capture.redirect_status {
        capture.redirect_rejected = true;
    }
    socket
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::transfer_validation::sample_suffix;

    fn input() -> Input<'static> {
        Input {
            capture: ptr::null_mut(),
            initial: ptr::null(),
            handle: ptr::null_mut(),
            cancel: None,
            collect_page: true,
            metadata_only: false,
            direct: false,
            html_only: false,
            expect_json: false,
        }
    }

    #[test]
    fn capture_limits_pages_keeps_signatures_and_rejects_wrong_types() {
        // page limit is exact and next response discards previous body and flags
        {
            let mut capture = Capture::default();
            let request = input();
            assert_eq!(capture.header(&request, b"HTTP/2 302\r\n"), Header::Accept);
            assert!(capture.redirect_status);
            assert_eq!(
                capture.header(&request, b"CoNtEnT-tYpE: text/html\r\n"),
                Header::Accept
            );
            assert_eq!(
                capture.header(&request, b"cf-mitigated: challenge\r\n"),
                Header::Accept
            );
            // Fragmented pages grow without losing the sample or terminator.
            assert!(capture.data(&request, b"<html>"));
            assert!(capture.capacity < PAGE_LIMIT);
            assert!(capture.data(&request, &vec![b'x'; PAGE_LIMIT - 6]));
            assert_eq!(
                unsafe { slice::from_raw_parts(capture.body.cast::<u8>(), 6) },
                b"<html>"
            );
            assert!(!capture.data(&request, b"extra"));
            assert_eq!(capture.used, PAGE_LIMIT);
            assert_eq!(unsafe { *capture.body.add(PAGE_LIMIT) }, 0);
            assert!(capture.truncated && capture.challenge);

            assert_eq!(capture.header(&request, b"HTTP/2 206\r\n"), Header::Accept);
            assert!(capture.body.is_null());
            assert_eq!(capture.used, 0);
            assert!(
                !capture.page && !capture.truncated && !capture.challenge && !capture.redirect_status
            );
        }
        // binary capture preserves short signatures and split ufs magic
        {
            let request = input();
            let mut pkg = Capture::default();
            assert!(pkg.data(&request, b"\x7fFI"));
            assert!(!pkg.data(&request, b"Htest"));
            assert_eq!(sample_suffix(&pkg.sample, pkg.used), Some(c".pkg"));
            assert!(pkg.body.is_null());

            let mut ufs = Capture::default();
            assert!(ufs.data(&request, &vec![0; SAMPLE_LIMIT - 4]));
            assert!(ufs.data(&request, &[0x19, 0x01]));
            assert!(!ufs.data(&request, &[0x54, 0x19, 0]));
            assert_eq!(ufs.used, SAMPLE_LIMIT);
            assert_eq!(sample_suffix(&ufs.sample, ufs.used), Some(c".ffpkg"));
        }
        // html only requests reject an unexpected response type
        {
            let mut request = input();
            request.html_only = true;
            let mut capture = Capture::default();
            assert_eq!(
                capture.header(&request, b"Content-Type: application/json\r\n"),
                Header::Accept
            );
            assert!(!capture.data(&request, b"{}"));
            assert_eq!(
                capture.header(&request, b"Content-Disposition: attachment\r\n"),
                Header::Reject
            );
            assert!(capture.body.is_null());
        }
    }

    #[test]
    fn metadata_origins_keep_authorities_and_ports_scoped() {
        assert!(metadata_origin(
            c"https://site.example/a",
            c"https://SITE.example/b"
        ));
        assert!(!metadata_origin(
            c"https://site.example/a",
            c"https://site.example:443/b"
        ));
        assert!(!metadata_origin(
            c"https://site.example/a",
            c"https://sub.site.example/b"
        ));
        assert!(!metadata_origin(
            c"https://site.example/a",
            c"http://site.example/b"
        ));
    }
}
