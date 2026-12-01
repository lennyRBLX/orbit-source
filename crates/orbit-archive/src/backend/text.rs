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

#[cfg(test)]
mod tests {
    use super::valid_text;

    #[test]
    fn text_requires_valid_utf8_without_ascii_controls() {
        assert!(valid_text(b""));
        assert!(valid_text("Orbit é U0001f680".as_bytes()));
        for bad in [
            b"escape\x1b".as_slice(),
            b"delete\x7f",
            b"\xe0\x80\x80",     // Overlong encoding.
            b"\xed\xa0\x80",     // UTF-16 surrogate.
            b"\xf4\x90\x80\x80", // Outside Unicode.
            b"\xf0\x9f\x9a",     // Truncated character.
        ] {
            assert!(!valid_text(bad));
        }
    }
}
