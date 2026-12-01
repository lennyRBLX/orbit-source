use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsRawFd, RawFd},
    ptr,
    sync::{Mutex, MutexGuard},
};

use super::{
    extract::copy_text,
    fs,
    json::{self, Json},
};

const PASS_FILE: &CStr = c"viking-pass.json";
const PASS_CAP: usize = 257;
const UNKNOWN: c_uint = 0;
const SIGNED_OUT: c_uint = 1;
const SIGNED_IN: c_uint = 2;
const BUSY: (c_int, &CStr) = (409, c"Wait for the Vikingfile pass check to finish.");

type ActionError = (c_int, &'static CStr);

unsafe extern "C" {
    fn OPENSSL_cleanse(data: *mut c_void, size: usize);
    fn orbit_state_dir() -> RawFd;
    fn random_hex(output: *mut c_char, bytes: usize);
    fn viking_pass_probe(value: *const c_char, cancel: *mut c_void) -> c_uint;
}

struct Secret<const N: usize> {
    bytes: [u8; N],
}

impl<const N: usize> Secret<N> {
    fn new() -> Self {
        Self { bytes: [0; N] }
    }
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        unsafe { OPENSSL_cleanse(self.bytes.as_mut_ptr().cast(), N) };
    }
}

struct Value(Box<Secret<PASS_CAP>>);

impl Value {
    fn new(bytes: &[u8]) -> Self {
        // Allocate the zeroed buffer before writing the credential, so moving Value only moves a pointer.
        let mut value = Box::new(Secret::new());
        value.bytes[..bytes.len()].copy_from_slice(bytes);
        Self(value)
    }

    fn text(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.0.bytes).expect("pass has a terminator")
    }
}

struct Pass {
    value: Option<Value>,
    state: c_uint,
    busy: bool,
}

impl Pass {
    fn name(&self) -> &'static CStr {
        if self.value.is_none() {
            return c"none";
        }
        match self.state {
            SIGNED_IN => c"signed-in",
            SIGNED_OUT => c"signed-out",
            _ => c"unknown",
        }
    }

    fn note(&mut self, value: &CStr, state: c_uint) {
        // A check that used a replaced or forgotten pass cannot update the current one.
        if self
            .value
            .as_ref()
            .is_some_and(|current| current.text() == value)
        {
            self.state = state;
        }
    }
}

static PASS: Mutex<Pass> = Mutex::new(Pass {
    value: None,
    state: UNKNOWN,
    busy: false,
});

fn pass() -> MutexGuard<'static, Pass> {
    PASS.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn space(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    match bytes.iter().rposition(|byte| !space(byte)) {
        Some(last) => &bytes[..=last],
        None => &[],
    }
}

