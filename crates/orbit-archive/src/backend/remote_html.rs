//! Provider filename and size extraction from a bounded response.
use std::ffi::{CStr, CString, c_char, c_int};

use super::{
    http_response::Request as JsonDocument,
    json,
    release::{Release, set, text},
    remote_capture::resolved_url,
    remote_file::{FileError, set_file_format},
    remote_markup::{self as markup, space},
    remote_metadata::{FileMetadata, Status},
    remote_probe::{PageLink, file_metadata},
    remote_status::missing_text,
    remote_url::{browser_provider, filename as url_filename},
    text::valid_text,
};

unsafe extern "C" {
    fn provider_disposition_name(url: *const c_char, name: *mut c_char, capacity: usize) -> bool;
    fn provider_capture_url(release: *const Release, address: *const c_char) -> bool;
}

pub(super) fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes
        .windows(needle.len())
        .position(|value| value.eq_ignore_ascii_case(needle))
}

pub(super) fn word(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).enumerate().any(|(at, value)| {
        value.eq_ignore_ascii_case(needle)
            && (at == 0 || !bytes[at - 1].is_ascii_alphanumeric())
            && bytes
                .get(at + needle.len())
                .is_none_or(|end| !end.is_ascii_alphanumeric() && *end != b'.')
    })
}

fn any_word(bytes: &[u8], labels: &[&[u8]]) -> bool {
    labels.iter().any(|wording| word(bytes, wording))
}

fn any_name(bytes: &[u8], labels: &[&[u8]]) -> bool {
    labels.iter().any(|label| bytes.eq_ignore_ascii_case(label))
}

fn filename_label(label: &[u8]) -> bool {
    label
        .split(|&byte| space(byte))
        .any(|name| any_name(name, &[b"filename", b"file-name", b"tier-name"]))
}

pub(super) fn safe_name(name: &CStr) -> bool {
    let name = name.to_bytes();
    if name.is_empty()
        || name.starts_with(b".")
        || name.iter().any(|byte| b"/\\:".contains(byte))
        || name.windows(2).any(|part| part == b"..")
        || !valid_text(name)
    {
        return false;
    }
    let mut normalized = [0; 160];
    markup::visible(name, &mut normalized) != 0 && !missing_text(text(&normalized).to_bytes())
}

pub(super) struct Html<'a>(pub(super) &'a CStr);

impl Html<'_> {
    fn bytes(&self) -> &[u8] {
        self.0.to_bytes()
    }

    pub(super) fn next(&self, cursor: &mut usize) -> Option<Tag<'_>> {
        let bytes = self.bytes();
        while let Some(offset) = bytes.get(*cursor..)?.iter().position(|&byte| byte == b'<') {
            let start = *cursor + offset;
            let skip = markup::skip(&bytes[start..]);
            if skip != 0 {
                *cursor = start + skip;
                continue;
            }
            let end = start + bytes[start..].iter().position(|&byte| byte == b'>')?;
            *cursor = end + 1;
            return Some(Tag {
                page: self,
                start,
                end,
            });
        }
        None
    }

    fn pointer(&self, offset: usize) -> *const c_char {
        // Offsets come from slices of this C string and may point at its NUL.
        unsafe { self.0.as_ptr().add(offset) }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Tag<'a> {
    page: &'a Html<'a>,
    start: usize,
    end: usize,
}

