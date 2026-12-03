use std::ffi::{CStr, c_char};

pub(super) fn valid_text(bytes: &[u8]) -> bool {
    str::from_utf8(bytes).is_ok() && !bytes.iter().any(u8::is_ascii_control)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn utf8_text(input: *const c_char) -> bool {
    valid_text(unsafe { CStr::from_ptr(input).to_bytes() })
}

pub(super) fn lower_hex(value: &[u8], length: usize) -> bool {
    value.len() == length
        && value
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}
