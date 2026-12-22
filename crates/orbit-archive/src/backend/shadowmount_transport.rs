use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void},
    ptr,
};

use super::{
    extract::copy_text,
    json::{self, Json},
    library_projection::{Owned, Row},
    transfer_curl::{Easy, LoopbackPost, ResponseBody, WorkerHandle, error_string, loopback_post},
};

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const URL_LIMIT: usize = 191;
const TIMED_OUT: c_uint = 28;

unsafe extern "C" {
    fn orbit_library_transport_stopping() -> bool;
    fn orbit_is_stopping() -> bool;
    fn cJSON_Parse(text: *const c_char) -> *mut Json;
}

struct Response {
    body: ResponseBody,
    received: bool,
}

impl Response {
    fn new() -> Self {
        Self {
            body: ResponseBody::new(RESPONSE_LIMIT),
            received: false,
        }
    }

    fn finish(self) -> Option<Vec<u8>> {
        if !self.received {
            return None;
        }
        self.body.into_nul_terminated()
    }
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let response = unsafe { &mut *context.cast::<Response>() };
    let Some(length) = (unsafe { response.body.collect(data, size, count) }) else {
        return 0;
    };
    response.received = true;
    length
}

unsafe extern "C" fn check_stop(_: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    c_int::from(unsafe { orbit_library_transport_stopping() || orbit_is_stopping() })
}

fn timeout(route: &CStr, includes_size: bool) -> c_long {
    match route.to_bytes() {
        b"packages/install" | b"packages/stream" | b"scan" | b"manual/add" | b"manual/remove"
        | b"sources/delete" | b"games/delete" | b"games/uninstall" | b"games/mount"
        | b"games/unmount" | b"games/move" | b"games/copy" | b"games/info" => 60_000,
        b"games" if includes_size => 60_000,
        b"games" => 10_000,
        _ => 3_000,
    }
}

fn address(port: c_int, route: &CStr) -> CString {
    let mut url = format!("http://127.0.0.1:{port}/api/v1/").into_bytes();
    url.extend_from_slice(route.to_bytes());
    url.truncate(URL_LIMIT);
    CString::new(url).expect("route and destination contain no NUL")
}

fn http_error(status: c_long, body: Option<&CStr>) -> Vec<u8> {
    let detail = body.and_then(|body| Owned::new(unsafe { cJSON_Parse(body.as_ptr()) }));
    let row = detail.as_ref().map_or(Row(ptr::null()), Owned::row);
    let reason = row.text(c"error").to_bytes();
    let reason = if reason.is_empty() {
        b"request failed"
    } else {
        &reason[..reason.len().min(180)]
    };
    [
        b"ShadowMount: ".as_slice(),
        reason,
        format!(" (HTTP {status}).").as_bytes(),
    ]
    .concat()
}

