mod content;
mod ffi;

#[cfg(feature = "backend")]
pub(crate) use content::named_kind;
pub use content::{ContentKind, content_kind};
#[cfg(feature = "backend")]
pub(crate) use ffi::{PspkgLink, pspkg_scan_links};

use std::cmp::Ordering;
use std::str;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

const ORIGIN: &str = "https://pspkg.com";
const PAGE_LIMIT: usize = 2048;
const LINK_ROUTE: &str = "download.php?";
pub const LINK_LIMIT: usize = 64;
static TEST_ORIGIN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page<'a> {
    pub platform: &'a str,
    pub game_id: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkIds<'a> {
    pub edition: &'a str,
    pub link: &'a str,
}

fn prefix(url: &str) -> Option<(&str, &str)> {
    if let Some(path) = url
        .strip_prefix(ORIGIN)
        .filter(|path| path.starts_with('/'))
    {
        return Some((ORIGIN, path));
    }
    if fixture_origin_allowed()
        && let Some(rest) = url.strip_prefix("http://127.0.0.1:")
        && let Some((port, _)) = rest.split_once('/')
        && port.parse::<u16>().is_ok_and(|port| port != 0)
    {
        return Some(url.split_at("http://127.0.0.1:".len() + port.len()));
    }
    None
}

fn section(path: &str) -> Option<(&str, &str)> {
    let (platform, name) = path.strip_prefix('/')?.split_once('/')?;
    matches!(platform, "ps4" | "ps5").then_some((platform, name))
}

fn valid_id(id: &str) -> bool {
    (1..=12).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn game_id(name: &str) -> Option<&str> {
    let name_without_suffix = name.strip_suffix(".html")?;
    if name.starts_with('.')
        || name.contains("..")
        || name_without_suffix.contains(".html")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return None;
    }
    let (_, id) = name_without_suffix.rsplit_once('-')?;
    valid_id(id).then_some(id)
}

pub fn download_page(game: &str) -> Option<String> {
    let (host, path) = prefix(game)?;
    let (platform, name) = section(path)?;
    game_id(name)?;
    if name.starts_with("download-") {
        return None;
    }
    Some(format!("{host}/{platform}/download-{name}"))
}

pub fn page_matches(game: &str, page: &str) -> bool {
    let Some(expected) = download_page(game).filter(|page| page.len() < PAGE_LIMIT) else {
        return false;
    };
    let Some(query) = page.strip_prefix(&expected) else {
        return false;
    };
    query.is_empty()
        || query.strip_prefix("?id=").is_some_and(|id| {
            prefix(game)
                .and_then(|(_, path)| section(path))
                .and_then(|(_, name)| game_id(name))
                == Some(id)
        })
}

pub fn page_identity(page: &str) -> Option<Page<'_>> {
    let (host, path) = prefix(page)?;
    let (platform, name) = section(path)?;
    let name = name.strip_prefix("download-")?;
    let (name, query) = name
        .split_once('?')
        .map_or((name, None), |(name, query)| (name, Some(query)));
    if name.starts_with("download-")
        || host.len() + platform.len() + name.len() + 2 + 9 >= PAGE_LIMIT
    {
        return None;
    }
    let id = game_id(name)?;
    if query.is_some_and(|query| query.strip_prefix("id=") != Some(id)) {
        return None;
    }
    Some(Page {
        platform,
        game_id: id,
    })
}

fn fields(query: &str) -> impl Iterator<Item = Option<(&str, &str)>> {
    query.split_terminator('&').map(|part| {
        let (key, value) = part.split_once('=')?;
        (!key.is_empty() && !part.contains('#')).then_some((key, value))
    })
}

pub fn page_redirect(page: &str, redirect: &str) -> bool {
    let Some(((host, path), (redirect_host, redirected))) = prefix(page).zip(prefix(redirect))
    else {
        return false;
    };
    let redirected = if redirected.starts_with("/ar/") {
        &redirected[3..]
    } else {
        redirected
    };
    let split = |path: &str| path.find('?').unwrap_or(path.len());
    let destination = &redirected[..split(redirected)];
    if host != redirect_host || &path[..split(path)] != destination {
        return false;
    }
    let Some(query) = redirected.get(destination.len() + 1..) else {
        return true;
    };
    let Some(page) = page_identity(page) else {
        return false;
    };
    fields(query).all(|field| {
        field.is_some_and(|(key, value)| {
            if key.eq_ignore_ascii_case("id") || key.eq_ignore_ascii_case("game_id") {
                value == page.game_id
            } else {
                matches!(key, "slug" | "lang")
            }
        })
    })
}

