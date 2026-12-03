use std::ffi::c_char;

fn trim(bytes: &[u8]) -> &[u8] {
    &bytes[bytes
        .iter()
        .take_while(|byte| byte.is_ascii_whitespace())
        .count()..]
}

fn number(bytes: &[u8]) -> Option<(i64, &[u8])> {
    let bytes = trim(bytes);
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let digits = bytes[sign..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let (number, rest) = bytes.split_at(sign + digits);
    Some((std::str::from_utf8(number).ok()?.parse().ok()?, rest))
}

pub(super) fn parse(bytes: &[u8]) -> Option<[i64; 3]> {
    let (first, rest) = number(trim(bytes).strip_prefix(b"bytes")?)?;
    let (last, rest) = number(rest.strip_prefix(b"-")?)?;
    let (total, _) = number(rest.strip_prefix(b"/")?)?;
    Some([first, last, total])
}

/// The initial verification sample requires a literal zero start and an
/// unambiguous complete length, with no suffix after the length.
pub(super) fn complete_prefix(bytes: &[u8]) -> Option<i64> {
    let range = trim(bytes.strip_prefix(b"bytes")?).strip_prefix(b"0-")?;
    let (last, rest) = number(range)?;
    let (total, rest) = number(rest.strip_prefix(b"/")?)?;
    (rest.is_empty() && last >= 7 && total > last).then_some(total)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_content_range(
    bytes: *const c_char,
    size: usize,
    range: *mut [i64; 3],
) -> bool {
    let bytes = unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), size) };
    let Some(values) = parse(bytes) else {
        return false;
    };
    unsafe { range.write(values) };
    true
}

#[cfg(test)]
mod tests {
    use super::{complete_prefix, parse};

    #[test]
    fn content_range_reads_bounded_headers_and_exact_initial_samples() {
        // reads ranges from a bounded header slice
        {
            assert_eq!(parse(b" bytes 123-456/987\r\n"), Some([123, 456, 987]));
            assert_eq!(parse(b"bytes 0-99/*"), None);
            assert_eq!(parse(b"bytes 0-99/9223372036854775808"), None);
            assert_eq!(parse(b"bytes 0 /500"), None);
        }
        // initial sample requires zero start minimum bytes and an exact total
        {
            assert_eq!(complete_prefix(b"bytes 0-7/100"), Some(100));
            assert_eq!(complete_prefix(b"bytes 01-8/100"), None);
            assert_eq!(complete_prefix(b"bytes 0-6/100"), None);
            assert_eq!(complete_prefix(b"bytes 0-7/7"), None);
            assert_eq!(complete_prefix(b"bytes 0-7/100 extra"), None);
        }
    }
}
