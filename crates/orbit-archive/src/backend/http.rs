use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    http_pairing::{orbit_http_authorized, orbit_http_has_bearer},
    http_response::{Asset, Response, orbit_http_asset},
    http_routes::orbit_http_route,
    json::{self, Json},
};

unsafe extern "C" {
    fn OPENSSL_cleanse(body: *mut c_void, len: usize);
    fn orbit_http_request_headers(connection: *mut c_void) -> RequestHeaders;
    fn orbit_http_assets() -> Assets;
    fn orbit_http_error(connection: *mut c_void, status: c_uint, message: *const c_char) -> c_int;
    fn power_request_begin() -> bool;
    fn power_request_end();
}

const YES: c_int = 1;
const NO: c_int = 0;
static LARGE_REQUESTS: AtomicUsize = AtomicUsize::new(0);

struct Request {
    // The receive implementation can take ownership of this malloc allocation.
    body: *mut u8,
    length: usize,
    limit: usize,
    too_large: bool,
    large: bool,
}

impl Request {
    fn new(
        connection: *mut c_void,
        url: &[u8],
        receive: usize,
        links: usize,
        space: usize,
    ) -> Self {
        let mut large = false;
        let mut limit = 4096;
        let override_limit = match url {
            b"/api/v1/receive/chunk" => Some(receive),
            b"/api/v1/links" => Some(links),
            b"/api/v1/space" => Some(space),
            _ => None,
        };
        if let Some(authorized_limit) = override_limit.filter(|_| unsafe {
            if url == b"/api/v1/receive/chunk" {
                orbit_http_has_bearer(connection)
            } else {
                orbit_http_authorized(connection)
            }
        }) {
            if url == b"/api/v1/receive/chunk" {
                let mut count = LARGE_REQUESTS.load(Ordering::Relaxed);
                while count < 2 {
                    match LARGE_REQUESTS.compare_exchange_weak(
                        count,
                        count + 1,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            large = true;
                            break;
                        }
                        Err(actual) => count = actual,
                    }
                }
                if large {
                    limit = authorized_limit;
                }
            } else {
                limit = authorized_limit;
            }
        }
        let body = unsafe { libc::malloc(limit + 1).cast::<u8>() };
        if !body.is_null() {
            unsafe { body.write(0) };
        }
        Self {
            body,
            length: 0,
            limit,
            too_large: false,
            large,
        }
    }

    unsafe fn append(&mut self, data: *const u8, size: usize) {
        if size > self.limit - self.length {
            self.too_large = true;
        } else {
            unsafe {
                self.body
                    .add(self.length)
                    .copy_from_nonoverlapping(data, size)
            };
            self.length += size;
            unsafe { self.body.add(self.length).write(0) };
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if !self.body.is_null() {
            unsafe {
                OPENSSL_cleanse(self.body.cast(), self.length);
                libc::free(self.body.cast());
            }
        }
        if self.large {
            LARGE_REQUESTS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_http_handle(
    connection: *mut c_void,
    url: *const c_char,
    method: *const c_char,
    data: *const u8,
    size: *mut usize,
    context: *mut *mut Request,
    receive: usize,
    links: usize,
    space: usize,
) -> c_int {
    let context = unsafe { &mut *context };
    if context.is_null() {
        let url = unsafe { CStr::from_ptr(url) }.to_bytes();
        let request = Request::new(connection, url, receive, links, space);
        if request.body.is_null() {
            return NO;
        }
        *context = Box::into_raw(Box::new(request));
        return YES;
    }
    let request = unsafe { &mut **context };
    let size = unsafe { &mut *size };
    if *size != 0 {
        unsafe { request.append(data, *size) };
        *size = 0;
        return YES;
    }
    if request.too_large {
        return unsafe {
            orbit_http_error(connection, 413, c"Request body is too large.".as_ptr())
        };
    }
    let mutation = matches!(
        unsafe { CStr::from_ptr(method) }.to_bytes(),
        b"POST" | b"PATCH" | b"DELETE"
    );
    if mutation && !unsafe { power_request_begin() } {
        return unsafe { orbit_http_error(connection, 503, c"Orbit is stopping.".as_ptr()) };
    }
    let response = unsafe { dispatch(connection, url, method, &mut request.body, request.length) };
    if mutation {
        unsafe { power_request_end() };
    }
    response
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_http_completed(context: *mut *mut Request) {
    let request = unsafe { context.replace(ptr::null_mut()) };
    if !request.is_null() {
        drop(unsafe { Box::from_raw(request) });
    }
}

fn local_host(input: &[u8], port: u32) -> bool {
    if input.is_empty() || input.len() > 260 {
        return false;
    }
    let mut parts = input.splitn(2, |&byte| byte == b':');
    let name = parts.next().unwrap_or_default();
    if let Some(supplied) = parts.next() {
        let parsed = supplied.iter().try_fold(0u32, |value, &byte| {
            (byte.is_ascii_digit() && value <= 6553).then(|| value * 10 + u32::from(byte - b'0'))
        });
        if supplied.is_empty() || parsed != Some(port) {
            return false;
        }
    }
    if name.len() > 253 {
        return false;
    }
    let name = name.strip_suffix(b".").unwrap_or(name);
    if !name.split(|&byte| byte == b'.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with(b"-")
            && !label.ends_with(b"-")
            && label
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    }) {
        return false;
    }
    name.eq_ignore_ascii_case(b"localhost")
        || std::str::from_utf8(name).is_ok_and(|name| name.parse::<Ipv4Addr>().is_ok())
        || [b".home.arpa".as_slice(), b".local", b".localhost"]
            .into_iter()
            .any(|suffix| {
                name.len() > suffix.len()
                    && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
            })
}

const ORIGIN_ERROR: (c_uint, &CStr) = (403, c"Origin does not match this console.");
struct Headers<'a> {
    host: &'a [u8],
    origin: Option<&'a [u8]>,
    site: Option<&'a [u8]>,
    media: Option<&'a [u8]>,
    counts: [u32; 3],
}
fn rejection(
    url: &[u8],
    method: &[u8],
    headers: Headers<'_>,
    port: u32,
) -> Option<(c_uint, &'static CStr)> {
    let Headers {
        host,
        origin,
        site,
        media,
        counts,
    } = headers;
    if counts[0] != 1 || counts[1] > 1 || counts[2] > 1 {
        return Some(ORIGIN_ERROR);
    }
    if !local_host(host, port) {
        return Some((
            403,
            c"Use the console IP address or a .local or .home.arpa hostname to access Orbit.",
        ));
    }
    if !matches!(method, b"GET" | b"POST") {
        return Some((405, c"Method not supported."));
    }
    if origin.is_some_and(|value| {
        let prefix = b"http://";
        !value
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            || !value[prefix.len()..].eq_ignore_ascii_case(host)
    }) {
        return Some(ORIGIN_ERROR);
    }
    if url.starts_with(b"/api/")
        && site.is_some_and(|value| !matches!(value, b"same-origin" | b"none"))
    {
        return Some((
            403,
            c"Open Orbit directly on this console or your local network.",
        ));
    }
    if method == b"POST"
        && !media.is_some_and(|value| {
            if url == b"/api/v1/receive/chunk" {
                value == b"application/octet-stream"
            } else {
                let json = b"application/json";
                value
                    .get(..json.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(json))
            }
        })
    {
        return Some((415, c"Use application/json."));
    }
    None
}

#[repr(C)]
struct RequestHeaders {
    host: *const c_char,
    origin: *const c_char,
    site: *const c_char,
    media: *const c_char,
    hosts: c_uint,
    origins: c_uint,
    sites: c_uint,
    port: c_uint,
}

#[repr(C)]
struct Assets {
    assets: *const Asset,
    count: usize,
}

unsafe fn dispatch(
    connection: *mut c_void,
    url: *const c_char,
    method: *const c_char,
    body: *mut *mut u8,
    length: usize,
) -> c_int {
    let headers = unsafe { orbit_http_request_headers(connection) };
    let value =
        |text: *const c_char| (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) }.to_bytes());
    let method = unsafe { CStr::from_ptr(method) }.to_bytes();
    let response = Response(connection);
    if let Some((code, message)) = rejection(
        unsafe { CStr::from_ptr(url) }.to_bytes(),
        method,
        Headers {
            host: value(headers.host).unwrap_or_default(),
            origin: value(headers.origin),
            site: value(headers.site),
            media: value(headers.media),
            counts: [headers.hosts, headers.origins, headers.sites],
        },
        headers.port,
    ) {
        return response.error(code as c_int, message);
    }
    let routed = unsafe { orbit_http_route(connection, url, method == b"GET", body, length) };
    if routed >= 0 {
        return routed;
    }
    let assets = unsafe { orbit_http_assets() };
    unsafe {
        orbit_http_asset(
            connection,
            url,
            response.header(c"Accept-Encoding"),
            assets.assets,
            assets.count,
        )
    }
}