impl Tag<'_> {
    pub(super) fn name(&self) -> &[u8] {
        markup::name(&self.page.bytes()[self.start + 1..self.end])
    }

    pub(super) fn is(&self, name: &[u8]) -> bool {
        self.name().eq_ignore_ascii_case(name)
    }

    pub(super) fn attribute<const N: usize>(&self, name: &CStr) -> [c_char; N] {
        self.present_attribute(name).1
    }

    fn raw(&self) -> &[u8] {
        &self.page.bytes()[self.start..=self.end]
    }

    pub(super) fn closing(&self) -> Option<&[u8]> {
        self.raw().strip_prefix(b"</").map(markup::name)
    }

    pub(super) fn self_closed(&self) -> bool {
        self.raw().ends_with(b"/>")
    }

    pub(super) fn next_text(&self) -> Option<&[u8]> {
        let rest = &self.page.bytes()[self.end + 1..];
        let end = rest.iter().position(|&byte| byte == b'<')?;
        Some(&rest[..end])
    }

    pub(super) fn inner(&self) -> Option<&[u8]> {
        Some(&self.page.bytes()[self.end + 1..self.close()?])
    }

    pub(super) fn plain<const N: usize>(&self) -> [c_char; N] {
        let mut output = [0; N];
        if let Some(inner) = self.inner().filter(|inner| !inner.contains(&b'<'))
            && !markup::decode(inner, &mut output)
        {
            output[0] = 0;
        }
        output
    }

    pub(super) fn present_attribute<const N: usize>(&self, name: &CStr) -> (bool, [c_char; N]) {
        let mut value = [0; N];
        let present = markup::attribute(
            &self.page.bytes()[self.start..self.end],
            name.to_bytes(),
            &mut value,
        );
        if !present {
            value[0] = 0;
        }
        (present, value)
    }

    fn close(&self) -> Option<usize> {
        markup::element_end(self.page.bytes(), self.start, self.end)
    }

    pub(super) fn body<const N: usize>(&self) -> [c_char; N] {
        let mut value = [0; N];
        if let Some(inner) = self.inner() {
            markup::visible(inner, &mut value);
        }
        value
    }
}

fn verified_title(name: &CStr, release: &Release) -> Option<CString> {
    let mut file = *release;
    if safe_name(name) {
        match set_file_format(&mut file, name, true, None, true) {
            Ok(()) => return Some(name.to_owned()),
            Err(FileError::Invalid) => {}
            Err(_) => return None,
        }
    }
    let mut name = name.to_bytes();
    if name
        .get(..9)
        .is_some_and(|word| word.eq_ignore_ascii_case(b"Download "))
    {
        name = &name[9..];
        name = name.strip_prefix(b"\"").unwrap_or(name);
    }
    let check = |name: &[u8]| -> Option<CString> {
        let name = CString::new(name).ok()?;
        let mut candidate = file;
        (safe_name(&name) && set_file_format(&mut candidate, &name, true, None, true).is_ok())
            .then_some(name)
    };
    if let Some(name) = check(name) {
        return Some(name);
    }
    for separator in [
        b" - ".as_slice(),
        b" | ",
        " · ".as_bytes(),
        " — ".as_bytes(),
        b"\"",
    ] {
        for (index, bytes) in name.windows(separator.len()).enumerate() {
            if bytes == separator
                && let Some(name) = check(&name[..index])
            {
                return Some(name);
            }
        }
    }
    None
}

fn explicit_name(tag: &Tag<'_>, datavaults: bool) -> Option<CString> {
    let mut name = if tag.is(b"a") {
        tag.attribute::<160>(c"download")
    } else {
        [0; 160]
    };
    if name[0] == 0 {
        name = tag.attribute(c"data-filename");
    }
    if name[0] == 0
        && datavaults
        && tag.is(b"input")
        && text(&tag.attribute::<128>(c"type"))
            .to_bytes()
            .eq_ignore_ascii_case(b"hidden")
        && text(&tag.attribute::<128>(c"name"))
            .to_bytes()
            .eq_ignore_ascii_case(b"fname")
    {
        name = tag.attribute(c"value");
    }
    if name[0] == 0
        && [c"id", c"class"]
            .iter()
            .any(|key| filename_label(text(&tag.attribute::<128>(key)).to_bytes()))
    {
        name = tag.attribute(c"title");
        if name[0] == 0 {
            name = tag.body();
        }
    }
    let name = text(&name);
    safe_name(name).then(|| name.to_owned())
}

