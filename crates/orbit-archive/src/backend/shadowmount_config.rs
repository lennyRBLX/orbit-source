use std::{
    ffi::{OsStr, c_int},
    os::unix::ffi::OsStrExt,
    ptr, slice,
};

const DEFAULT_PORT: u16 = 10101;
const CONFIG_LIMIT: usize = 16 * 1024;

#[repr(C)]
struct Platform {
    orbit_port: c_int,
    desktop: bool,
}

unsafe extern "C" {
    fn orbit_library_shadowmount_platform() -> Platform;
    fn orbit_backend_test_mode() -> bool;
}

fn whitespace(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    let first = bytes
        .iter()
        .position(|byte| !whitespace(byte))
        .unwrap_or(bytes.len());
    &bytes[first..]
}

fn port(bytes: &[u8]) -> Option<u16> {
    let bytes = trim_start(bytes);
    let digits = bytes.strip_prefix(b"+").unwrap_or(bytes);
    if digits.is_empty() {
        return None;
    }
    let mut port: u16 = 0;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        port = port.checked_mul(10)?.checked_add(u16::from(digit - b'0'))?;
    }
    (port != 0).then_some(port)
}

fn key_value(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let equals = line.iter().position(|&byte| byte == b'=')?;
    if !(1..=63).contains(&equals) {
        return None;
    }
    let key = &line[..equals];
    let end = key
        .iter()
        .rposition(|byte| !whitespace(byte))
        .map_or(0, |index| index + 1);
    let value = trim_start(&line[equals + 1..]);
    let length = value
        .iter()
        .position(whitespace)
        .unwrap_or(value.len())
        .min(63);
    (length != 0).then_some((&key[..end], &value[..length]))
}

fn config_port(data: &[u8]) -> Option<u16> {
    let data = data.split(|&byte| byte == 0).next().unwrap_or_default();
    let mut api = false;
    let mut selected = DEFAULT_PORT;
    for line in data.split(|&byte| byte == b'\n') {
        let line = trim_start(line);
        if line.starts_with(b"[") {
            api = line.starts_with(b"[api]");
            continue;
        }
        let Some((key, value)) = key_value(line) else {
            continue;
        };
        if (key == b"api_enabled" || api && key == b"enabled")
            && (value == b"0" || value.eq_ignore_ascii_case(b"false"))
        {
            return None;
        }
        if key == b"api_port" || api && key == b"port" {
            selected = port(value)?;
        }
    }
    Some(selected)
}

fn configured_port() -> Option<u16> {
    let mut data = ptr::null_mut();
    let mut length = 0;
    let result = unsafe {
        super::autoboot::read_regular_file(
            c"/data/shadowmount/config.ini".as_ptr(),
            CONFIG_LIMIT,
            &mut data,
            &mut length,
        )
    };
    if result != 0 || data.is_null() {
        return Some(DEFAULT_PORT);
    }
    let port = config_port(unsafe { slice::from_raw_parts(data, length) });
    unsafe { libc::free(data.cast()) };
    port
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn shadowmount_port() -> c_int {
    let platform = unsafe { orbit_library_shadowmount_platform() };
    let fixture = unsafe { orbit_backend_test_mode() }
        .then(|| std::env::var_os("ORBIT_TEST_LIBRARY_PORT"))
        .flatten();
    let port = if let Some(fixture) = fixture.as_deref() {
        port(OsStr::as_bytes(fixture))
    } else if platform.desktop {
        None
    } else {
        configured_port()
    };
    port.map(i32::from)
        .filter(|&port| port != platform.orbit_port)
        .unwrap_or_default()
}
