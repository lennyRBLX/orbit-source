//! Synchronous requests for provider pages and verification samples.
use std::{
    ffi::{CStr, CString, c_char, c_long, c_uint, c_void},
    ptr,
    sync::atomic::AtomicBool,
};

use crate::pspkg::fixture_origin_allowed;

use super::{
    browser_agent::{agent_for, browser_agent},
    content_range,
    provider_network::{DISALLOW_USER, Part, Url, public_url},
    public_feed::orbit_user_agent,
    release::set,
    remote_capture::{Capture, Input, cancelled},
    remote_url::browser_provider,
    transfer_curl::{ProviderCurl, ProviderRequest},
    transfer_validation::SAMPLE_LIMIT,
};

const WRITE_ERROR: c_uint = 23; // CURLE_WRITE_ERROR

#[repr(C)]
pub(super) struct Response<'a> {
    pub(super) capture: Capture,
    collect_page: bool,
    pub(super) direct: bool,
    metadata_only: bool,
    range: bool,
    html_only: bool,
    archive_session: bool,
    use_http1: bool,
    page_token: *const c_char,
    pspkg_session: *mut c_void,
    json_post: *const c_char,
    referer: *const c_char,
    timeout: c_long,
    pub(super) code: c_uint,
    pub(super) status: c_long,
    pub(super) effective_host: [c_char; 254],
    pub(super) url: [c_char; 2048],
    pub(super) name: [c_char; 160],
    pub(super) size: i64,
    pub(super) cancel: Option<&'a AtomicBool>,
}

unsafe extern "C" {
    fn provider_header_filename(value: *const c_char, output: *mut c_char, cap: usize) -> bool;
    fn OPENSSL_cleanse(data: *mut c_void, length: usize);
}

fn protocols(url: &CStr, direct: bool, fixture: bool) -> &'static CStr {
    let is_http = url
        .to_bytes()
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"http://"));
    if fixture || (direct && is_http) {
        c"http,https"
    } else {
        c"https"
    }
}

fn has_bad_disposition(disposition: &CStr, output: &mut [c_char]) -> bool {
    let value = disposition.to_bytes();
    !unsafe { provider_header_filename(disposition.as_ptr(), output.as_mut_ptr(), output.len()) }
        && value
            .get(..10)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"attachment"))
        && value.contains(&b';')
}

