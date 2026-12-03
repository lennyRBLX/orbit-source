use std::{
    ffi::{CStr, CString, c_char, c_int, c_ulong, c_void},
    sync::Mutex,
};

use crate::title_id::Platform;

use super::super::{
    json::{self, Json},
    provider_network::public_url,
    release::{Release, set, text},
    state_lock::OrbitLock,
};

const MAX_URL: usize = 2048;
const RESIZED_URL: usize = 2300;
pub(super) const CANDIDATES: usize = 3;

unsafe extern "C" {
    fn orbit_catalog_view_curated_locked() -> *const Json;
    fn orbit_art_addons_locked() -> *const Json;
    fn orbit_remote_rows_locked(count: *mut usize) -> *mut Release;
    fn catalog_generation_locked() -> c_ulong;
    fn catalog_archive_game_locked(game_id: *const c_char) -> *const Json;
    fn catalog_archive_art_is_icon(game: *const Json, url: *const c_char) -> bool;
    fn release_find(id: *const c_char) -> *const Release;
    fn release_find_into_locked(id: *const c_char, out: *mut Release) -> *const Release;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn remote_link_listed_locked(release: *const c_void) -> bool;
    fn remote_patch_artwork_term(release: *const Release) -> *const c_char;
    fn library_icon_url(id: *const c_char, out: *mut c_char, cap: usize) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Cover,
    Hero,
    Thumbnail,
    Background,
    KeyArt,
    DetailThumbnail,
    Icon,
    TextLogo,
    Preview { index: usize, full: bool },
}

impl Kind {
    pub(super) fn parse(kind: &CStr) -> Option<Self> {
        Some(match kind.to_bytes() {
            b"cover" => Self::Cover,
            b"hero" => Self::Hero,
            b"thumbnail" => Self::Thumbnail,
            b"background" => Self::Background,
            b"key-art" => Self::KeyArt,
            b"detail-thumbnail" => Self::DetailThumbnail,
            b"icon" => Self::Icon,
            b"text-logo" => Self::TextLogo,
            value => {
                let digits = value.strip_prefix(b"preview-")?;
                let (digits, full) = match digits.strip_prefix(b"full-") {
                    Some(digits) => (digits, true),
                    None => (digits, false),
                };
                Self::Preview {
                    index: preview_index(digits)?,
                    full,
                }
            }
        })
    }

    pub(super) fn proxy(self) -> bool {
        matches!(self, Self::Cover | Self::Hero | Self::Thumbnail)
    }

    fn resize_width(self) -> u32 {
        match self {
            Self::Hero | Self::Background | Self::KeyArt => 1920,
            Self::Thumbnail | Self::DetailThumbnail => 800,
            Self::Preview { full: true, .. } => 1920,
            Self::Preview { full: false, .. } => 480,
            _ => 600,
        }
    }
}

fn preview_index(digits: &[u8]) -> Option<usize> {
    if !(1..=2).contains(&digits.len()) || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = digits
        .iter()
        .fold(0, |value, byte| value * 10 + usize::from(byte - b'0'));
    (number < 64).then_some(number)
}

pub(super) fn identifier(id: &CStr) -> bool {
    let bytes = id.to_bytes();
    !matches!(bytes, b"" | b"." | b"..")
        && bytes.len() < Release::empty().game_id.len()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(byte))
}

fn member(node: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(node, key.as_ptr()) }
}

fn value<'a>(node: *const Json, key: &CStr, _lock: &'a OrbitLock) -> &'a CStr {
    unsafe { json::text(node, key) }
}

fn string(node: *const Json, _lock: &OrbitLock) -> Option<&CStr> {
    let text = unsafe { json::cJSON_GetStringValue(node) };
    (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) })
}

fn curated(_lock: &OrbitLock) -> [*const Json; 2] {
    unsafe {
        [
            orbit_catalog_view_curated_locked(),
            orbit_art_addons_locked(),
        ]
    }
}