// A UDP connect selects the source address without transmitting to TEST-NET-1.
pub(super) fn lan_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 53)).ok()?;
    let IpAddr::V4(address) = socket.local_addr().ok()?.ip() else {
        return None;
    };
    (!address.is_unspecified() && !address.is_loopback()).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_gzip_quality_takes_precedence_over_wildcard() {
        assert!(!encoding_accepts_gzip(b""));
        assert!(!encoding_accepts_gzip(b"*;q=1, gzip;q=0"));
        assert!(encoding_accepts_gzip(b"br;q=0.5, *;q=0.2"));
        assert!(encoding_accepts_gzip(b"X-GZIP ; Q = 0.5"));
    }

    #[test]
    fn rejects_repeated_authority_and_cross_origin_requests() {
        let check = |host: &[u8], origin: Option<&[u8]>, counts| {
            rejection(
                b"/api/v1/system",
                b"GET",
                Headers {
                    host,
                    origin,
                    site: None,
                    media: None,
                    counts,
                },
                9115,
            )
        };
        assert_eq!(
            check(
                b"orbit.local:9115",
                Some(b"http://ORBIT.LOCAL:9115"),
                [1, 1, 0]
            ),
            None
        );
        assert_eq!(
            check(b"orbit.local:9115", None, [2, 0, 0]),
            Some(ORIGIN_ERROR)
        );
        assert_eq!(
            check(b"orbit.local:9115", Some(b"http://example.com"), [1, 1, 0]),
            Some(ORIGIN_ERROR)
        );
        assert!(!local_host(b"orbit.local.example.com:9115", 9115));
        assert!(!local_host(b"orbit.local:9116", 9115));
        assert!(local_host(b"127.0.0.1:9115", 9115));
    }
}