impl Response<'_> {
    pub(super) fn body(&self) -> Option<&CStr> {
        let body = self.capture.body;
        (!body.is_null()).then(|| unsafe { CStr::from_ptr(body) })
    }

    pub(super) fn captured_bytes(&self) -> &[u8] {
        if self.capture.body.is_null() {
            return b"";
        }
        unsafe { std::slice::from_raw_parts(self.capture.body.cast(), self.capture.used) }
    }

    /// Configuration pointers are borrowed from the native caller until this
    /// synchronous request returns. The caller owns the captured body.
    unsafe fn fetch(&mut self, url: &CStr) -> bool {
        if !public_url(Some(url), self.direct) || cancelled(self.cancel) {
            return false;
        }
        let post = unsafe {
            self.json_post
                .as_ref()
                .map(|_| CStr::from_ptr(self.json_post))
        };
        let referer = unsafe { self.referer.as_ref().map(|_| CStr::from_ptr(self.referer)) };
        let page_token = unsafe {
            self.page_token
                .as_ref()
                .map(|_| CStr::from_ptr(self.page_token))
        };
        let range_request = !self.collect_page || self.range;
        let range = range_request
            .then(|| CString::new(format!("0-{}", SAMPLE_LIMIT - 1)).expect("sample range"));
        let mut capture = Input {
            capture: &mut self.capture,
            initial: url.as_ptr(),
            handle: ptr::null_mut(),
            cancel: self.cancel,
            collect_page: self.collect_page,
            metadata_only: self.metadata_only,
            direct: self.direct,
            html_only: self.html_only,
            expect_json: !self.pspkg_session.is_null() && post.is_some(),
        };
        let browser = browser_agent();
        let options = ProviderRequest {
            url,
            protocols: protocols(url, self.direct, fixture_origin_allowed()),
            agent: agent_for(url, &browser, orbit_user_agent()),
            headers: page_token,
            post,
            referer,
            range: range.as_deref(),
            timeout: if self.timeout == 0 { 12 } else { self.timeout },
            decompress: self.collect_page && !self.range,
            archive_session: self.archive_session,
            http1: self.use_http1
                || (self.collect_page
                    && !self.range
                    && browser_provider(url.to_bytes()) == c"buzzheavier"),
        };
        let Some(mut curl) = (unsafe { ProviderCurl::new(self.pspkg_session, options) }) else {
            return false;
        };
        capture.handle = curl.ptr();
        self.code = unsafe { curl.fetch(&mut capture) };
        self.status = curl.status();
        let Some(effective) = curl.effective() else {
            return false;
        };
        if let Some(host) =
            Url::parse(effective, DISALLOW_USER).and_then(|url| url.part(Part::Host))
        {
            set(&mut self.effective_host, host.as_ref().to_bytes());
        }
        if effective.count_bytes() >= self.url.len() {
            return false;
        }
        set(&mut self.url, effective.to_bytes());
        if cancelled(self.cancel)
            || (self.code != 0 && (self.code != WRITE_ERROR || !self.capture.truncated))
            || !matches!(self.status, 200 | 206)
        {
            return false;
        }

        let bad_disposition = curl
            .header(c"Content-Disposition")
            .is_some_and(|header| has_bad_disposition(header, &mut self.name));
        let length = match self.status {
            206 => curl
                .header(c"Content-Range")
                .and_then(|header| content_range::complete_prefix(header.to_bytes())),
            200 => curl.content_length(),
            _ => None,
        };
        if let Some(length) = length {
            self.size = length;
        }
        if self.range
            && curl
                .header(c"Content-Encoding")
                .is_some_and(|header| !header.to_bytes().eq_ignore_ascii_case(b"identity"))
        {
            self.size = 0;
        }
        !bad_disposition
    }
}

pub(super) struct FetchOptions<'a, 'input> {
    pub(super) cancel: Option<&'a AtomicBool>,
    pub(super) page_token: Option<&'input CStr>,
    pub(super) session: *mut c_void,
    pub(super) post: Option<&'input CStr>,
    pub(super) referer: Option<&'input CStr>,
    pub(super) sensitive: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct PageOptions {
    pub(super) metadata_only: bool,
    pub(super) html_only: bool,
    pub(super) range: bool,
    pub(super) http1: bool,
    pub(super) archive_session: bool,
}

#[derive(Default)]
pub(super) struct ProbeOptions {
    pub(super) collect_page: bool,
    pub(super) metadata_only: bool,
    pub(super) range: bool,
    pub(super) archive_session: bool,
    pub(super) direct: bool,
}

impl ProbeOptions {
    pub(super) fn metadata(range: bool) -> Self {
        Self {
            collect_page: true,
            metadata_only: !range,
            range,
            ..Self::default()
        }
    }
}

pub(super) struct OwnedResponse<'a> {
    response: Response<'a>,
    pub(super) ok: bool,
    sensitive: bool,
}

impl<'a> OwnedResponse<'a> {
    pub(super) fn probe(url: &CStr, cancel: Option<&'a AtomicBool>, options: ProbeOptions) -> Self {
        let mut response: Response<'a> = unsafe { std::mem::zeroed() };
        response.collect_page = options.collect_page;
        response.metadata_only = options.metadata_only;
        response.range = options.range;
        response.archive_session = options.archive_session;
        response.direct = options.direct;
        response.cancel = cancel;
        let ok = unsafe { response.fetch(url) };
        Self {
            response,
            ok,
            sensitive: false,
        }
    }