fn admit(
    result: c_uint,
    status: c_long,
    response: Response,
    error: *mut c_char,
    capacity: usize,
) -> *mut Json {
    let bytes = response.finish();
    let data = bytes.as_deref().and_then(|bytes| {
        CStr::from_bytes_until_nul(bytes)
            .ok()
            .map(|body| (body, bytes.len()))
    });
    let accepted = matches!(status, 200 | 202);
    if result == 0
        && accepted
        && let Some((body, length)) = data
    {
        // Match cJSON's length-limited parser, including its final terminator check.
        let root =
            unsafe { json::cJSON_ParseWithLengthOpts(body.as_ptr(), length, ptr::null_mut(), 1) };
        if !root.is_null() {
            return root;
        }
    }
    if error.is_null() {
        return ptr::null_mut();
    }
    const TIMEOUT: &CStr = /* i18n */
        c"ShadowMount took too long to return its inventory. Try again in a moment.";
    const INVALID: &CStr = /* i18n */ c"ShadowMount returned invalid inventory JSON.";
    if result == TIMED_OUT {
        unsafe { copy_text(error, capacity, TIMEOUT.to_bytes()) };
    } else if result != 0 {
        let message = [
            b"Could not read ShadowMount inventory: ".as_slice(),
            error_string(result).to_bytes(),
            b".",
        ]
        .concat();
        unsafe { copy_text(error, capacity, &message) };
    } else if !accepted {
        unsafe {
            copy_text(
                error,
                capacity,
                &http_error(status, data.map(|(body, _)| body)),
            )
        };
    } else {
        unsafe { copy_text(error, capacity, INVALID.to_bytes()) };
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn shadowmount_request_with_handle(
    handle: *mut c_void,
    port: c_int,
    route: *const c_char,
    body: *const c_char,
    bytes: usize,
    error: *mut c_char,
    capacity: usize,
) -> *mut Json {
    if port == 0 || unsafe { orbit_library_transport_stopping() } {
        return ptr::null_mut();
    }
    let route = unsafe { CStr::from_ptr(route) };
    let includes_size = route == c"games"
        && !body.is_null()
        && unsafe {
            CStr::from_ptr(body)
                .to_bytes()
                .windows(4)
                .any(|window| window == b"true")
        };
    let url = address(port, route);
    let mut response = Response::new();
    let (result, status) = unsafe {
        loopback_post(
            handle,
            LoopbackPost {
                url: &url,
                body,
                bytes,
                timeout_ms: timeout(route, includes_size),
            },
            collect,
            check_stop,
            ptr::from_mut(&mut response).cast(),
        )
    };
    admit(result, status, response, error, capacity)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn shadowmount_request(
    port: c_int,
    route: *const c_char,
    body: *const c_char,
    bytes: usize,
    error: *mut c_char,
    capacity: usize,
) -> *mut Json {
    let Some(easy) = Easy::unconfigured() else {
        return ptr::null_mut();
    };
    unsafe {
        shadowmount_request_with_handle(easy.ptr(), port, route, body, bytes, error, capacity)
    }
}

/// Reuse only read-only status calls on one serial worker and one port.
/// Submissions and cancellation keep their independent, one-shot requests.
#[derive(Default)]
pub(super) struct Reader(WorkerHandle<c_int>);

impl Reader {
    pub(super) fn request(
        &mut self,
        port: c_int,
        route: &CStr,
        body: &CStr,
        error: Option<&mut [c_char]>,
    ) -> Option<Owned> {
        let (error, capacity) = error.map_or((ptr::null_mut(), 0), |buffer| {
            (buffer.as_mut_ptr(), buffer.len())
        });
        self.0.send(port, |easy| {
            let reply = Owned::new(unsafe {
                shadowmount_request_with_handle(
                    easy.ptr(),
                    port,
                    route.as_ptr(),
                    body.as_ptr(),
                    0,
                    error,
                    capacity,
                )
            });
            let keep = reply.is_some();
            (reply, keep)
        })?
    }
}

pub(super) fn request(
    port: c_int,
    route: &CStr,
    body: &CStr,
    error: Option<&mut [c_char]>,
) -> Option<Owned> {
    let (error, capacity) = error.map_or((ptr::null_mut(), 0), |buffer| {
        (buffer.as_mut_ptr(), buffer.len())
    });
    Owned::new(unsafe {
        shadowmount_request(port, route.as_ptr(), body.as_ptr(), 0, error, capacity)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_accepts_exactly_the_byte_limit() {
        assert!(Response::new().finish().is_none());
        let mut response = Response::new();
        let context = ptr::from_mut(&mut response).cast();
        let mut chunk = vec![b'a'; RESPONSE_LIMIT];
        assert_eq!(
            unsafe { collect(chunk.as_mut_ptr().cast(), 1, chunk.len(), context) },
            RESPONSE_LIMIT
        );
        assert_eq!(
            unsafe { collect(chunk.as_mut_ptr().cast(), 1, 1, context) },
            0
        );
        assert_eq!(response.finish().unwrap().len(), RESPONSE_LIMIT + 1);
    }
}
