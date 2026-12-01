use std::ffi::{CStr, c_char, c_int};
use std::fs::File;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, RawFd};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};

use super::{
    fs,
    http_response::Request,
    json::{self, Json},
    state_file,
};

const RECORD: &CStr = c"zero-companion.json";
const TEMPORARY: &CStr = c"zero-companion.tmp.json";
const MAX_RECORD_BYTES: usize = 2048;
const INVALID: &CStr = /* i18n */ c"Invalid companion settings.";
const INVALID_ADDRESS: &CStr = /* i18n */ c"Invalid local companion address.";
const NEED_PAIRING: &CStr = /* i18n */ c"Connect and pair Orbit Zero on your computer first.";
const NATIVE_ONLY: &CStr = /* i18n */ c"Change Orbit Zero mode in the native app.";
const SAVE_FAILED: &CStr = /* i18n */ c"Could not save companion settings.";

static WRITER: Mutex<()> = Mutex::new(());

unsafe extern "C" {
    fn orbit_state_dir() -> RawFd;
    fn orbit_backend_test_mode() -> bool;
    fn copy_text(out: *mut c_char, capacity: usize, text: *const c_char);
}

fn read_record(dir: RawFd) -> Option<Request> {
    let fd = fs::open_at(
        dir,
        RECORD,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    let metadata = fs::metadata(fd.as_raw_fd(), None).ok()?;
    if !metadata.is_file() || !(0..MAX_RECORD_BYTES as i64).contains(&metadata.size) {
        return None;
    }
    let mut data = Vec::new();
    File::from(fd)
        .take(MAX_RECORD_BYTES as u64)
        .read_to_end(&mut data)
        .ok()?;
    if data.is_empty() || data.len() >= MAX_RECORD_BYTES {
        return None;
    }
    data.push(0);
    let record = Request::parse(CStr::from_bytes_until_nul(&data).ok()?);
    (unsafe { json::cJSON_IsObject(record.0) } != 0).then_some(record)
}

fn empty_record() -> Request {
    Request(unsafe { json::cJSON_CreateObject() })
}

fn load(dir: RawFd) -> Request {
    read_record(dir).unwrap_or_else(empty_record)
}

fn persist(dir: RawFd, record: Request) -> io::Result<()> {
    let encoded = NonNull::new(unsafe { json::cJSON_PrintUnformatted(record.0) })
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let bytes = unsafe { CStr::from_ptr(encoded.as_ptr()) }.to_bytes();
    let result = state_file::replace_and_sync(dir, RECORD, TEMPORARY, bytes);
    unsafe { json::cJSON_free(encoded.as_ptr().cast()) };
    if result.is_err() {
        let _ = fs::unlink(dir, TEMPORARY, false);
    }
    result
}

fn valid_registration(peer: &CStr, token: &CStr, port: c_int, allow_loopback: bool) -> bool {
    peer.to_str()
        .ok()
        .and_then(|peer| peer.parse::<Ipv4Addr>().ok())
        .is_some_and(|ip| ip.is_private() || (allow_loopback && ip.is_loopback()))
        && token.count_bytes() == 64
        && token
            .to_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && (1024..=65535).contains(&port)
}

type Rejection = (c_int, &'static CStr);

fn update(
    dir: RawFd,
    input: &Json,
    peer: &CStr,
    local: bool,
    allow_loopback: bool,
) -> Result<(), Rejection> {
    let _writer = WRITER.lock().unwrap_or_else(PoisonError::into_inner);
    let mut record = load(dir);
    match unsafe { json::text(input, c"action") }.to_bytes() {
        b"register" => {
            let token = unsafe { json::text(input, c"token") };
            let port = unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"port".as_ptr()) };
            let port = unsafe { port.as_ref() }
                .filter(|port| {
                    (unsafe { json::cJSON_IsNumber(*port) } != 0)
                        && port.number == f64::from(port.integer)
                        && valid_registration(peer, token, port.integer, allow_loopback)
                })
                .ok_or((400, INVALID_ADDRESS))?;
            // Opt-in belongs to the registered address.
            let enabled = record.text(c"address") == peer
                && unsafe { json::cJSON_IsTrue(record.field(c"enabled")) } != 0;
            record = empty_record();
            let complete = unsafe {
                !json::cJSON_AddStringToObject(record.0, c"address".as_ptr(), peer.as_ptr())
                    .is_null()
                    && !json::cJSON_AddNumberToObject(record.0, c"port".as_ptr(), port.number)
                        .is_null()
                    && !json::cJSON_AddStringToObject(record.0, c"token".as_ptr(), token.as_ptr())
                        .is_null()
                    && !json::cJSON_AddBoolToObject(record.0, c"enabled".as_ptr(), enabled.into())
                        .is_null()
            };
            if !complete {
                return Err((503, SAVE_FAILED));
            }
        }
        b"enable" if local => {
            let field =
                unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"enabled".as_ptr()) };
            let enabled = unsafe { json::cJSON_IsTrue(field) } != 0;
            if !enabled && unsafe { json::cJSON_IsFalse(field) } == 0 {
                return Err((403, NATIVE_ONLY));
            }
            if record.text(c"address").is_empty() {
                return Err((409, NEED_PAIRING));
            }
            let enabled = unsafe {
                json::cJSON_DeleteItemFromObjectCaseSensitive(record.0, c"enabled".as_ptr());
                json::cJSON_AddBoolToObject(record.0, c"enabled".as_ptr(), enabled.into())
            };
            if enabled.is_null() {
                return Err((503, SAVE_FAILED));
            }
        }
        _ => return Err((403, NATIVE_ONLY)),
    }
    persist(dir, record).map_err(|_| (503, SAVE_FAILED))
}

