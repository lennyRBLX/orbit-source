use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr;

use super::{
    files_view, history,
    http_response::{Message, Request, Response},
    json::Json,
    space,
    text::lower_hex,
};

unsafe extern "C" {
    fn orbit_http_file_stream(
        connection: *mut c_void,
        length: u64,
        file: *mut c_void,
        read: unsafe extern "C" fn(*mut c_void, u64, *mut c_char, usize) -> isize,
        close: unsafe extern "C" fn(*mut c_void),
        disposition: *const c_char,
        range: *const c_char,
    ) -> c_int;
    fn orbit_http_file_unsatisfied(connection: *mut c_void, range: *const c_char) -> c_int;

    fn files_status() -> *mut Json;
}

const EXPIRED: &CStr = c"This link has expired. Save the file again from Files.";

fn decimal(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0u64, |value, &byte| {
        byte.is_ascii_digit().then(|| {
            value
                .saturating_mul(10)
                .saturating_add(u64::from(byte - b'0'))
        })
    })
}

fn range(header: &[u8], size: u64) -> Option<(u64, u64)> {
    let value = header.strip_prefix(b"bytes=")?;
    let separator = value.iter().position(|&byte| byte == b'-')?;
    let (start, end) = (&value[..separator], &value[separator + 1..]);
    let last = size.checked_sub(1)?;
    if start.is_empty() {
        let suffix = decimal(end)?;
        return (suffix != 0).then_some((size.saturating_sub(suffix), last));
    }
    let start = decimal(start)?;
    let end = if end.is_empty() {
        last
    } else {
        decimal(end)?.min(last)
    };
    (start <= end).then_some((start, end))
}

fn encode(name: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(name.len());
    for &byte in name {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    output
}

fn disposition(name: &CStr) -> CString {
    let plain: String = name
        .to_bytes()
        .iter()
        .map(|&byte| {
            if (b' '..=b'~').contains(&byte) && !matches!(byte, b'"' | b'\\' | b'%') {
                char::from(byte)
            } else {
                '_'
            }
        })
        .collect();
    CString::new(format!(
        "attachment; filename=\"{plain}\"; filename*=UTF-8''{}",
        encode(name.to_bytes())
    ))
    .expect("encoded attachment name")
}

pub(super) fn ticket_url(id: &CStr, name: &CStr) -> CString {
    CString::new(format!(
        "/api/v1/files/download/{}/{}",
        id.to_string_lossy(),
        encode(name.to_bytes())
    ))
    .expect("encoded receiver ticket")
}

struct Stream {
    file: OwnedFd,
    start: u64,
    length: u64,
}

unsafe extern "C" fn file_read(
    context: *mut c_void,
    position: u64,
    output: *mut c_char,
    max: usize,
) -> isize {
    let stream = unsafe { &*context.cast::<Stream>() };
    if position >= stream.length {
        return -1; // MHD_CONTENT_READER_END_OF_STREAM
    }
    let length = max.min(usize::try_from(stream.length - position).unwrap_or(usize::MAX));
    if length == 0 {
        return -2;
    }
    loop {
        let count = unsafe {
            libc::pread(
                stream.file.as_raw_fd(),
                output.cast(),
                length,
                (stream.start + position) as libc::off_t,
            )
        };
        if count > 0 {
            return count;
        }
        if count == 0 || std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return -2; // MHD_CONTENT_READER_END_WITH_ERROR
        }
    }
}

unsafe extern "C" fn file_close(context: *mut c_void) {
    drop(unsafe { Box::from_raw(context.cast::<Stream>()) });
}

pub(super) unsafe fn download(
    connection: *mut c_void,
    name: *const c_char,
    header: *const c_char,
) -> c_int {
    let response = Response(connection);
    // The ticket is the authority for a browser download, independent of the display name.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let ticket = name.split(|&byte| byte == b'/').next().unwrap_or_default();
    if !lower_hex(ticket, 32) {
        return response.error(404, EXPIRED);
    }
    let ticket = CString::new(ticket).expect("hex ticket");
    let (input, name, size) = match files_view::open_download(&ticket) {
        Ok(download) => download,
        Err((code, message)) => return response.error(code, message),
    };
    let Ok(size) = u64::try_from(size) else {
        return 0;
    };
    let (start, length, content_range) = if header.is_null() {
        (0, size, None)
    } else {
        let header = unsafe { CStr::from_ptr(header) }.to_bytes();
        let Some((start, end)) = range(header, size) else {
            let description =
                CString::new(format!("bytes */{size}")).expect("numeric content range");
            return unsafe { orbit_http_file_unsatisfied(connection, description.as_ptr()) };
        };
        let description =
            CString::new(format!("bytes {start}-{end}/{size}")).expect("numeric content range");
        (start, end - start + 1, Some(description))
    };
    let disposition = disposition(&name);
    let stream = Box::new(Stream {
        file: input,
        start,
        length,
    });
    unsafe {
        orbit_http_file_stream(
            connection,
            length,
            Box::into_raw(stream).cast(),
            file_read,
            file_close,
            disposition.as_ptr(),
            content_range.as_deref().map_or(ptr::null(), CStr::as_ptr),
        )
    }
}

pub(super) fn endpoint(response: &Response, url: &[u8], get: bool, request: &Request) -> c_int {
    if !matches!(
        (get, url),
        (
            true,
            b"/api/v1/files/status" | b"/api/v1/space" | b"/api/v1/history"
        ) | (
            false,
            b"/api/v1/files/list"
                | b"/api/v1/files/action"
                | b"/api/v1/files/link"
                | b"/api/v1/space"
                | b"/api/v1/history"
        )
    ) {
        return -1;
    }
    let input = request.0;
    let mut message = Message::new();
    let mut code = 200;
    let output = match (get, url) {
        (true, b"/api/v1/files/status") => unsafe { files_status() },
        (false, b"/api/v1/files/list") => match unsafe { files_view::list(input) } {
            Ok(list) => list,
            Err((code, message)) => return response.error(code, message),
        },
        (false, b"/api/v1/files/action") => {
            code = unsafe { files_view::action(input, &mut message) };
            if code < 300 {
                unsafe { files_status() }
            } else {
                ptr::null_mut()
            }
        }
        (false, b"/api/v1/files/link") => match unsafe { files_view::link(input) } {
            Ok(link) => link,
            Err((code, message)) => return response.error(code, message),
        },
        (_, b"/api/v1/space") => return space::reply(response, request, get),
        (_, b"/api/v1/history") => return history::reply(response, request, get),
        _ => unreachable!("route matched"),
    };
    if output.is_null() {
        response.error(code, message.text())
    } else {
        response.json(code, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_cover_whole_suffix_open_ended_and_unsatisfied_requests() {
        assert_eq!(range(b"bytes=2-5", 10), Some((2, 5)));
        assert_eq!(range(b"bytes=-4", 10), Some((6, 9)));
        assert_eq!(range(b"bytes=4-", 10), Some((4, 9)));
        assert_eq!(range(b"bytes=-999999999999999999999999", 10), Some((0, 9)));
        assert_eq!(range(b"bytes=9-999999999999999999999999", 10), Some((9, 9)));
        for bad in [
            b"bytes=10-".as_slice(),
            b"bytes= 1-5",
            b"bytes=+1-5",
            b"bytes=0-0,2-2",
            b"bytes=-0",
        ] {
            assert_eq!(range(bad, 10), None);
        }
        assert_eq!(range(b"bytes=-2", 0), None);
    }
}