fn encoding_quality(value: &[u8]) -> bool {
    for byte in value {
        match byte {
            b'1'..=b'9' => return true,
            b'0' | b'.' => (),
            _ => return false,
        }
    }
    false
}

pub(super) fn encoding_accepts_gzip(mut input: &[u8]) -> bool {
    fn trim<'a>(input: &'a [u8], delimiters: &[u8]) -> &'a [u8] {
        &input[input
            .iter()
            .take_while(|byte| delimiters.contains(byte))
            .count()..]
    }
    fn token<'a>(input: &'a [u8], delimiters: &[u8]) -> (&'a [u8], &'a [u8]) {
        input.split_at(
            input
                .iter()
                .position(|byte| delimiters.contains(byte))
                .unwrap_or(input.len()),
        )
    }

    let mut gzip = None;
    let mut any = None;
    loop {
        let (coding, tail) = token(trim(input, b" \t,"), b" \t,;");
        if coding.is_empty() {
            break;
        }
        input = tail;
        let mut accepted = true;
        while let Some(parameter) = trim(input, b" \t").strip_prefix(b";") {
            let (name, tail) = token(trim(parameter, b" \t"), b" \t=;,");
            input = trim(tail, b" \t");
            if let Some(value) = input.strip_prefix(b"=") {
                let (value, tail) = token(trim(value, b" \t"), b" \t;,");
                if name.eq_ignore_ascii_case(b"q") {
                    accepted = encoding_quality(value);
                }
                input = tail;
            }
        }
        if coding.eq_ignore_ascii_case(b"gzip") || coding.eq_ignore_ascii_case(b"x-gzip") {
            gzip = Some(accepted);
        } else if coding == b"*" {
            any = Some(accepted);
        }
        let (_, tail) = token(input, b",");
        input = tail;
    }
    gzip.or(any).unwrap_or(false)
}