#[unsafe(no_mangle)]
extern "C" fn zero_companion_status(secret: bool) -> *mut Json {
    let mut record = load(unsafe { orbit_state_dir() });
    let configured =
        !record.text(c"address").is_empty() && record.text(c"token").count_bytes() == 64;
    unsafe {
        json::cJSON_AddBoolToObject(record.0, c"configured".as_ptr(), configured.into());
        while !secret && !record.field(c"token").is_null() {
            json::cJSON_DeleteItemFromObjectCaseSensitive(record.0, c"token".as_ptr());
        }
    }
    std::mem::replace(&mut record.0, ptr::null_mut())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn zero_companion_update(
    input: *const Json,
    peer: *const c_char,
    local: bool,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let result = if unsafe { json::cJSON_IsObject(input) } != 0 {
        let input = unsafe { &*input };
        let peer = unsafe { CStr::from_ptr(peer) };
        let dir = unsafe { orbit_state_dir() };
        let allow_loopback = unsafe { orbit_backend_test_mode() };
        update(dir, input, peer, local, allow_loopback)
    } else {
        Err((400, INVALID))
    };
    match result {
        Ok(()) => 200,
        Err((status, message)) => {
            unsafe { copy_text(error, capacity, message.as_ptr()) };
            status
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &CStr = c"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn registration_accepts_only_private_ipv4_with_a_valid_token_and_port() {
        for peer in [
            c"10.0.0.1",
            c"172.16.0.0",
            c"172.31.255.255",
            c"192.168.255.255",
        ] {
            assert!(valid_registration(peer, TOKEN, 1024, false));
            assert!(valid_registration(peer, TOKEN, 65535, false));
        }
        for peer in [
            c"172.15.255.255",
            c"172.32.0.0",
            c"192.169.0.1",
            c"169.254.0.1",
            c"100.64.0.1",
            c"::ffff:192.168.0.1",
            c"10.010.0.1",
            c"",
        ] {
            assert!(!valid_registration(peer, TOKEN, 2020, true));
        }
        assert!(valid_registration(c"127.0.0.1", TOKEN, 2020, true));
        assert!(!valid_registration(c"127.0.0.1", TOKEN, 2020, false));
        assert!(!valid_registration(c"10.0.0.1", TOKEN, 1023, false));
        assert!(!valid_registration(c"10.0.0.1", TOKEN, 65536, false));
        assert!(!valid_registration(c"10.0.0.1", c"bad", 2020, false));
        assert!(!valid_registration(
            c"10.0.0.1",
            c"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeF",
            2020,
            false,
        ));
    }
}