pub(super) fn filename(
    page: &Html<'_>,
    release: &Release,
    datavaults: bool,
) -> Option<(CString, Option<usize>)> {
    let mut heading: Option<(CString, usize)> = None;
    let mut title = None;
    let mut cursor = 0;
    while let Some(tag) = page.next(&mut cursor) {
        if let Some(name) = explicit_name(&tag, datavaults) {
            return Some((name, Some(tag.start)));
        }
        if heading.is_none() && tag.is(b"h1") {
            heading =
                verified_title(text(&tag.body::<160>()), release).map(|name| (name, tag.start));
        }
        if tag.is(b"meta")
            && text(&tag.attribute::<128>(c"property"))
                .to_bytes()
                .eq_ignore_ascii_case(b"og:title")
            && let Some(name) = verified_title(text(&tag.attribute::<512>(c"content")), release)
            && name.count_bytes() < 160
        {
            title = Some(name);
        }
        if title.is_none() && tag.is(b"title") {
            title = verified_title(text(&tag.body::<512>()), release)
                .filter(|name| name.count_bytes() < 160);
        }
    }
    if let Some(title) = title {
        let anchor = heading.and_then(|(heading, anchor)| {
            title
                .to_bytes()
                .eq_ignore_ascii_case(heading.to_bytes())
                .then_some(anchor)
        });
        Some((title, anchor))
    } else {
        heading.map(|(name, anchor)| (name, Some(anchor)))
    }
}

pub(super) struct Size {
    pub(super) bytes: i64,
    pub(super) exact: bool,
    consumed: usize,
}

pub(super) fn size_value(input: &[u8], structured: bool) -> Option<Size> {
    const UNITS: &[(&[u8], f64)] = &[
        (b"KiB", 1024.0),
        (b"MiB", 1048576.0),
        (b"GiB", 1073741824.0),
        (b"TiB", 1099511627776.0),
        (b"KB", 1000.0),
        (b"MB", 1000000.0),
        (b"GB", 1000000000.0),
        (b"TB", 1000000000000.0),
        (b"B", 1.0),
    ];
    let mut length = input
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if length == 0 {
        return None;
    }
    let mut value = input[..length]
        .iter()
        .fold(0.0, |value, byte| value * 10.0 + f64::from(byte - b'0'));
    let decimal = matches!(input.get(length), Some(b'.' | b','))
        && input.get(length + 1).is_some_and(u8::is_ascii_digit);
    if decimal {
        let start = length + 1;
        let digits = input[start..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if input[length] == b',' && digits == 3 && input[0] != b'0' {
            return None;
        }
        let mut scale = 1.0;
        for byte in &input[start..start + digits] {
            scale /= 10.0;
            value += f64::from(byte - b'0') * scale;
        }
        length = start + digits;
    }
    length += input[length..]
        .iter()
        .take_while(|&&byte| space(byte))
        .count();
    let tail = &input[length..];
    let exact = structured && !decimal && matches!(tail, b"" | b"B");
    if exact {
        length = input.len();
    } else {
        let (unit, factor) = UNITS.iter().find(|(unit, _)| {
            tail.get(..unit.len())
                .is_some_and(|text| text.eq_ignore_ascii_case(unit))
                && tail
                    .get(unit.len())
                    .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'/')
        })?;
        value *= factor;
        length += unit.len();
    }
    let bytes = if (1.0..=9_007_199_254_740_991.0).contains(&value) {
        (value + 0.5) as i64
    } else {
        0
    };
    Some(Size {
        bytes,
        exact,
        consumed: length,
    })
}

fn size_label(value: &[u8]) -> bool {
    any_word(
        value,
        &[
            b"size",
            b"filesize",
            b"file_size",
            b"contentSize",
            b"tier-feat",
        ],
    )
}

fn download_label(value: &[u8]) -> bool {
    any_word(value, &[b"download", b"fileinfo", b"file-info"])
}

fn unrelated_size(value: &[u8]) -> bool {
    any_word(
        value,
        &[
            b"premium",
            b"plan",
            b"plans",
            b"pricing",
            b"quota",
            b"storage",
            b"speed",
            b"bandwidth",
            b"demo",
            b"example",
            b"maximum",
            b"max upload",
            b"upload limit",
            b"transfer limit",
            b"daily limit",
            b"per day",
            b"per second",
            b"advertisement",
            b"traffic",
        ],
    )
}

#[derive(Clone, Copy, Default)]
pub(super) struct Choice {
    rank: u32,
    pub(super) size: i64,
    exact: bool,
    pub(super) ambiguous: bool,
}