unsafe extern "C" {
    fn orbit_http_json(connection: *mut c_void, status: c_uint, object: *mut Json) -> c_int;
    fn links_status() -> *mut Json;
    fn links_request(input: *const Json, message: *mut c_char, capacity: usize) -> c_int;
    fn zero_link_status() -> *mut Json;
    fn zero_link_request(input: *const Json, message: *mut c_char, capacity: usize) -> c_int;
    fn zero_probe_status() -> *mut Json;
    fn zero_probe_request(id: *const c_char, message: *mut c_char, capacity: usize) -> c_int;
}

struct LinkEndpoint {
    status: unsafe extern "C" fn() -> *mut Json,
    request: unsafe extern "C" fn(*const Json, *mut c_char, usize) -> c_int,
}

unsafe extern "C" fn probe_request(
    input: *const Json,
    message: *mut c_char,
    capacity: usize,
) -> c_int {
    let id = unsafe { json::text(input, c"releaseId") };
    unsafe { zero_probe_request(id.as_ptr(), message, capacity) }
}

pub(super) unsafe fn link_endpoint(
    connection: *mut c_void,
    url: *const c_char,
    get: bool,
    body: *const c_char,
) -> c_int {
    let url = unsafe { CStr::from_ptr(url) }.to_bytes();
    let endpoint = match url {
        b"/api/v1/links" => LinkEndpoint {
            status: links_status,
            request: links_request,
        },
        b"/api/v1/zero/link" => LinkEndpoint {
            status: zero_link_status,
            request: zero_link_request,
        },
        b"/api/v1/zero/probe" => LinkEndpoint {
            status: zero_probe_status,
            request: probe_request,
        },
        _ => return -1,
    };
    if !unsafe { orbit_http_authorized(connection) } {
        return unsafe { orbit_http_error(connection, 401, c"Pair this device first.".as_ptr()) };
    }
    if get {
        return unsafe { orbit_http_json(connection, 200, (endpoint.status)()) };
    }
    let mut message = [0; 256];
    let bytes = unsafe { CStr::from_ptr(body) };
    let input = unsafe { json::cJSON_ParseWithLength(body, bytes.to_bytes_with_nul().len()) };
    let code = unsafe { (endpoint.request)(input, message.as_mut_ptr(), message.len()) } as c_uint;
    unsafe { json::cJSON_Delete(input) };
    if code == 202 || (url == b"/api/v1/zero/probe" && code < 400) {
        unsafe { orbit_http_json(connection, code, (endpoint.status)()) }
    } else {
        unsafe { orbit_http_error(connection, code, message.as_ptr()) }
    }
}

unsafe extern "C" {
    fn catalog_status() -> *mut Json;
    fn catalog_refresh(message: *mut c_char, capacity: usize) -> c_int;
}

pub(super) fn request_catalog_refresh(
    connection: *mut c_void,
    action: unsafe extern "C" fn(*mut c_char, usize) -> c_int,
) -> c_int {
    let mut message = [0; 256];
    let status = unsafe { action(message.as_mut_ptr(), message.len()) } as c_uint;
    if status == 202 {
        unsafe { orbit_http_json(connection, status, catalog_status()) }
    } else {
        unsafe { orbit_http_error(connection, status, message.as_ptr()) }
    }
}

pub(super) fn refresh_catalogue(
    response: &super::http_response::Response,
    request: &super::http_response::Request,
) -> c_int {
    if request.text(c"action") == c"refresh" {
        request_catalog_refresh(response.0, catalog_refresh)
    } else {
        response.error(400, c"Expected refresh action.")
    }
}