    pub(super) fn public(url: &CStr, cancel: Option<&'a AtomicBool>, options: PageOptions) -> Self {
        // A zeroed native response has no handle, body, session or cancellation flag.
        let mut response: Response<'a> = unsafe { std::mem::zeroed() };
        response.collect_page = true;
        response.metadata_only = options.metadata_only;
        response.html_only = options.html_only;
        response.archive_session = options.archive_session;
        response.range = options.range;
        response.use_http1 = options.http1;
        response.cancel = cancel;
        let ok = unsafe { response.fetch(url) };
        Self {
            response,
            ok,
            sensitive: false,
        }
    }

    pub(super) fn patch(
        url: &CStr,
        cancel: Option<&'a AtomicBool>,
        html_only: bool,
        post: Option<&CStr>,
        referer: Option<&CStr>,
    ) -> Self {
        // Patch traffic stays on its configured origin, and its caller checks the exact endpoint.
        let mut response: Response<'a> = unsafe { std::mem::zeroed() };
        response.collect_page = true;
        response.metadata_only = true;
        response.html_only = html_only;
        response.timeout = 4;
        response.cancel = cancel;
        response.json_post = post.map_or(ptr::null(), CStr::as_ptr);
        response.referer = referer.map_or(ptr::null(), CStr::as_ptr);
        let ok = unsafe { response.fetch(url) };
        response.json_post = ptr::null();
        response.referer = ptr::null();
        Self {
            response,
            ok,
            sensitive: html_only,
        }
    }

    pub(super) fn response(&self) -> &Response<'a> {
        &self.response
    }

    /// Any borrowed cookie handle must be exclusive for the request.
    pub(super) unsafe fn fetch(url: &CStr, options: FetchOptions<'a, '_>) -> Self {
        let session = !options.session.is_null();
        let mut response = Response {
            capture: Capture::default(),
            collect_page: true,
            direct: false,
            metadata_only: session,
            range: false,
            html_only: session,
            archive_session: false,
            use_http1: false,
            page_token: options.page_token.map_or(ptr::null(), CStr::as_ptr),
            pspkg_session: options.session,
            json_post: options.post.map_or(ptr::null(), CStr::as_ptr),
            referer: options.referer.map_or(ptr::null(), CStr::as_ptr),
            timeout: if session { 20 } else { 0 },
            code: 0,
            status: 0,
            effective_host: [0; 254],
            url: [0; 2048],
            name: [0; 160],
            size: 0,
            cancel: options.cancel,
        };
        let ok = unsafe { response.fetch(url) };
        response.page_token = ptr::null();
        response.pspkg_session = ptr::null_mut();
        response.json_post = ptr::null();
        response.referer = ptr::null();
        Self {
            response,
            ok,
            sensitive: options.sensitive,
        }
    }

    pub(super) fn body(&self) -> Option<&CStr> {
        self.response.body()
    }

    pub(super) fn truncated(&self) -> bool {
        self.response.capture.truncated
    }

    pub(super) fn json(&self) -> bool {
        self.response.capture.json
    }

    pub(super) fn status(&self) -> c_long {
        self.response.status
    }

    pub(super) fn challenge(&self) -> bool {
        super::remote_status::challenge(&self.response)
    }

    pub(super) fn missing(&self) -> bool {
        super::remote_status::missing(&self.response)
    }
}

impl Drop for OwnedResponse<'_> {
    fn drop(&mut self) {
        let body = self.response.capture.body;
        if !body.is_null() {
            unsafe {
                if self.sensitive {
                    OPENSSL_cleanse(body.cast(), self.response.capture.used);
                }
                libc::free(body.cast());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_protocols_allow_http_only_for_an_http_direct_request_or_fixture() {
        assert_eq!(protocols(c"https://site.example", true, false), c"https");
        assert_eq!(
            protocols(c"HTTP://site.example", true, false),
            c"http,https"
        );
        assert_eq!(protocols(c"http://site.example", false, false), c"https");
        assert_eq!(
            protocols(c"http://127.0.0.1:9000/site", false, true),
            c"http,https"
        );
    }
}