impl Choice {
    pub(super) fn offer(
        &mut self,
        file: &mut FileMetadata,
        text: &[u8],
        rank: u32,
        structured: bool,
        whole: bool,
    ) {
        if !structured && unrelated_size(text) {
            return;
        }
        let mut at = 0;
        while at < text.len() {
            let byte = text[at];
            let valid = byte.is_ascii_digit()
                && (at == 0 || {
                    let prior = text[at - 1];
                    !prior.is_ascii_alphanumeric() && !b".,-".contains(&prior)
                });
            let candidate = valid.then(|| size_value(&text[at..], structured)).flatten();
            let Some(value) = candidate.filter(|size| size.bytes > 0) else {
                at += 1;
                continue;
            };
            let end = at + value.consumed;
            let suffix = text[end..]
                .iter()
                .skip_while(|&&byte| space(byte))
                .copied()
                .next();
            if suffix == Some(b'/') || (whole && (at != 0 || suffix.is_some())) {
                at += 1;
                continue;
            }
            if let Some(slot) = file.candidates.get_mut(file.candidate_count as usize) {
                *slot = value.bytes;
                file.candidate_count += 1;
            }
            let rank = if value.exact { 4 } else { rank };
            if rank > self.rank {
                *self = Self {
                    rank,
                    size: value.bytes,
                    exact: value.exact,
                    ambiguous: false,
                };
            } else if rank == self.rank && value.bytes != self.size {
                self.ambiguous = true;
            }
            at = end;
        }
    }

    fn write(&self, file: &mut FileMetadata) {
        file.confidence = self.rank;
        file.status = if self.ambiguous {
            Status::Ambiguous
        } else if self.rank == 0 {
            Status::NoSize
        } else {
            Status::Found
        };
        if !self.ambiguous {
            file.size = self.size;
            file.exact = self.exact;
        }
    }
}

fn offer_element(
    page: &Html<'_>,
    tag: &Tag<'_>,
    scoped: &mut SizeScan<'_>,
    metadata: &mut FileMetadata,
) -> Option<usize> {
    let class = tag.attribute::<160>(c"class");
    let id = tag.attribute::<96>(c"id");
    let class = text(&class).to_bytes();
    let id = text(&id).to_bytes();
    let content = tag.body::<512>();
    let content = text(&content).to_bytes();
    let mut specific = size_label(class) || size_label(id);
    let leaf = any_name(tag.name(), &[b"p", b"span", b"td", b"li"]);
    if unrelated_size(class)
        || unrelated_size(id)
        || ((leaf || tag.attribute::<512>(c"data-size")[0] != 0) && unrelated_size(content))
    {
        return tag.close().and_then(|close| {
            page.bytes()[close..]
                .iter()
                .position(|&byte| byte == b'>')
                .map(|offset| close + offset + 1)
        });
    }

    if scoped.buzzheavier && tag.is(b"a") && word(class, b"download-btn") {
        scoped.button_end = tag.close();
    }
    if scoped.button_end.is_some_and(|end| tag.start < end)
        && tag.is(b"span")
        && word(class, b"size")
    {
        scoped.button.offer(metadata, content, 3, false, true);
    }
    let bound = Some(tag.start) == scoped.anchor || download_label(class) || download_label(id);
    let nearby = scoped
        .anchor
        .is_some_and(|anchor| tag.start > anchor && tag.start - anchor < 256);
    let rank = if bound { 3 } else { 2 };
    if size_label(text(&tag.attribute::<64>(c"itemprop")).to_bytes()) {
        specific = true;
        scoped.best.offer(
            metadata,
            text(&tag.attribute::<512>(c"content")).to_bytes(),
            rank,
            true,
            true,
        );
    }
    for key in [
        c"data-size-bytes",
        c"data-size",
        c"data-filesize",
        c"data-file-size",
        c"contentSize",
    ] {
        scoped.best.offer(
            metadata,
            text(&tag.attribute::<512>(key)).to_bytes(),
            rank,
            true,
            true,
        );
    }
    let mut property = tag.attribute::<64>(c"property");
    if property[0] == 0 {
        property = tag.attribute(c"name");
    }
    let property = text(&property).to_bytes();
    let description = any_name(property, &[b"description", b"og:description"]);
    let value = tag.attribute::<512>(c"content");
    let value = text(&value).to_bytes();
    let structured = size_label(property);
    if structured || (description && (!scoped.name.is_empty() || word(value, b"file"))) {
        scoped.best.offer(
            metadata,
            value,
            if structured { 2 } else { 1 },
            structured,
            false,
        );
    }

    let text_element = any_name(
        tag.name(),
        &[
            b"span", b"p", b"dd", b"td", b"tr", b"li", b"b", b"strong", b"div", b"main", b"a",
            b"button",
        ],
    );
    if !content.is_empty() && (specific || bound || text_element) {
        let named = !scoped.name.is_empty() && find(content, scoped.name).is_some();
        let file_size = find(content, b"file size");
        if content
            .get(..5)
            .is_some_and(|value| value.eq_ignore_ascii_case(b"size:"))
        {
            let line = content
                .split(|&byte| byte == b'\n')
                .next()
                .unwrap_or_default();
            scoped.best.offer(metadata, &line[5..], 3, false, false);
        } else if let Some(offset) = file_size.filter(|_| !unrelated_size(content)) {
            scoped
                .best
                .offer(metadata, &content[offset..], 3, false, false);
        } else if specific || bound || named || nearby || download_label(content) {
            let rank = if bound || named || nearby { 3 } else { 2 };
            scoped.best.offer(metadata, content, rank, false, false);
        } else if scoped.anchor.is_none() && scoped.name.is_empty() {
            scoped.best.offer(metadata, content, 1, false, true);
        }
    }

    if specific || bound || nearby {
        let start = tag.end + 1;
        let remaining = &page.bytes()[start..];
        let count = remaining
            .iter()
            .position(|&byte| byte == b'<')
            .unwrap_or(remaining.len());
        let mut value = [0; 512];
        if count < value.len() && markup::decode(&remaining[..count], &mut value) {
            scoped.best.offer(
                metadata,
                text(&value).to_bytes(),
                if specific { 2 } else { 1 },
                false,
                false,
            );
        }
    }
    None
}