fn candidate(url: &CStr) -> bool {
    url.count_bytes() < MAX_URL
        && url.to_bytes().starts_with(b"https://")
        && public_url(Some(url), false)
}

fn add(out: &mut Vec<CString>, limit: usize, url: &CStr) {
    if out.len() < limit && candidate(url) && !out.iter().any(|current| current.as_c_str() == url) {
        out.push(url.to_owned());
    }
}

fn archive_urls(game: *const Json, kind: Kind, browser: bool, lock: &OrbitLock) -> Vec<CString> {
    let mut urls = Vec::new();
    match kind {
        Kind::Cover => {
            for key in [c"iconUrl", c"iconFallbackUrl", c"iconAlternateUrl"] {
                add(&mut urls, CANDIDATES, value(game, key, lock));
            }
        }
        Kind::TextLogo | Kind::Background | Kind::KeyArt | Kind::DetailThumbnail => {
            let field = match kind {
                Kind::TextLogo => c"textLogo",
                Kind::Background => c"backgroundUrl",
                _ => c"keyArt",
            };
            add(&mut urls, 1, value(game, field, lock));
        }
        Kind::Preview { index, .. } => {
            let image = unsafe { json::children(member(game, c"previewUrls")) }.nth(index);
            if let Some(url) = image.and_then(|image| string(image, lock)) {
                add(&mut urls, 1, url);
            }
        }
        _ => {
            let limit = if browser { CANDIDATES } else { 2 };
            if kind == Kind::Hero {
                add(&mut urls, limit, value(game, c"backgroundUrl", lock));
            }
            add(&mut urls, limit, value(game, c"keyArt", lock));
            for image in unsafe { json::children(member(game, c"previewUrls")) } {
                if urls.len() == limit {
                    break;
                }
                if let Some(url) = string(image, lock)
                    && (!browser || !unsafe { catalog_archive_art_is_icon(game, url.as_ptr()) })
                {
                    add(&mut urls, limit, url);
                }
            }
        }
    }
    urls
}

fn patch_fallback(
    release: &Release,
    entry: *const Json,
    kind: Kind,
    lock: &OrbitLock,
) -> Option<CString> {
    let term = unsafe { CStr::from_ptr(remote_patch_artwork_term(release)) };
    if term.is_empty() || kind == Kind::Hero {
        return None;
    }
    let platform = text(&release.platform);
    if kind == Kind::Thumbnail {
        let prefix = if platform == c"ps5" {
            b"https://cdn.prosperopatches.com/titles/".as_slice()
        } else {
            b"https://cdn.orbispatches.com/titles/"
        };
        for key in [c"hero", c"cover"] {
            let url = value(entry, key, lock);
            if url.to_bytes().starts_with(prefix) && url.count_bytes() < MAX_URL {
                return Some(url.to_owned());
            }
        }
    }
    let mut url = b"patch:".to_vec();
    url.extend_from_slice(platform.to_bytes());
    url.push(b':');
    url.extend_from_slice(term.to_bytes());
    (url.len() < MAX_URL).then(|| CString::new(url).expect("patch name has no NUL"))
}

fn search<'a>(game_id: &CStr, lock: &'a OrbitLock) -> Option<(*const Json, &'a Release)> {
    for catalogue in curated(lock) {
        for row in unsafe { json::children(catalogue) } {
            if value(row, c"gameId", lock) != game_id {
                continue;
            }
            let release = unsafe { release_find(value(row, c"id", lock).as_ptr()) };
            if let Some(release) = unsafe { release.as_ref() }
                && unsafe { source_enabled_locked(std::ptr::from_ref(release).cast()) }
            {
                return Some((row, release));
            }
        }
    }
    if game_id.to_bytes().starts_with(b"rs-") {
        let mut count = 0;
        let rows = unsafe { orbit_remote_rows_locked(&mut count) };
        if count != 0 && !rows.is_null() {
            let rows = unsafe { std::slice::from_raw_parts(rows, count) };
            for release in rows {
                if text(&release.game_id) == game_id
                    && unsafe {
                        source_enabled_locked(std::ptr::from_ref(release).cast())
                            && remote_link_listed_locked(std::ptr::from_ref(release).cast())
                    }
                {
                    return Some((std::ptr::null(), release));
                }
            }
        }
    }
    None
}