pub fn link_ids<'a>(
    url: &'a str,
    page: &str,
    platform: &str,
    game_id: &str,
) -> Option<LinkIds<'a>> {
    if url.len() >= PAGE_LIMIT
        || !url
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'\\')
        || page_identity(page)? != (Page { platform, game_id })
    {
        return None;
    }
    let (host, path) = prefix(url)?;
    if prefix(page)?.0 != host {
        return None;
    }
    let (section, route) = section(path)?;
    if section != platform {
        return None;
    }
    route_ids(route, game_id)
}

fn route_ids<'a>(route: &'a str, game_id: &str) -> Option<LinkIds<'a>> {
    let mut game = None;
    let mut edition = None;
    let mut link = None;
    for field in fields(route.strip_prefix(LINK_ROUTE)?) {
        let (key, id) = field?;
        let target = match key {
            "game_id" => &mut game,
            "edition_id" => &mut edition,
            "link_id" => &mut link,
            _ => continue,
        };
        if target.is_some() || !valid_id(id) {
            return None;
        }
        *target = Some(id);
    }
    if game != Some(game_id) {
        return None;
    }
    Some(LinkIds {
        edition: edition?,
        link: link?,
    })
}

fn trim_space(text: &[u8]) -> &[u8] {
    &text[text
        .iter()
        .take_while(|byte| b" \t\r\n\x0c".contains(byte))
        .count()..]
}

fn js_assignment<'a>(html: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    for (index, candidate) in html.windows(name.len()).enumerate() {
        if candidate != name {
            continue;
        }
        let before = &html[..index];
        let spaces = before
            .iter()
            .rev()
            .take_while(|byte| b" \t\r\n\x0c".contains(byte))
            .count();
        if spaces == 0 {
            continue;
        }
        let token = &before[..index - spaces];
        let len = token
            .iter()
            .rev()
            .take_while(|byte| byte.is_ascii_alphanumeric() || b"_$".contains(byte))
            .count();
        if !matches!(&token[token.len() - len..], b"var" | b"let" | b"const") {
            continue;
        }
        if let Some(value) = trim_space(&html[index + name.len()..]).strip_prefix(b"=") {
            return Some(trim_space(value));
        }
    }
    None
}

pub fn resolve_form(html: &[u8]) -> Option<(String, u32)> {
    let (&quote, value) = js_assignment(html, b"CSRF_TOKEN")?.split_first()?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    let length = value
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(byte))
        .count();
    if !(1..=128).contains(&length) || value.get(length) != Some(&quote) {
        return None;
    }
    let wait = js_assignment(html, b"TOTAL")
        .and_then(|timer| {
            let digits = digit_count(timer);
            if digits == 0 || !trim_space(&timer[digits..]).starts_with(b";") {
                return None;
            }
            Some(timer[..digits].iter().fold(0u32, |value, byte| {
                (value * 10 + u32::from(byte - b'0')).min(29)
            }))
        })
        .map_or(6500, |seconds| (seconds * 1000 + 1500).min(30000));
    Some((
        format!(
            "csrf={}&dl_action=resolve",
            str::from_utf8(&value[..length]).ok()?
        ),
        wait,
    ))
}

fn digit_count(text: &[u8]) -> usize {
    text.iter().take_while(|byte| byte.is_ascii_digit()).count()
}

pub fn title_id_offset(text: &[u8]) -> Option<usize> {
    text.windows(9).enumerate().find_map(|(index, candidate)| {
        let bounded = (index == 0 || !text[index - 1].is_ascii_alphanumeric())
            && !text.get(index + 9).is_some_and(u8::is_ascii_alphanumeric);
        let title = candidate[..4].eq_ignore_ascii_case(b"PPSA")
            || candidate[..4].eq_ignore_ascii_case(b"CUSA");
        (bounded && title && digit_count(&text[index + 4..]) == 5).then_some(index)
    })
}

fn version_as_size(tail: &[u8]) -> bool {
    let skip = tail.iter().take_while(|byte| b" \t".contains(byte)).count();
    let tail = &tail[skip..];
    [
        b"KB".as_slice(),
        b"MB",
        b"GB",
        b"TB",
        b"KiB",
        b"MiB",
        b"GiB",
        b"TiB",
    ]
    .iter()
    .any(|unit| {
        tail.get(..unit.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(unit))
            && !tail.get(unit.len()).is_some_and(u8::is_ascii_alphanumeric)
    })
}