struct SizeScan<'a> {
    best: Choice,
    button: Choice,
    anchor: Option<usize>,
    name: &'a [u8],
    buzzheavier: bool,
    button_end: Option<usize>,
}

fn offer_json(page: &Html<'_>, scoped: &mut SizeScan<'_>, file: &mut FileMetadata) {
    let mut cursor = 0;
    let bytes = page.bytes();
    while let Some(offset) = find(&bytes[cursor..], b"<script") {
        let start = cursor + offset;
        cursor = start + 7;
        let Some(end) = bytes[start..]
            .iter()
            .position(|&byte| byte == b'>')
            .map(|offset| start + offset)
        else {
            break;
        };
        let tag = Tag { page, start, end };
        let media = tag.attribute::<48>(c"type");
        if !any_name(
            text(&media).to_bytes(),
            &[b"application/ld+json", b"application/json"],
        ) {
            continue;
        }
        let Some(count) = find(&bytes[end + 1..], b"</script>").filter(|&count| count < 32768)
        else {
            continue;
        };
        let parsed =
            JsonDocument(unsafe { json::cJSON_ParseWithLength(page.pointer(end + 1), count) });
        let name = parsed.text(c"name").to_bytes();
        if !(name.is_empty() || scoped.name.is_empty() || name == scoped.name) {
            continue;
        }
        for key in [c"sizeBytes", c"fileSize", c"contentSize"] {
            let field = parsed.field(key);
            let value = unsafe { json::cJSON_GetStringValue(field) };
            if !value.is_null() {
                let value = unsafe { CStr::from_ptr(value) };
                scoped.best.offer(file, value.to_bytes(), 2, true, true);
            } else if let Some(number) = json::integer(field, 1, 9_007_199_254_740_991) {
                scoped
                    .best
                    .offer(file, number.to_string().as_bytes(), 2, true, true);
            }
        }
    }
}