fn curated_urls(game_id: &CStr, kind: Kind, browser: bool) -> Option<(Vec<CString>, [c_char; 16])> {
    let lock = OrbitLock::acquire();
    let game = unsafe { catalog_archive_game_locked(game_id.as_ptr()) };
    let mut title = [0; 16];
    if !game.is_null() {
        let first = unsafe { json::children(member(game, c"titleIds")) }.next();
        if let Some(id) = first.and_then(|node| string(node, &lock)) {
            set(&mut title, id.to_bytes());
        }
        return Some((archive_urls(game, kind, browser, &lock), title));
    }
    if matches!(
        kind,
        Kind::TextLogo
            | Kind::Background
            | Kind::KeyArt
            | Kind::DetailThumbnail
            | Kind::Preview { .. }
    ) {
        return Some((Vec::new(), title));
    }
    let (entry, release) = search(game_id, &lock)?;
    set(&mut title, text(&release.title_id).to_bytes());
    let mut fields = Vec::with_capacity(4);
    if kind == Kind::Cover {
        fields.extend([c"cover", c"coverFallback"]);
    } else {
        if kind == Kind::Thumbnail {
            fields.push(c"thumbnail");
        }
        if entry.is_null() || value(entry, c"artworkLayout", &lock) == c"wide" {
            fields.push(c"hero");
        }
        fields.push(c"heroFallback");
        if kind == Kind::Thumbnail {
            fields.push(c"cover");
        }
    }
    let mut urls = Vec::new();
    for (index, field) in fields.into_iter().enumerate() {
        if urls.len() == 2 {
            break;
        }
        let url = value(entry, field, &lock);
        if index == 0
            && url.is_empty()
            && let Some(fallback) = patch_fallback(release, entry, kind, &lock)
        {
            urls.push(fallback);
        } else {
            add(&mut urls, 2, url);
        }
    }
    Some((urls, title))
}

pub(super) fn icon_url(id: &CStr) -> Option<CString> {
    let mut located = [0; RESIZED_URL];
    unsafe { library_icon_url(id.as_ptr(), located.as_mut_ptr(), located.len()) }
        .then(|| text(&located).to_owned())
}

pub(super) fn for_game(
    id: &CStr,
    kind: Kind,
    browser: bool,
    fallback: bool,
) -> Option<Vec<CString>> {
    if kind == Kind::Icon {
        return icon_url(id).map(|url| vec![url]);
    }
    let (mut urls, title) = curated_urls(id, kind, browser)?;
    if kind != Kind::TextLogo {
        for url in &mut urls {
            *url = sized_url(url, kind);
        }
    }
    if fallback
        && urls.len() < CANDIDATES
        && let Some(icon) = icon_url(text(&title))
    {
        urls.push(icon);
    }
    (!urls.is_empty() || fallback).then_some(urls)
}

/* Borrowed native catalog URLs are only read while orbit.mutex is held and
 * after checking that the generation still owns them. */
struct ListedUrl(*const c_char);

// The catalog lock protects the pointer targets. Moving a pointer never accesses the URL.
unsafe impl Send for ListedUrl {}

impl ListedUrl {
    fn text<'a>(&self, _lock: &'a OrbitLock) -> &'a CStr {
        unsafe { CStr::from_ptr(self.0) }
    }
}

struct Listed {
    generation: Option<c_ulong>,
    urls: Vec<ListedUrl>,
}

static LISTED: Mutex<Listed> = Mutex::new(Listed {
    generation: None,
    urls: Vec::new(),
});

