#![cfg(any(feature = "catalog", feature = "library"))]

use std::ffi::{CStr, c_char};
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::ptr::NonNull;

use serde_json::Value;

#[allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
pub mod ffi {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

pub struct Json(NonNull<ffi::cJSON>);

impl Json {
    pub fn parse(input: &str) -> io::Result<Self> {
        unsafe {
            Self::owned(ffi::cJSON_ParseWithLength(
                input.as_ptr().cast(),
                input.len(),
            ))
        }
    }

    /// The pointer must be a newly owned cJSON value, or null on failure.
    pub unsafe fn owned(pointer: *mut ffi::cJSON) -> io::Result<Self> {
        NonNull::new(pointer)
            .map(Self)
            .ok_or_else(|| io::Error::other("missing native JSON value"))
    }

    pub fn as_ptr(&self) -> *mut ffi::cJSON {
        self.0.as_ptr()
    }

    pub fn value(&self) -> io::Result<Value> {
        let encoded = NonNull::new(unsafe { ffi::cJSON_PrintUnformatted(self.as_ptr()) })
            .ok_or_else(|| io::Error::other("native JSON encoding failed"))?;
        let text = unsafe { CStr::from_ptr(encoded.as_ptr()) };
        let value = serde_json::from_slice(text.to_bytes()).map_err(io::Error::other);
        unsafe { ffi::cJSON_free(encoded.as_ptr().cast()) };
        value
    }
}

impl Drop for Json {
    fn drop(&mut self) {
        unsafe { ffi::cJSON_Delete(self.as_ptr()) };
    }
}

pub fn run(ready: bool, mut request: impl FnMut(&Json) -> io::Result<Value>) -> io::Result<()> {
    let mut output = io::stdout().lock();
    if ready {
        writeln!(output, "true")?;
        output.flush()?;
    }
    for line in io::stdin().lock().lines() {
        let line = line?;
        let value = request(&Json::parse(&line)?)?;
        serde_json::to_writer(&mut output, &value).map_err(io::Error::other)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

pub fn state_directory() -> io::Result<File> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or(io::ErrorKind::InvalidInput)?;
    if args.next().is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    File::open(Path::new(&path))
}

/// The object must stay live and unchanged while the returned string is borrowed.
pub unsafe fn text<'a>(object: *const ffi::cJSON, key: &CStr) -> &'a CStr {
    let field = unsafe { ffi::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()) };
    let text = unsafe { ffi::cJSON_GetStringValue(field) };
    if text.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(text) }
    }
}

/// The fixed native field is expected to have a NUL terminator within its capacity.
pub fn field(output: &[c_char]) -> &CStr {
    let len = output
        .iter()
        .position(|&character| character == 0)
        .expect("unterminated native field");
    // c_char has the same alignment and size as u8.
    let bytes = unsafe { std::slice::from_raw_parts(output.as_ptr().cast(), len + 1) };
    CStr::from_bytes_with_nul(bytes).unwrap()
}

pub fn copy(output: &mut [c_char], input: &CStr) {
    let len = input.to_bytes().len().min(output.len() - 1);
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(output.as_mut_ptr().cast::<u8>(), output.len()) };
    bytes[..len].copy_from_slice(&input.to_bytes()[..len]);
    bytes[len] = 0;
}

pub fn flag(request: &Json, name: &CStr) -> bool {
    unsafe { ffi::cJSON_IsTrue(item(request, name)) != 0 }
}

pub fn item(request: &Json, name: &CStr) -> *mut ffi::cJSON {
    unsafe { ffi::cJSON_GetObjectItemCaseSensitive(request.as_ptr(), name.as_ptr()) }
}