pub(super) fn page_size(
    page: &Html<'_>,
    anchor: Option<usize>,
    name: &[u8],
    buzzheavier: bool,
    file: &mut FileMetadata,
) {
    let mut scoped = SizeScan {
        best: Choice::default(),
        button: Choice::default(),
        anchor,
        name,
        buzzheavier,
        button_end: None,
    };
    if !page.bytes().contains(&b'<') {
        scoped.best.offer(file, page.bytes(), 1, false, false);
    }
    let mut cursor = 0;
    while let Some(tag) = page.next(&mut cursor) {
        if !tag.name().is_empty()
            && let Some(next) = offer_element(page, &tag, &mut scoped, file)
        {
            cursor = next;
        }
    }
    offer_json(page, &mut scoped, file);
    if scoped.button.rank > 0 && !scoped.best.exact {
        scoped.best = scoped.button;
    }
    scoped.best.write(file);
}

pub(super) fn page_link(
    html: &CStr,
    url: &CStr,
    release: &Release,
    locator: Option<&Release>,
    link: &mut PageLink,
) -> c_int {
    let page = Html(html);
    let mut cursor = 0;
    while let Some(tag) = page.next(&mut cursor) {
        if !tag
            .raw()
            .get(1..3)
            .is_some_and(|prefix| prefix[0].eq_ignore_ascii_case(&b'a') && space(prefix[1]))
        {
            continue;
        }
        let href = tag.attribute::<2048>(c"href");
        let Some(address) = resolved_url(url, text(&href), 2048).filter(|address| {
            href[0] != 0
                && address.as_c_str() != url
                && browser_provider(address.to_bytes()).is_empty()
        }) else {
            continue;
        };
        let mut candidate = PageLink::EMPTY;
        set(&mut candidate.url, address.to_bytes());
        let (download, name) = tag.present_attribute::<160>(c"download");
        let name = text(&name);
        if !name.is_empty() {
            if !safe_name(name) {
                continue;
            }
            set(&mut candidate.filename, name.to_bytes());
            candidate.pinned = true;
        } else if !unsafe {
            provider_disposition_name(
                address.as_ptr(),
                candidate.filename.as_mut_ptr(),
                candidate.filename.len(),
            )
        } {
            candidate.filename[0] = 0;
            if let Some(name) = url_filename(&address, candidate.filename.len()) {
                set(&mut candidate.filename, &name);
            }
        }
        let name = text(&candidate.filename);
        if let Some(locator) = locator {
            let mut expected = *locator;
            if expected.filename[0] == 0 && safe_name(name) {
                match set_file_format(&mut expected, name, true, None, true) {
                    Err(FileError::Invalid) => {
                        if candidate.pinned {
                            set(&mut expected.filename, name.to_bytes());
                        }
                    }
                    Err(_) => continue,
                    Ok(()) => {}
                }
            }
            if !unsafe { provider_capture_url(&expected, address.as_ptr()) } {
                continue;
            }
            if expected.filename[0] != 0 {
                candidate.filename = expected.filename;
                candidate.pinned = true;
            }
        } else {
            let mut file = *release;
            match set_file_format(&mut file, name, true, None, true) {
                Ok(()) => candidate.recognized = true,
                Err(FileError::Invalid) => {}
                Err(_) => continue,
            }
            if !download
                && !candidate.recognized
                && !any_name(
                    text(&tag.body::<96>()).to_bytes(),
                    &[b"Download", b"Download file"],
                )
            {
                continue;
            }
        }
        if !safe_name(text(&candidate.filename)) {
            candidate.filename[0] = 0;
        }
        if link.url[0] != 0 {
            if text(&link.url) != text(&candidate.url)
                || text(&link.filename) != text(&candidate.filename)
            {
                return -2;
            }
            candidate.pinned |= link.pinned;
        }
        *link = candidate;
    }
    if link.url[0] == 0 { -1 } else { 0 }
}

// Handled in Rust so a listing candidate and a verified provider page use the
// same native host-specific matcher.
pub(super) fn capture_url(release: &Release, address: &CStr) -> bool {
    unsafe { provider_capture_url(release, address.as_ptr()) }
}

