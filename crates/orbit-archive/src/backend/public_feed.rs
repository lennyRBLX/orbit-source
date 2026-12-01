// Shared transport and bounded cache reads for Orbit's fixed public feeds.
use std::borrow::Cow;
use std::ffi::{CStr, c_char, c_long, c_void};
use std::fs::File;
use std::io::Read;
use std::os::fd::RawFd;

use super::{
    fs,
    transfer_curl::{ResponseBody, public_feed_request},
};

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
}

pub(super) fn running_version() -> &'static CStr {
    CStr::from_bytes_with_nul(concat!(env!("ORBIT_BACKEND_VERSION"), "\0").as_bytes())
        .expect("compiled version contains no NUL")
}

pub(super) fn orbit_user_agent() -> &'static CStr {
    CStr::from_bytes_with_nul(
        concat!("Orbit-Store/", env!("ORBIT_BACKEND_VERSION"), "\0").as_bytes(),
    )
    .expect("compiled version contains no NUL")
}

pub(super) fn read_cache(directory: RawFd, name: &CStr, limit: usize) -> Option<Vec<u8>> {
    let (fd, _) = fs::open_regular_at(directory, name).ok()?;
    let mut bytes = Vec::new();
    File::from(fd)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

pub(super) fn loopback_url(fixture: &CStr) -> bool {
    let Some(authority) = fixture.to_bytes().strip_prefix(b"http://127.0.0.1:") else {
        return false;
    };
    authority
        .split(|byte| matches!(byte, b'/' | b'?' | b'#'))
        .next()
        .and_then(|port| std::str::from_utf8(port).ok())
        .and_then(|port| port.parse::<u16>().ok())
        .is_some_and(|port| port != 0)
}

fn address<'a>(url: &'a CStr, test_env: &CStr) -> (Cow<'a, CStr>, &'static CStr) {
    if unsafe { orbit_backend_test_mode() } {
        let fixture = unsafe { libc::getenv(test_env.as_ptr()) };
        if !fixture.is_null() {
            let fixture = unsafe { CStr::from_ptr(fixture) };
            if loopback_url(fixture) {
                return (Cow::Owned(fixture.to_owned()), c"http");
            }
        }
    }
    (Cow::Borrowed(url), c"https")
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    size: usize,
    count: usize,
    ctx: *mut c_void,
) -> usize {
    let body = unsafe { &mut *ctx.cast::<ResponseBody>() };
    unsafe { body.collect(data, size, count) }.unwrap_or(0)
}

pub(super) fn fetch(url: &CStr, test_env: &CStr, limit: usize) -> (c_long, Vec<u8>) {
    let (url, protocols) = address(url, test_env);
    let mut body = ResponseBody::new(limit);
    let status = unsafe {
        public_feed_request(
            &url,
            protocols,
            orbit_user_agent(),
            collect,
            std::ptr::from_mut(&mut body).cast(),
        )
    };
    (status, body.into_bytes())
}
