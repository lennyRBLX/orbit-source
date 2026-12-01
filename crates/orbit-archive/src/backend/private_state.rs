//! Bounded, scrubbed buffers and private atomic state-file replacement.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fs::File,
    io::{self, ErrorKind, Read},
    os::fd::{AsRawFd, RawFd},
    ptr::NonNull,
};

use super::{
    fs,
    http_response::Request,
    json::{self, Json},
    release::text,
};

unsafe extern "C" {
    fn OPENSSL_cleanse(value: *mut c_void, length: usize);
    fn random_hex(output: *mut c_char, bytes: usize);
}

#[derive(Clone)]
pub(super) struct Secret<const N: usize>(pub(super) [u8; N]);

impl<const N: usize> Secret<N> {
    pub(super) const EMPTY: Self = Self([0; N]);

    pub(super) fn replace(&mut self, bytes: &[u8]) {
        self.0[..bytes.len()].copy_from_slice(bytes);
        self.0[bytes.len()] = 0;
    }

    pub(super) fn text(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.0).unwrap_or(c"")
    }
}

/// Read buffers and fixed credentials must be cleared even immediately before free.
pub(super) fn scrub(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        scrub(&mut self.0);
    }
}

pub(super) struct Document {
    pub(super) input: Request,
    keys: &'static [&'static CStr],
}

impl Document {
    pub(super) fn new(input: Request, keys: &'static [&'static CStr]) -> Self {
        Self { input, keys }
    }
}

/// The caller owns the object tree and has finished reading its secret fields.
pub(super) unsafe fn scrub_fields(object: *const Json, keys: &[&CStr]) {
    for key in keys {
        let item = unsafe { json::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()) };
        let value = unsafe { json::cJSON_GetStringValue(item) };
        if !value.is_null() {
            let length = unsafe { CStr::from_ptr(value) }.count_bytes();
            unsafe { OPENSSL_cleanse(value.cast_mut().cast(), length) };
        }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { scrub_fields(self.input.0, self.keys) };
    }
}

struct Encoded(NonNull<c_char>);

impl Encoded {
    fn bytes(&self) -> &[u8] {
        unsafe { CStr::from_ptr(self.0.as_ptr()) }.to_bytes()
    }
}

impl Drop for Encoded {
    fn drop(&mut self) {
        let length = self.bytes().len();
        unsafe {
            OPENSSL_cleanse(self.0.as_ptr().cast(), length);
            json::cJSON_free(self.0.as_ptr().cast());
        }
    }
}

pub(super) fn remove(dir: RawFd, name: &CStr) -> io::Result<()> {
    match fs::unlink(dir, name, false) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::sync(dir)
}

pub(super) fn save(dir: RawFd, name: &CStr, prefix: &str, document: Document) -> io::Result<()> {
    let encoded = NonNull::new(unsafe { json::cJSON_PrintUnformatted(document.input.0) })
        .map(Encoded)
        .ok_or(ErrorKind::OutOfMemory)?;
    drop(document);
    let mut nonce = [0; 17];
    unsafe { random_hex(nonce.as_mut_ptr(), 8) };
    let nonce = text(&nonce).to_string_lossy();
    let temporary = CString::new(format!("{prefix}-{nonce}.tmp")).map_err(io::Error::other)?;
    let temporary = temporary.as_c_str();
    let file = fs::open_at(
        dir,
        temporary,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )?;
    let result = fs::write_and_rename(dir, temporary, name, File::from(file), encoded.bytes())
        .and_then(|()| fs::sync(dir));
    let _ = fs::unlink(dir, temporary, false);
    result
}

pub(super) fn load<const N: usize>(
    dir: RawFd,
    name: &CStr,
    keys: &'static [&'static CStr],
) -> Option<Document> {
    let file = fs::open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    let metadata = fs::metadata(file.as_raw_fd(), None).ok()?;
    if !metadata.is_file() || metadata.links != 1 || !(1..N as i64).contains(&metadata.size) {
        return None;
    }
    let mut raw = Secret::<N>::EMPTY;
    File::from(file)
        .read_exact(&mut raw.0[..metadata.size as usize])
        .ok()?;
    Some(Document::new(Request::parse(raw.text()), keys))
}
