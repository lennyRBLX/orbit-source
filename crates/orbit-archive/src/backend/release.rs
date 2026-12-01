use std::ffi::{CStr, c_char};

include!(concat!(env!("OUT_DIR"), "/release.rs"));

impl Release {
    pub(super) fn empty() -> Self {
        // All fields are byte arrays, integers or C bools.
        unsafe { std::mem::zeroed() }
    }

    pub(super) fn pending(&self) -> bool {
        self.remote_page && self.url[0] == 0
    }

    pub(super) fn id(&self) -> &CStr {
        text(&self.id)
    }

    pub(super) fn rank(&self) -> u8 {
        if !self.pending() {
            2
        } else {
            u8::from(text(&self.format) != c"Unknown")
        }
    }
}

pub(super) fn text(field: &[c_char]) -> &CStr {
    let bytes = unsafe { std::slice::from_raw_parts(field.as_ptr().cast::<u8>(), field.len()) };
    CStr::from_bytes_until_nul(bytes).unwrap_or(c"")
}

pub(super) fn set(field: &mut [c_char], bytes: &[u8]) {
    let count = bytes.len().min(field.len() - 1);
    for (out, &byte) in field[..count].iter_mut().zip(bytes) {
        *out = byte as c_char;
    }
    field[count] = 0;
}