fn rebuild(listed: &mut Listed, lock: &OrbitLock) -> bool {
    let generation = unsafe { catalog_generation_locked() };
    if listed.generation == Some(generation) {
        return true;
    }
    let groups = curated(lock);
    let fields = [
        c"cover",
        c"coverFallback",
        c"hero",
        c"heroFallback",
        c"thumbnail",
    ];
    let capacity = groups
        .iter()
        .fold(0usize, |count, &group| {
            count.saturating_add(unsafe { json::cJSON_GetArraySize(group) } as usize)
        })
        .saturating_mul(fields.len());
    let mut urls = Vec::new();
    if urls.try_reserve_exact(capacity).is_err() {
        return false;
    }
    for group in groups {
        for row in unsafe { json::children(group) } {
            for field in fields {
                let url = value(row, field, lock);
                if !url.is_empty() {
                    urls.push(ListedUrl(url.as_ptr()));
                }
            }
        }
    }
    urls.sort_unstable_by(|a, b| a.text(lock).cmp(b.text(lock)));
    listed.generation = Some(generation);
    listed.urls = urls;
    true
}

pub(super) fn clear_listed() {
    let _lock = OrbitLock::acquire();
    let mut listed = LISTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    listed.generation = None;
    listed.urls = Vec::new();
}

pub(super) fn listed_urls(
    source: &CStr,
    fallback: Option<&CStr>,
    kind: Kind,
) -> Result<Vec<CString>, c_int> {
    let urls = [
        Some(source),
        fallback.filter(|url| !url.is_empty() && *url != source),
    ];
    {
        let lock = OrbitLock::acquire();
        let mut listed = LISTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !rebuild(&mut listed, &lock) {
            return Err(503);
        }
        for url in urls.into_iter().flatten() {
            if listed
                .urls
                .binary_search_by(|entry| entry.text(&lock).cmp(url))
                .is_err()
            {
                return Err(404);
            }
        }
    }
    if urls.into_iter().flatten().any(|url| !candidate(url)) {
        return Err(404);
    }
    Ok(urls
        .into_iter()
        .flatten()
        .map(|url| sized_url(url, kind))
        .collect())
}