fn normalise(raw: &[u8], cap: usize) -> Option<&[u8]> {
    let start = raw.iter().position(|byte| !space(byte))?;
    let value = trim_end(&raw[start..]);
    let mut value = trim_end(value.strip_suffix(b";").unwrap_or(value));
    if value.len() > 10 && value[..10].eq_ignore_ascii_case(b"PHPSESSID=") {
        value = &value[10..];
    }
    if value.len() >= 2 && value.starts_with(b"\"") && value.ends_with(b"\"") {
        value = &value[1..value.len() - 1];
    }
    if value.len() < 16 || value.len() >= cap.min(PASS_CAP) {
        return None;
    }
    value
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b',' | b'-'))
        .then_some(value)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_pass_normalise(
    raw: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> bool {
    if raw.is_null() || out.is_null() || cap < 2 {
        return false;
    }
    let raw = unsafe { CStr::from_ptr(raw) };
    let Some(value) = normalise(raw.to_bytes(), cap) else {
        return false;
    };
    unsafe { copy_text(out, cap, value) };
    true
}

fn read_pass(directory: RawFd, buffer: &mut [u8; 1024]) -> io::Result<usize> {
    let file = fs::open_at(
        directory,
        PASS_FILE,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?;
    let metadata = fs::metadata(file.as_raw_fd(), None)?;
    if !metadata.is_file()
        || metadata.links != 1
        || !(1..buffer.len() as i64).contains(&metadata.size)
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let length = metadata.size as usize;
    File::from(file).read_exact(&mut buffer[..length])?;
    Ok(length)
}

fn write_pass(directory: RawFd, temp: &CStr, data: &[u8]) -> io::Result<()> {
    let fd = fs::open_at(
        directory,
        temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )?;
    let saved = (|| {
        let mut file = File::from(fd);
        file.write_all(data)?;
        file.sync_all()?;
        fs::close(file.into())?;
        fs::rename(directory, temp, directory, PASS_FILE)?;
        fs::sync(directory)
    })();
    let _ = fs::unlink(directory, temp, false);
    saved
}

fn persist(directory: RawFd, value: &CStr) -> io::Result<()> {
    let mut nonce = [0; 17];
    unsafe { random_hex(nonce.as_mut_ptr(), 8) };
    let nonce = unsafe { CStr::from_ptr(nonce.as_ptr()) }.to_string_lossy();
    let name = CString::new(format!("viking-pass-{nonce}.tmp")).map_err(io::Error::other)?;

    const PREFIX: &[u8] = b"{\"schema\":1,\"session\":\"";
    const SUFFIX: &[u8] = b"\"}";
    let value = value.to_bytes();
    let end = PREFIX.len() + value.len() + SUFFIX.len();
    let mut encoded = Secret::<{ PASS_CAP + 64 }>::new();
    encoded.bytes[..PREFIX.len()].copy_from_slice(PREFIX);
    encoded.bytes[PREFIX.len()..end - SUFFIX.len()].copy_from_slice(value);
    encoded.bytes[end - SUFFIX.len()..end].copy_from_slice(SUFFIX);
    write_pass(directory, &name, &encoded.bytes[..end])
}

fn forget(directory: RawFd) -> io::Result<()> {
    match fs::unlink(directory, PASS_FILE, false) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::sync(directory)
}

#[unsafe(no_mangle)]
extern "C" fn viking_pass_load() {
    let mut raw = Secret::<1024>::new();
    let Ok(length) = read_pass(unsafe { orbit_state_dir() }, &mut raw.bytes) else {
        return;
    };
    let body = unsafe { json::cJSON_ParseWithLength(raw.bytes.as_ptr().cast(), length + 1) };
    let schema = unsafe { json::cJSON_GetObjectItemCaseSensitive(body, c"schema".as_ptr()) };
    let session = unsafe { json::cJSON_GetObjectItemCaseSensitive(body, c"session".as_ptr()) };
    let text = unsafe { json::cJSON_GetStringValue(session) };
    let valid_schema = unsafe { json::cJSON_IsNumber(schema) != 0 && (*schema).number as i64 == 1 };
    let value = if valid_schema && !text.is_null() {
        let text = unsafe { CStr::from_ptr(text) };
        normalise(text.to_bytes(), PASS_CAP).map(Value::new)
    } else {
        None
    };
    {
        let mut pass = pass();
        pass.value = value;
        pass.state = UNKNOWN;
    }
    unsafe {
        if !text.is_null() {
            OPENSSL_cleanse(text.cast_mut().cast(), CStr::from_ptr(text).count_bytes());
        }
        json::cJSON_Delete(body);
    }
}

#[unsafe(no_mangle)]
extern "C" fn viking_pass_clear() {
    let mut pass = pass();
    pass.value = None;
    pass.state = UNKNOWN;
    pass.busy = false;
}

#[unsafe(no_mangle)]
extern "C" fn viking_pass_state() -> *const c_char {
    pass().name().as_ptr()
}

#[unsafe(no_mangle)]
extern "C" fn viking_pass_status() -> *mut Json {
    let body = unsafe { json::cJSON_CreateObject() };
    let pass = pass();
    unsafe {
        json::cJSON_AddBoolToObject(body, c"saved".as_ptr(), pass.value.is_some().into());
        json::add_text(body, c"state", pass.name());
        json::cJSON_AddBoolToObject(body, c"busy".as_ptr(), pass.busy.into());
    }
    body
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_pass_value(out: *mut c_char, cap: usize) -> bool {
    let pass = pass();
    let Some(value) = &pass.value else {
        return false;
    };
    let value = value.text().to_bytes();
    if out.is_null() || value.len() >= cap {
        return false;
    }
    unsafe { copy_text(out, cap, value) };
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_pass_note(value: *const c_char, state: c_uint) {
    if !value.is_null() {
        pass().note(unsafe { CStr::from_ptr(value) }, state);
    }
}

fn check() -> Result<(), ActionError> {
    let value = {
        let mut pass = pass();
        let saved = pass
            .value
            .as_ref()
            .ok_or((409, c"No Vikingfile pass is saved."))?;
        if pass.busy {
            return Err(BUSY);
        }
        let value = Value::new(saved.text().to_bytes());
        pass.busy = true;
        value
    };
    let state = unsafe { viking_pass_probe(value.text().as_ptr(), ptr::null_mut()) };
    let mut pass = pass();
    pass.note(value.text(), state);
    pass.busy = false;
    Ok(())
}

fn save(raw: &[u8]) -> Result<(), ActionError> {
    let value = normalise(raw, PASS_CAP).ok_or((
        400,
        c"Paste the PHPSESSID value from a browser signed in to Vikingfile.",
    ))?;
    let value = Value::new(value);
    {
        let mut pass = pass();
        if pass.busy {
            return Err(BUSY);
        }
        pass.busy = true;
    }
    let state = unsafe { viking_pass_probe(value.text().as_ptr(), ptr::null_mut()) };
    let mut pass = pass();
    let result = match state {
        SIGNED_IN => match persist(unsafe { orbit_state_dir() }, value.text()) {
            Ok(()) => {
                pass.value = Some(value);
                pass.state = SIGNED_IN;
                Ok(())
            }
            Err(_) => Err((503, c"Could not save the Vikingfile pass on this console.")),
        },
        SIGNED_OUT => Err((
            409,
            c"Vikingfile didn't accept this pass. Sign in on vikingfile.com again, then copy a new one.",
        )),
        _ => Err((
            502,
            c"Orbit couldn't check the pass with Vikingfile. Check your connection and try again.",
        )),
    };
    pass.busy = false;
    result
}

fn remove() -> Result<(), ActionError> {
    let mut pass = pass();
    if pass.busy {
        return Err(BUSY);
    }
    forget(unsafe { orbit_state_dir() })
        .map_err(|_| (503, c"Could not remove the saved Vikingfile pass."))?;
    pass.value = None;
    pass.state = UNKNOWN;
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_pass_action(
    input: *const Json,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let action = unsafe { json::text(input, c"action") };
    let result = match action.to_bytes() {
        b"forget" => remove(),
        b"check" => check(),
        b"save" => save(unsafe { json::text(input, c"pass") }.to_bytes()),
        _ => Err((400, c"Choose save, check or forget.")),
    };
    match result {
        Ok(()) => 200,
        Err((status, message)) => {
            unsafe { copy_text(error, cap, message.to_bytes()) };
            status
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn normalises_only_php_session_characters_and_lengths() {
        let value = b"abcdefghijklmn,-";
        assert_eq!(
            normalise(b"\x0bPHpSessID=\"abcdefghijklmn,-\"\t;\r\n", PASS_CAP),
            Some(&value[..])
        );
        assert_eq!(normalise(value, 16), None);
        assert_eq!(normalise(value, 17), Some(&value[..]));
        for raw in [
            b"PHPSESSID=abcdefghijklmn,-; foo=bar".as_slice(),
            b"abcdefghijklmn_=",
            b"abcdefghijklmno",
            b"\"abcdefghijklmn,-",
        ] {
            assert_eq!(normalise(raw, PASS_CAP), None);
        }
        assert_eq!(normalise(&[b'a'; PASS_CAP], PASS_CAP), None);
    }

    #[test]
    fn private_write_and_read_reject_symlinks_and_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        let fd = dir.as_raw_fd();
        let record = b"{\"schema\":1,\"session\":\"abcdefghijklmn,-\"}";
        let target = temp.path().join("viking-pass.json");
        let staged = temp.path().join("viking-pass-fixed.tmp");
        std::fs::write(&staged, b"must not be touched").unwrap();
        assert_eq!(
            write_pass(fd, c"viking-pass-fixed.tmp", record)
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&staged).unwrap(), b"must not be touched");
        write_pass(fd, c"viking-pass-fresh.tmp", record).unwrap();
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut buffer = [0; 1024];
        let length = read_pass(fd, &mut buffer).unwrap();
        assert_eq!(&buffer[..length], record);
        let extra = temp.path().join("extra");
        std::fs::hard_link(&target, &extra).unwrap();
        assert!(read_pass(fd, &mut buffer).is_err());
        forget(fd).unwrap();
        forget(fd).unwrap();
        symlink(&extra, &target).unwrap();
        assert!(read_pass(fd, &mut buffer).is_err());
    }
}
