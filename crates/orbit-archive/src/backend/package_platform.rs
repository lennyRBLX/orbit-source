use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use super::json::{self, Json};

unsafe extern "C" {
    fn shadowmount_package_support(stream: bool) -> bool;
    fn shadowmount_port() -> c_int;
    fn shadowmount_request(
        port: c_int,
        route: *const c_char,
        body: *const c_char,
        bytes: usize,
        error: *mut c_char,
        cap: usize,
    ) -> *mut Json;
    fn json_int(object: *const Json, key: *const c_char) -> i64;
}

struct Object(*mut Json);
impl Object {
    fn number(&self, key: &CStr) -> Option<f64> {
        unsafe {
            let node = json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr());
            (json::cJSON_IsNumber(node) != 0).then(|| (*node).number)
        }
    }

    fn int(&self, key: &CStr) -> i64 {
        unsafe { json_int(self.0, key.as_ptr()) }
    }

    fn text(&self, key: &CStr) -> &CStr {
        unsafe { json::text(self.0, key) }
    }
}
impl Drop for Object {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

fn stream_name(name: &CStr) -> CString {
    let name = name.to_bytes();
    let end = name
        .iter()
        .rposition(|&byte| byte == b'.')
        .unwrap_or(name.len());
    let mut output = Vec::with_capacity((end + 4).min(255));
    output.extend_from_slice(&name[..end.min(255)]);
    let suffix = b".pkg";
    output.extend_from_slice(&suffix[..suffix.len().min(255 - output.len())]);
    CString::new(output).expect("filename from CStr")
}

fn copy(output: &mut [c_char], value: &CStr) {
    if output.is_empty() {
        return;
    }
    let value = value.to_bytes();
    let length = value.len().min(output.len() - 1);
    unsafe {
        output
            .as_mut_ptr()
            .cast::<u8>()
            .copy_from_nonoverlapping(value.as_ptr(), length)
    };
    output[length] = 0;
}

unsafe fn error_message(error: *mut c_char, cap: usize, message: &CStr) {
    if !error.is_null() && cap > 0 {
        let length = message.to_bytes().len().min(cap - 1);
        unsafe {
            error.copy_from_nonoverlapping(message.as_ptr(), length);
            error.add(length).write(0);
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn package_platform_available(stream: bool) -> bool {
    unsafe { shadowmount_package_support(stream) }
}

fn request_body(source: &CStr, name: &CStr, size: i64) -> Option<CString> {
    let object = Object(unsafe { json::cJSON_CreateObject() });
    if object.0.is_null() {
        return None;
    }
    let encoded = unsafe {
        if size > 0 {
            let name = stream_name(name);
            !json::cJSON_AddStringToObject(object.0, c"name".as_ptr(), name.as_ptr()).is_null()
                && !json::cJSON_AddNumberToObject(object.0, c"size".as_ptr(), size as f64).is_null()
        } else {
            !json::cJSON_AddStringToObject(object.0, c"path".as_ptr(), source.as_ptr()).is_null()
        }
    };
    if !encoded {
        return None;
    }
    let bytes = unsafe { json::cJSON_PrintUnformatted(object.0) };
    if bytes.is_null() {
        return None;
    }
    let body = unsafe { CStr::from_ptr(bytes) }.to_owned();
    unsafe { json::cJSON_free(bytes.cast()) };
    Some(body)
}

fn request(route: &CStr, body: &CStr, error: *mut c_char, cap: usize) -> Object {
    Object(unsafe {
        shadowmount_request(
            shadowmount_port(),
            route.as_ptr(),
            body.as_ptr(),
            0,
            error,
            cap,
        )
    })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn package_platform_submit(
    source: *const c_char,
    name: *const c_char,
    size: i64,
    job: *mut i64,
    token: *mut [c_char; 33],
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let stream = size > 0;
    if !package_platform_available(stream) {
        unsafe {
            error_message(error, cap, c"Enable the local API on a ShadowMountPlus version that supports package installation.")
        };
        return -1;
    }
    // The non-stream call passes a path, while the stream call passes a display name.
    let source = if stream {
        c""
    } else {
        unsafe { CStr::from_ptr(source) }
    };
    let name = if stream {
        unsafe { CStr::from_ptr(name) }
    } else {
        c""
    };
    let Some(body) = request_body(source, name, size) else {
        unsafe {
            error_message(
                error,
                cap,
                /* i18n */
                c"Could not prepare the ShadowMountPlus installation request.",
            )
        };
        return -1;
    };

    let route = if stream {
        c"packages/stream"
    } else {
        c"packages/install"
    };
    let response = request(route, &body, error, cap);
    let status = response.number(c"status");
    let detail = if !error.is_null() && cap > 0 {
        unsafe { CStr::from_ptr(error) }.to_bytes()
    } else {
        b""
    };
    if status.is_some_and(|status| status != 0.0)
        || (detail.starts_with(b"ShadowMount: ")
            && !detail.windows(7).any(|part| part == b"(HTTP 5"))
    {
        if !response.0.is_null() {
            unsafe { error_message(error, cap, response.text(c"error")) };
        }
        return -1;
    }
    let id = response.int(c"job_id");
    let key = response.text(c"token");
    if status.is_none() || id <= 0 || (stream && !valid_token(key)) {
        // An unconfirmed mutation may have reached the installer.
        return 1;
    }
    unsafe {
        job.write(id);
        if stream {
            copy(&mut *token, key);
        }
    }
    0
}

fn valid_token(token: &CStr) -> bool {
    let token = token.to_bytes();
    token.len() == 32 && token.iter().all(u8::is_ascii_hexdigit)
}

#[repr(C)]
pub(super) struct Progress {
    pub state: [c_char; 24],
    pub message: [c_char; 256],
    pub received: u64,
    pub total: u64,
    pub error: c_int,
}

fn same_source(reported: &CStr, source: &CStr, stream: bool) -> bool {
    if stream {
        return reported == stream_name(source).as_c_str();
    }
    if reported == source {
        return true;
    }
    let mut normalized = [0; libc::PATH_MAX as usize];
    let resolved = unsafe { libc::realpath(source.as_ptr(), normalized.as_mut_ptr()) };
    !resolved.is_null() && reported == unsafe { CStr::from_ptr(resolved) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn package_platform_poll(
    id: i64,
    stream: bool,
    source: *const c_char,
    result: *mut Progress,
) -> c_int {
    unsafe { result.write(std::mem::zeroed()) };
    if id <= 0 {
        return -1;
    }
    let source = unsafe { CStr::from_ptr(source) };
    let body = CString::new(format!("{{\"job_id\":{id}}}")).expect("numeric job identifier");
    let response = request(c"games/storage/status", &body, ptr::null_mut(), 0);
    let state = response.text(c"state");
    // Confirm that the installer still associates this slot with the same source.
    if response.number(c"status") != Some(0.0)
        || response.int(c"job_id") != id
        || response.text(c"operation") != c"install"
        || response.text(c"source_type") != if stream { c"stream" } else { c"pkg" }
        || !same_source(response.text(c"source"), source, stream)
        || !matches!(
            state.to_bytes(),
            b"preparing" | b"installing" | b"finalizing" | b"completed" | b"failed" | b"cancelled"
        )
    {
        return -1;
    }
    let result = unsafe { &mut *result };
    copy(&mut result.state, state);
    copy(&mut result.message, response.text(c"result_error"));
    result.received = response.int(c"processed_bytes").max(0) as u64;
    result.total = response.int(c"total_bytes").max(0) as u64;
    result.error = response.int(c"native_status") as c_int;
    if result.error == 0 {
        result.error = response.int(c"result_status") as c_int;
    }
    0
}

unsafe extern "C" {
    fn curl_easy_init() -> *mut c_void;
    fn curl_easy_cleanup(handle: *mut c_void);
    fn orbit_package_open_range(connect: libc::c_long, timeout: libc::c_long) -> *mut c_void;
    fn orbit_package_read_range(
        curl: *mut c_void,
        url: *const c_char,
        requested: *const c_char,
        range: *mut c_void,
    ) -> *const c_char;
    fn shadowmount_request_with_handle(
        curl: *mut c_void,
        port: c_int,
        route: *const c_char,
        body: *const c_char,
        bytes: usize,
        error: *mut c_char,
        cap: usize,
    ) -> *mut Json;
    fn orbit_is_stopping() -> bool;
}

struct Curl(std::ptr::NonNull<c_void>);
impl Curl {
    fn open(init: unsafe extern "C" fn() -> *mut c_void) -> Option<Self> {
        std::ptr::NonNull::new(unsafe { init() }).map(Self)
    }

    fn peer(connect: libc::c_long, timeout: libc::c_long) -> Option<Self> {
        std::ptr::NonNull::new(unsafe { orbit_package_open_range(connect, timeout) }).map(Self)
    }

    fn read_range(&self, url: &CStr, offset: i64, total: i64, bytes: &mut [u8]) -> bool {
        let end = offset + bytes.len() as i64 - 1;
        let requested = CString::new(format!("{offset}-{end}")).expect("numeric range");
        let length = bytes.len();
        let mut range = Range { bytes, used: 0 };
        let header = unsafe {
            orbit_package_read_range(
                self.0.as_ptr(),
                url.as_ptr(),
                requested.as_ptr(),
                (&mut range as *mut Range<'_>).cast(),
            )
        };
        !header.is_null()
            && range.used == length
            && super::content_range::parse(unsafe { CStr::from_ptr(header) }.to_bytes())
                == Some([offset, end, total])
    }

    fn shadowmount(&self, port: c_int, route: &CStr, body: *const c_char, size: usize) -> Object {
        Object(unsafe {
            shadowmount_request_with_handle(
                self.0.as_ptr(),
                port,
                route.as_ptr(),
                body,
                size,
                ptr::null_mut(),
                0,
            )
        })
    }
}
impl Drop for Curl {
    fn drop(&mut self) {
        unsafe { curl_easy_cleanup(self.0.as_ptr()) };
    }
}

struct Range<'a> {
    bytes: &'a mut [u8],
    used: usize,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_package_collect_range(
    data: *const u8,
    size: usize,
    count: usize,
    range: *mut Range<'_>,
) -> usize {
    let Some(n) = size.checked_mul(count).filter(|&n| n != 0) else {
        return 0;
    };
    let range = unsafe { &mut *range };
    if n > range.bytes.len() - range.used {
        return 0;
    }
    let end = range.used + n;
    range.bytes[range.used..end].copy_from_slice(unsafe { std::slice::from_raw_parts(data, n) });
    range.used = end;
    n
}

pub(super) fn stream_header(url: &CStr, total: i64, header: &mut [u8]) -> bool {
    Curl::peer(5, 15).is_some_and(|peer| peer.read_range(url, 0, total, header))
}

fn monotonic_seconds() -> libc::time_t {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) };
    value.tv_sec
}

fn stream(url: &CStr, total: i64, token: &str, port: c_int) -> bool {
    const CHUNK: i64 = 1024 * 1024;
    let Some(peer) = Curl::peer(3, 8) else {
        return false;
    };
    let Some(local) = Curl::open(curl_easy_init) else {
        return false;
    };
    let body = CString::new(format!("{{\"token\":\"{token}\",\"client\":1}}")).expect("hex token");
    let until = monotonic_seconds().saturating_add(2);
    let mut buffer = Vec::new();
    loop {
        let request = local.shadowmount(port, c"packages/stream/request", body.as_ptr(), 0);
        let id = request.int(c"id");
        let offset = request.int(c"offset");
        let size = request.int(c"size");
        drop(request);
        if id <= 0
            || offset < 0
            || !(1..=CHUNK).contains(&size)
            || size > total
            || offset > total - size
        {
            return false;
        }
        let length = size as usize;
        if length > buffer.len() {
            if buffer.try_reserve_exact(length - buffer.len()).is_err() {
                return false;
            }
            buffer.resize(length, 0);
        }
        if !peer.read_range(url, offset, total, &mut buffer[..length]) {
            return false;
        }
        let route = CString::new(format!("packages/stream/chunk?token={token}&id={id}"))
            .expect("hex token and numeric id");
        let reply = local.shadowmount(port, &route, buffer.as_ptr().cast(), length);
        if reply.number(c"status") != Some(0.0) {
            return false;
        }
        if monotonic_seconds() >= until {
            return true;
        }
        if unsafe { orbit_is_stopping() } {
            return false;
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn package_platform_stream(
    url: *const c_char,
    total: i64,
    token: *const c_char,
) -> bool {
    let port = unsafe { shadowmount_port() };
    let token = unsafe { CStr::from_ptr(token) };
    port != 0
        && total > 0
        && valid_token(token)
        && stream(
            unsafe { CStr::from_ptr(url) },
            total,
            token.to_str().expect("hex token"),
            port,
        )
}