pub(super) fn version_title(
    game_id: &CStr,
    platform: &CStr,
    release_id: Option<&CStr>,
) -> Option<CString> {
    let expected = match platform.to_bytes() {
        b"ps5" => Platform::Ps5,
        b"ps4" => Platform::Ps4,
        _ => return None,
    };
    let valid = |id: &CStr| Platform::from_title_id(id.to_bytes()) == Some(expected);
    let lock = OrbitLock::acquire();
    let mut selected = Release::empty();
    let release = release_id
        .filter(|id| !id.is_empty())
        .and_then(|id| unsafe { release_find_into_locked(id.as_ptr(), &mut selected).as_ref() })
        .filter(|release| text(&release.game_id) == game_id && text(&release.platform) == platform);
    let game = unsafe { catalog_archive_game_locked(game_id.as_ptr()) };
    if !game.is_null() {
        let mut first = None;
        for node in unsafe { json::children(member(game, c"titleIds")) } {
            let Some(id) = string(node, &lock).filter(|id| valid(id)) else {
                continue;
            };
            if release.is_some_and(|release| text(&release.title_id) == id) {
                return Some(id.to_owned());
            }
            first.get_or_insert(id);
        }
        return first.map(CStr::to_owned);
    }
    let release = release
        .filter(|release| unsafe { source_enabled_locked(std::ptr::from_ref(*release).cast()) })?;
    let title = text(&release.title_id);
    valid(title).then(|| title.to_owned())
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn width(mut input: &[u8]) -> Option<u32> {
    let mut result = 0;
    while let Some((&first, remaining)) = input.split_first() {
        let mut digit = first;
        input = remaining;
        if first == b'%' {
            let [a, b, tail @ ..] = remaining else {
                return None;
            };
            digit = hex_digit(*a)? * 16 + hex_digit(*b)?;
            input = tail;
        }
        if !digit.is_ascii_digit() || result > 1_000_000 {
            return None;
        }
        result = result * 10 + u32::from(digit - b'0');
    }
    (result != 0).then_some(result)
}

fn sized_url(source: &CStr, kind: Kind) -> CString {
    const CDN: &[u8] = b"https://image.api.playstation.com/";
    let url = source.to_bytes();
    if !url
        .get(..CDN.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(CDN))
    {
        return source.to_owned();
    }
    let fragment_at = url
        .iter()
        .position(|&byte| byte == b'#')
        .unwrap_or(url.len());
    let (without_fragment, fragment) = url.split_at(fragment_at);
    let query_at = without_fragment
        .iter()
        .position(|&byte| byte == b'?')
        .unwrap_or(fragment_at);
    let mut resized = without_fragment[..query_at].to_vec();
    let mut limit = kind.resize_width();
    let mut separator = b'?';
    if let Some(query) = without_fragment.get(query_at + 1..) {
        for part in query
            .split(|&byte| byte == b'&')
            .filter(|part| !part.is_empty())
        {
            let equal = part
                .iter()
                .position(|&byte| byte == b'=')
                .unwrap_or(part.len());
            let key = &part[..equal];
            if matches!(key, b"w" | b"%77") {
                if let Some(value) = part.get(equal + 1..).and_then(width) {
                    limit = limit.min(value);
                }
            } else {
                resized.push(separator);
                resized.extend_from_slice(part);
                separator = b'&';
            }
        }
    }
    resized.push(separator);
    resized.extend_from_slice(format!("w={limit}").as_bytes());
    resized.extend_from_slice(fragment);
    if resized.len() >= RESIZED_URL {
        return source.to_owned();
    }
    CString::new(resized).expect("sized URL has no NUL")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artwork_routes_validate_identifiers_and_cap_playstation_width() {
        // validates route identifiers and preview indices
        {
            assert!(identifier(c"game-_.3"));
            assert!(!identifier(c"..") && !identifier(c"some/game"));
            assert_eq!(
                Kind::parse(c"preview-01"),
                Some(Kind::Preview {
                    index: 1,
                    full: false
                })
            );
            assert_eq!(
                Kind::parse(c"preview-full-63"),
                Some(Kind::Preview {
                    index: 63,
                    full: true
                })
            );
            assert_eq!(Kind::parse(c"preview-full-64"), None);
            assert_eq!(Kind::parse(c"preview-64"), None);
            assert_eq!(Kind::parse(c"preview-+1"), None);
        }
        // caps playstation width without resizing other hosts
        {
            assert_eq!(
                sized_url(
                    c"https://image.api.playstation.com/art?%77=%33%32%30&w=900&quality=hi#x",
                    Kind::Cover
                )
                .as_c_str(),
                c"https://image.api.playstation.com/art?quality=hi&w=320#x"
            );
            assert_eq!(
                sized_url(
                    c"https://image.api.playstation.com/art?w=bad&&w&quality=hi",
                    Kind::Hero
                )
                .as_c_str(),
                c"https://image.api.playstation.com/art?quality=hi&w=1920"
            );
            let other = c"https://gmedia.playstation.com/foo?texture=thumbnail";
            assert_eq!(sized_url(other, Kind::Cover).as_c_str(), other);
            let screenshot = c"https://image.api.playstation.com/screenshot.jpg?w=1920";
            assert_eq!(
                sized_url(screenshot, Kind::parse(c"preview-0").unwrap()).as_c_str(),
                c"https://image.api.playstation.com/screenshot.jpg?w=480"
            );
            assert_eq!(
                sized_url(screenshot, Kind::parse(c"preview-full-0").unwrap()).as_c_str(),
                screenshot
            );
            assert_eq!(
                sized_url(screenshot, Kind::DetailThumbnail).as_c_str(),
                c"https://image.api.playstation.com/screenshot.jpg?w=800"
            );
        }
    }
}