fn find_version(text: &[u8], filename: bool, display: bool, cap: usize) -> Option<&str> {
    let id = title_id_offset(text);
    let mut best = None;
    let mut rank = 0;
    let mut start = 0;
    while start < text.len() {
        let token = start;
        start += 1;
        if token > 0 && text[token - 1].is_ascii_alphanumeric() {
            continue;
        }
        let marked = matches!(text[token], b'v' | b'V');
        let mut number = token + usize::from(marked);
        if !text.get(number).is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let mut end = number;
        let mut widths = [0; 3];
        let mut parts = 0;
        loop {
            let width = digit_count(&text[end..]);
            if let Some(part) = widths.get_mut(parts) {
                *part = width;
            }
            end += width;
            parts += 1;
            if text.get(end) != Some(&b'.')
                || !text.get(end + 1).is_some_and(u8::is_ascii_digit)
                || (filename && text[end..].eq_ignore_ascii_case(b".7z"))
            {
                break;
            }
            end += 1;
        }
        start = end;
        if text.get(end).is_some_and(u8::is_ascii_alphanumeric) || version_as_size(&text[end..]) {
            continue;
        }
        let separators = |part: &[u8]| part.iter().all(|byte| b" \t._-:()[]".contains(byte));
        let adjacent = parts > 1
            && id.is_some_and(|id| {
                (end < id && separators(&text[end..id]))
                    || (id + 9 < token && separators(&text[id + 9..token]))
            });
        let extended = parts > 3 || widths.iter().any(|&width| width > 3);
        if extended && !(display && parts > 1 && (marked || adjacent)) {
            continue;
        }
        let candidate_rank = match (adjacent, marked) {
            (true, true) => 5,
            (true, false) => 4,
            (false, true) => 3,
            (false, false) if filename && parts > 1 && widths[0] <= 2 => {
                1 + u8::from(widths[0] == 2 && widths[1] == 3)
            }
            _ => 0,
        };
        if candidate_rank <= rank {
            continue;
        }
        if !display {
            while text[number] == b'0' && text.get(number + 1).is_some_and(u8::is_ascii_digit) {
                number += 1;
            }
            if parts == 2 && widths[1] == 3 && text[end - 1] == b'0' {
                end -= 1;
            }
        }
        if end - number < cap {
            best = str::from_utf8(&text[number..end]).ok();
            rank = candidate_rank;
        }
    }
    best
}

pub fn version<'a>(
    edition: &'a [u8],
    filename: &'a [u8],
    display: bool,
    capacity: usize,
) -> Option<&'a str> {
    find_version(edition, false, display, capacity)
        .or_else(|| find_version(filename, true, display, capacity))
}

pub fn compare_versions(a: &[u8], b: &[u8]) -> Ordering {
    if a.is_empty() || b.is_empty() {
        return b.is_empty().cmp(&a.is_empty());
    }
    let (mut a, mut b) = (a, b);
    while !a.is_empty() || !b.is_empty() {
        a = &a[a.iter().take_while(|&&byte| byte == b'0').count()..];
        b = &b[b.iter().take_while(|&&byte| byte == b'0').count()..];
        let (alen, blen) = (digit_count(a), digit_count(b));
        let order = alen.cmp(&blen).then_with(|| a[..alen].cmp(&b[..blen]));
        if order != Ordering::Equal {
            return order;
        }
        (a, b) = (&a[alen..], &b[blen..]);
        if (!a.is_empty() && !a.starts_with(b".")) || (!b.is_empty() && !b.starts_with(b".")) {
            return Ordering::Equal;
        }
        a = a.strip_prefix(b".").unwrap_or(a);
        b = b.strip_prefix(b".").unwrap_or(b);
    }
    Ordering::Equal
}

fn patch_components(text: &[u8]) -> Option<Vec<(u32, usize)>> {
    let mut parts = Vec::new();
    for part in text.split(|byte| *byte == b'.') {
        if !(1..=3).contains(&part.len()) || digit_count(part) != part.len() || parts.len() == 3 {
            return None;
        }
        let value = part
            .iter()
            .fold(0, |value, &digit| value * 10 + u32::from(digit - b'0'));
        parts.push((value, part.len()));
    }
    Some(parts)
}

pub fn patch_matches(version: &[u8], patch: &[u8], ps5: bool) -> bool {
    let Some((version, patch)) = patch_components(version).zip(patch_components(patch)) else {
        return false;
    };
    if version.len() < 2 || patch.len() != if ps5 { 3 } else { 2 } || version[0].0 != patch[0].0 {
        return false;
    }
    if version.len() == patch.len() {
        return version
            .iter()
            .zip(patch)
            .all(|(version, patch)| version.0 == patch.0);
    }
    ps5 && version.len() == 2
        && (version[1].0 == patch[1].0
            || version[1].0 * 10u32.pow(patch[1].1.saturating_sub(version[1].1) as u32)
                == patch[1].0)
}

