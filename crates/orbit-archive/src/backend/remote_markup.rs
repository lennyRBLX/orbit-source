//! Byte-level markup reads for bounded provider responses.
use std::ffi::c_char;

pub(super) fn space(byte: u8) -> bool {
    matches!(byte, b'\t'..=b'\r' | b' ')
}

pub(super) fn name(bytes: &[u8]) -> &[u8] {
    let length = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
        .count();
    &bytes[..length]
}

fn entity(input: &[u8]) -> Option<(u8, usize)> {
    const ENTITIES: &[(&[u8], u8)] = &[
        (b"&amp;", b'&'),
        (b"&quot;", b'"'),
        (b"&apos;", b'\''),
        (b"&#39;", b'\''),
        (b"&#x27;", b'\''),
        (b"&lt;", b'<'),
        (b"&gt;", b'>'),
        (b"&nbsp;", b' '),
        (b"&#160;", b' '),
    ];
    ENTITIES
        .iter()
        .find(|(entity, _)| input.starts_with(entity))
        .map(|(entity, byte)| (*byte, entity.len()))
}

fn trim(input: &[u8]) -> &[u8] {
    let start = input
        .iter()
        .position(|&byte| !space(byte))
        .unwrap_or(input.len());
    let end = input
        .iter()
        .rposition(|&byte| !space(byte))
        .map_or(start, |last| last + 1);
    &input[start..end]
}

fn skip_space(input: &[u8]) -> &[u8] {
    &input[input.iter().take_while(|&&byte| space(byte)).count()..]
}

pub(super) fn decode(input: &[u8], output: &mut [c_char]) -> bool {
    let mut input = trim(input);
    for index in 0..output.len() {
        let Some(&byte) = input.first() else {
            output[index] = 0;
            return index != 0;
        };
        if index + 1 == output.len() {
            break;
        }
        let (byte, count) = if byte == b'&' {
            entity(input).unwrap_or((byte, 1))
        } else {
            (byte, 1)
        };
        output[index] = byte as c_char;
        input = &input[count..];
    }
    false
}

pub(super) fn attribute(tag: &[u8], wanted: &[u8], output: &mut [c_char]) -> bool {
    let Some(first) = output.first_mut() else {
        return false;
    };
    *first = 0;
    let mut rest = &tag[tag
        .iter()
        .position(|&byte| space(byte))
        .unwrap_or(tag.len())..];
    while !rest.is_empty() {
        rest = skip_space(rest);
        let length = rest
            .iter()
            .take_while(|&&byte| byte != b'=' && !space(byte))
            .count();
        if length == 0 {
            return false;
        }
        let matches = rest[..length].eq_ignore_ascii_case(wanted);
        rest = skip_space(&rest[length..]);
        let Some(after) = rest.strip_prefix(b"=") else {
            if matches {
                return true;
            }
            continue;
        };
        rest = skip_space(after);
        let quote = rest
            .first()
            .filter(|&&byte| matches!(byte, b'\'' | b'"'))
            .copied();
        if quote.is_some() {
            rest = &rest[1..];
        }
        let end = if let Some(quote) = quote {
            let Some(end) = rest.iter().position(|&byte| byte == quote) else {
                return false;
            };
            end
        } else {
            rest.iter()
                .position(|&byte| space(byte))
                .unwrap_or(rest.len())
        };
        if matches {
            return end == 0 || decode(&rest[..end], output);
        }
        rest = &rest[end + usize::from(quote.is_some())..];
    }
    false
}

/// Bytes to skip from an opening delimiter, or zero for ordinary markup.
pub(super) fn skip(tag: &[u8]) -> usize {
    if tag.starts_with(b"<!--") {
        return tag[4..]
            .windows(3)
            .position(|marker| marker == b"-->")
            .map_or(tag.len(), |end| end + 7);
    }
    let Some(open) = tag.strip_prefix(b"<") else {
        return 0;
    };
    let opening = name(open);
    for marker in [
        b"</script".as_slice(),
        b"</style",
        b"</template",
        b"</nav",
        b"</footer",
    ] {
        if opening.eq_ignore_ascii_case(&marker[2..]) {
            return open
                .windows(marker.len())
                .position(|part| part.eq_ignore_ascii_case(marker))
                .and_then(|close| {
                    open[close..]
                        .iter()
                        .position(|&byte| byte == b'>')
                        .map(|end| close + end + 2)
                })
                .unwrap_or(tag.len());
        }
    }
    0
}

pub(super) fn element_end(page: &[u8], start: usize, end: usize) -> Option<usize> {
    let opening = name(&page[start + 1..end]);
    if opening.is_empty() || page[end - 1] == b'/' {
        return None;
    }
    // Restrict the search to the same 4 KiB window as the native parser.
    let search = &page[..page.len().min(end + 4097)];
    let mut depth = 1;
    let mut cursor = end + 1;
    while let Some(open) = search.get(cursor..)?.iter().position(|&byte| byte == b'<') {
        let start = cursor + open;
        let tag = &search[start..];
        let ignored = skip(tag);
        if ignored != 0 {
            cursor = start + ignored;
            continue;
        }
        let (closing, name_start) = if tag.starts_with(b"</") {
            (true, 2)
        } else {
            (false, 1)
        };
        let tag_end = tag[name_start..].iter().position(|&byte| byte == b'>')? + name_start;
        if name(&tag[name_start..tag_end]).eq_ignore_ascii_case(opening) {
            if closing {
                depth -= 1;
                if depth == 0 {
                    return Some(start);
                }
            } else if tag[tag_end - 1] != b'/' {
                depth += 1;
            }
        }
        cursor = start + tag_end + 1;
    }
    None
}

pub(super) fn visible(input: &[u8], output: &mut [c_char]) -> usize {
    // C char and u8 are one-byte integers with the same alignment and bit patterns.
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.as_mut_ptr().cast(), output.len()) };
    visible_bytes(input, bytes)
}

pub(super) fn visible_bytes(input: &[u8], output: &mut [u8]) -> usize {
    const BLOCKS: &[&[u8]] = &[
        b"title", b"p", b"div", b"section", b"article", b"li", b"br", b"header", b"footer", b"nav",
        b"tr", b"td", b"dt", b"dd", b"h1", b"h2", b"h3", b"h4",
    ];
    let mut input = input;
    let (mut used, mut separator) = (0, None);
    while used + 1 < output.len() {
        let Some(&first) = input.first() else {
            break;
        };
        if first == b'<' {
            let ignored = skip(input);
            let consumed = if ignored == 0 {
                let Some(end) = input.iter().position(|&byte| byte == b'>') else {
                    break;
                };
                let raw = &input[1..end];
                let tag = name(raw.strip_prefix(b"/").unwrap_or(raw));
                if BLOCKS.iter().any(|block| tag.eq_ignore_ascii_case(block)) {
                    separator = Some(b'\n');
                }
                end + 1
            } else {
                ignored
            };
            separator.get_or_insert(b' ');
            input = &input[consumed..];
            continue;
        }
        let (byte, count) = if first == b'&' {
            entity(input).unwrap_or((first, 1))
        } else if input.starts_with(b"\xc2\xa0") {
            (b' ', 2)
        } else {
            (first, 1)
        };
        input = &input[count..];
        if space(byte) {
            separator.get_or_insert(b' ');
            continue;
        }
        if let Some(separator) = separator.take().filter(|_| used != 0) {
            if used + 2 >= output.len() {
                break;
            }
            output[used] = separator;
            used += 1;
        }
        output[used] = byte;
        used += 1;
    }
    if let Some(end) = output.get_mut(used) {
        *end = 0;
    }
    used
}