fn linked_filename(page: &Html<'_>, url: &CStr, release: &Release) -> Option<CString> {
    let mut link = PageLink::EMPTY;
    let result = page_link(page.0, url, release, None, &mut link);
    (result == 0 && (link.pinned || link.recognized)).then(|| text(&link.filename).to_owned())
}

pub(super) fn page_metadata(
    page: &Html<'_>,
    url: &CStr,
    release: &Release,
    metadata: &mut FileMetadata,
) {
    let provider = browser_provider(url.to_bytes());
    let filename = filename(page, release, provider == c"datavaults")
        .or_else(|| linked_filename(page, url, release).map(|name| (name, None)));
    let (name, anchor) = filename
        .as_ref()
        .map_or((c"", None), |(name, anchor)| (name.as_c_str(), *anchor));
    page_size(
        page,
        anchor,
        name.to_bytes(),
        provider == c"buzzheavier",
        metadata,
    );
    let title = find(page.bytes(), b"<title>").map(|start| Tag {
        page,
        start,
        end: start + 6,
    });
    if title.is_some_and(|tag| any_word(text(&tag.body::<512>()).to_bytes(), &[b"LZ4", b"ZSTD"])) {
        metadata.status = Status::Unsupported;
        metadata.size = 0;
        metadata.exact = false;
    } else if filename.is_some() {
        let mut file = *release;
        match set_file_format(&mut file, name, true, None, true) {
            Ok(())
                if release.compression[0] == 0
                    || text(&file.compression) == text(&release.compression) =>
            {
                file_metadata(&file, metadata);
            }
            Err(FileError::Invalid) => {
                if safe_name(name) {
                    set(&mut metadata.filename, name.to_bytes());
                }
            }
            _ => {
                metadata.status = Status::Unsupported;
                metadata.size = 0;
                metadata.confidence = 0;
                metadata.exact = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_datavaults_and_sharer_pages_give_their_file_name() {
        let page = c"<html><head><title>Download PPSA03190 exfat</title></head><body><form><input type=\"hidden\" name=\"id\" value=\"031dx2d6gmvo\"><input type=\"hidden\" name=\"fname\" value=\"PPSA03190.exfat\"></form></body></html>";
        let url = c"https://datavaults.co/031dx2d6gmvo/PPSA03190.exfat";
        let mut file = Release::empty();
        file.remote_page = true;
        let datavaults = browser_provider(url.to_bytes()) == c"datavaults";
        assert!(datavaults);
        let (name, _) = filename(&Html(page), &file, datavaults).unwrap();
        assert_eq!(name.as_c_str(), c"PPSA03190.exfat");
        let sharer = c"<html><head><title>13_DLCs_Scene[PSPKG.com].zip</title></head><body><dl><dt>File size</dt><dd><span>5.3 MB</span></dd></dl></body></html>";
        let (name, _) = filename(&Html(sharer), &file, false).unwrap();
        assert_eq!(name.as_c_str(), c"13_DLCs_Scene[PSPKG.com].zip");
    }

    #[test]
    fn page_sizes_rank_exact_evidence_above_estimates() {
        // structured sizes are exact and text units are estimates
        {
            assert!(size_value(b"43123456789", true).unwrap().exact);
            let size = size_value(b"42.25 GiB", false).unwrap();
            assert_eq!(size.bytes, 45_365_592_064);
            assert!(!size.exact);
            assert!(size_value(b"1,200 GB", false).is_none());
            assert!(size_value(b"3 MB/s", false).is_none());
        }
        // equal rank disagreements are ambiguous until more precise evidence
        {
            let mut file = FileMetadata::EMPTY;
            let mut choice = Choice::default();
            choice.offer(&mut file, b"File size: 1 MB", 3, false, false);
            choice.offer(&mut file, b"File size: 2 MB", 3, false, false);
            assert!(choice.ambiguous);
            choice.offer(&mut file, b"999 GB upload limit", 3, false, false);
            assert_eq!(file.candidate_count, 2);
            choice.offer(&mut file, b"999999", 2, true, true);
            choice.write(&mut file);
            assert!(file.status == Status::Found);
            assert_eq!(file.size, 999999);
            assert!(file.exact);
        }
    }
}
