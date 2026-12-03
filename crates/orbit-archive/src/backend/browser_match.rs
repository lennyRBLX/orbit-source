//! Extract complete routes for the selected provider and file from bounded input.
use std::ffi::{CStr, c_char};

use super::{
    private_state::Secret,
    release::{Release, text},
    remote_metadata::now,
};

pub(super) const URL_CAP: usize = 2048;

unsafe extern "C" {
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
}

fn boundary(byte: u8) -> bool {
    matches!(
        byte,
        0 | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b'<' | b'>'
    )
}

fn query_current(url: &mut Secret<URL_CAP>, length: usize, now: i64) -> bool {
    let Some(query) = url.0[..length].iter().position(|&byte| byte == b'?') else {
        return true;
    };
    let begin = query + 1;
    let (mut from, mut to) = (begin, begin);
    while from < length {
        let next = if url.0[from..length].starts_with(b"&amp;") {
            from += 5;
            b'&'
        } else {
            let value = url.0[from];
            from += 1;
            value
        };
        url.0[to] = next;
        to += 1;
    }
    url.0[to] = 0;
    let query = &url.0[begin..to];
    // Decode separators once. Leave the path, percent escapes and doubly escaped links alone.
    !query.windows(5).any(|part| part == b"&amp;")
        && query.split(|&byte| byte == b'&').all(|part| {
            part.strip_prefix(b"expiration=").is_none_or(|expiration| {
                std::str::from_utf8(expiration)
                    .ok()
                    .and_then(|value| value.parse::<i64>().ok())
                    .is_some_and(|expiration| expiration > now)
            })
        })
}

fn unit(bytes: &[u8], position: &mut usize, step: usize) -> Option<u8> {
    let part = bytes.get(*position..position.checked_add(step)?)?;
    if step == 2 && part[1] != 0 {
        return None;
    }
    *position += step;
    Some(part[0])
}

fn url_unit(bytes: &[u8], position: &mut usize, step: usize) -> Option<u8> {
    match unit(bytes, position, step)? {
        b'\\' => (unit(bytes, position, step)? == b'/').then_some(b'/'),
        byte => Some(byte),
    }
}

fn match_prefix(
    bytes: &[u8],
    prefix: &[u8],
    query_clock: Option<i64>,
    accepts: &impl Fn(&CStr) -> bool,
) -> Option<Secret<URL_CAP>> {
    for step in [1, 2] {
        let Some(last) = bytes.len().checked_sub((prefix.len() + 1) * step) else {
            continue;
        };
        for start in 0..=last {
            if bytes[start] != b'h' || (start >= step && !boundary(bytes[start - step])) {
                continue;
            }
            let mut position = start;
            if !prefix
                .iter()
                .all(|&expected| url_unit(bytes, &mut position, step) == Some(expected))
            {
                continue;
            }
            let mut candidate = Secret::EMPTY;
            candidate.0[..prefix.len()].copy_from_slice(prefix);
            for length in prefix.len()..URL_CAP {
                let Some(byte) = url_unit(bytes, &mut position, step) else {
                    break;
                };
                if boundary(byte) {
                    candidate.0[length] = 0;
                    let mut resolved = candidate.clone();
                    if query_clock.is_none_or(|now| query_current(&mut resolved, length, now))
                        && accepts(resolved.text())
                    {
                        return Some(resolved);
                    }
                    if byte != b'\'' {
                        break;
                    }
                    // An apostrophe can also be part of an unescaped download path.
                }
                if !(33..=126).contains(&byte) {
                    break;
                }
                candidate.0[length] = byte;
            }
        }
    }
    None
}

pub(super) fn selected_url(
    release: &Release,
    bytes: &[u8],
    rejected: impl Fn(&CStr) -> bool,
) -> Option<Secret<URL_CAP>> {
    let source = text(&release.source).to_bytes();
    let accepts =
        |url: &CStr| !rejected(url) && unsafe { provider_capture_url(release, url.as_ptr()) };
    match source {
        b"vikingfile" => [
            b"https://vikingfile.com/d/".as_slice(),
            b"https://vik1ngf1le.online/d/".as_slice(),
        ]
        .into_iter()
        .find_map(|prefix| match_prefix(bytes, prefix, None, &accepts)),
        b"akirabox" | b"pspkg" => match_prefix(bytes, b"https://", Some(now()), &accepts),
        b"link" if text(&release.browser_url).to_bytes().contains(&b'/') => {
            match_prefix(bytes, b"https://", Some(now()), &accepts)
        }
        _ => match_prefix(bytes, b"https://", None, &accepts),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_complete_routes_and_rejects_expired_or_escaped_ones() {
        // matches a complete route in ascii and unaligned utf16
        {
            let expected = c"https://file.test/O'Brien.zip?expiration=42&token=abc";
            let input = br#""https:\/\/file.test\/O'Brien.zip?expiration=42&amp;token=abc""#;
            let matches =
                |bytes: &[u8]| match_prefix(bytes, b"https://", Some(41), &|url| url == expected);
            assert_eq!(matches(input).unwrap().text(), expected);
            let mut wide = vec![0xff];
            wide.extend(input.iter().flat_map(|&b| [b, 0]));
            assert_eq!(matches(&wide).unwrap().text(), expected);
            assert!(matches(&input[..input.len() - 1]).is_none());
        }
        // rejects expired and doubly escaped routes
        {
            let accepts = |_: &CStr| true;
            for input in [
                b" https://file.test/a?expiration=41 ".as_slice(),
                b" https://file.test/a?expiration=42&amp;amp;t=1 ",
                b" https://file.test/a?expiration=42junk ",
                b" xhttps://file.test/a?expiration=42 ",
            ] {
                assert!(match_prefix(input, b"https://", Some(41), &accepts).is_none());
            }
            assert!(
                match_prefix(
                    b" https://file.test/a?expiration=42 ",
                    b"https://",
                    Some(41),
                    &accepts
                )
                .is_some()
            );
        }
    }
}