#[derive(Debug, PartialEq, Eq)]
pub struct CapturedLink {
    pub edition: String,
    pub id: String,
    pub url: String,
}

#[derive(Clone, Copy)]
struct Capture<'a> {
    bytes: &'a [u8],
    stride: usize,
}

impl Capture<'_> {
    fn peek(self) -> Option<u8> {
        if self.stride == 2 && self.bytes.get(1) != Some(&0) {
            return None;
        }
        self.bytes.first().copied()
    }

    fn advance(&mut self) {
        self.bytes = &self.bytes[self.stride..];
    }

    fn literal(&mut self, expected: &[u8]) -> Option<()> {
        let mut next = *self;
        for &byte in expected {
            if next.peek()? != byte {
                return None;
            }
            next.advance();
        }
        *self = next;
        Some(())
    }

    fn link(mut self, platform: &str, game: &str) -> Option<CapturedLink> {
        let mut route = String::from(LINK_ROUTE);
        while let Some(byte) = self
            .peek()
            .filter(|byte| byte.is_ascii_graphic() && !b"\"'<>`\\".contains(byte))
        {
            if ORIGIN.len() + platform.len() + 2 + route.len() + 1 >= PAGE_LIMIT {
                return None;
            }
            route.push(char::from(byte));
            if byte != b'&' || self.literal(b"&amp;").is_none() {
                self.advance();
            }
        }
        if self.peek() == Some(b'\\') && self.literal(br#"\""#).is_none() {
            return None;
        }
        let ids = route_ids(&route, game)?;
        Some(CapturedLink {
            url: format!("{ORIGIN}/{platform}/{route}"),
            edition: ids.edition.to_owned(),
            id: ids.link.to_owned(),
        })
    }
}

fn capture_boundary(bytes: &[u8], index: usize, stride: usize, platform: &str) -> bool {
    let delimiter_before = |start: usize| {
        start.checked_sub(stride).is_none_or(|before| {
            let byte = bytes[before];
            byte == 0 || byte.is_ascii_whitespace() || b"\"'<>`".contains(&byte)
        })
    };
    if delimiter_before(index) {
        return true;
    }
    let prefixes: [&[u8]; 2] = if platform == "ps5" {
        [b"/ps5/", b"https://pspkg.com/ps5/"]
    } else {
        [b"/ps4/", b"https://pspkg.com/ps4/"]
    };
    prefixes.into_iter().any(|prefix| {
        index
            .checked_sub(prefix.len() * stride)
            .is_some_and(|start| {
                let mut capture = Capture {
                    bytes: &bytes[start..index],
                    stride,
                };
                delimiter_before(start) && capture.literal(prefix).is_some()
            })
    })
}

pub fn captured_links<'a>(
    bytes: &'a [u8],
    platform: &'a str,
    game: &'a str,
) -> impl Iterator<Item = CapturedLink> + 'a {
    [1, 2].into_iter().flat_map(move |stride| {
        bytes.iter().enumerate().filter_map(move |(index, &byte)| {
            if byte != b'd' || !matches!(platform, "ps4" | "ps5") || !valid_id(game) {
                return None;
            }
            let mut capture = Capture {
                bytes: &bytes[index..],
                stride,
            };
            capture.literal(LINK_ROUTE.as_bytes())?;
            if !capture_boundary(bytes, index, stride, platform) {
                return None;
            }
            capture.link(platform, game)
        })
    })
}

pub fn append_captured_links(
    bytes: &[u8],
    platform: &str,
    game: &str,
    listing: &mut Vec<CapturedLink>,
) {
    append_with_limit(bytes, platform, game, listing, LINK_LIMIT);
}

fn append_with_limit(
    bytes: &[u8],
    platform: &str,
    game: &str,
    listing: &mut Vec<CapturedLink>,
    limit: usize,
) {
    if listing.len() >= limit {
        return;
    }
    for link in captured_links(bytes, platform, game) {
        if !listing
            .iter()
            .any(|existing| existing.edition == link.edition && existing.id == link.id)
        {
            listing.push(link);
            if listing.len() >= limit {
                break;
            }
        }
    }
}

#[doc(hidden)]
pub fn allow_fixture_origin() {
    TEST_ORIGIN.store(true, AtomicOrdering::Relaxed);
}

pub(crate) fn fixture_origin_allowed() -> bool {
    TEST_ORIGIN.load(AtomicOrdering::Relaxed)
}
