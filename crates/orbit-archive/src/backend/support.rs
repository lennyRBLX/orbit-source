// GitHub's public funding configuration. Keep links in their published order.
use std::ffi::{CStr, CString, c_char};
use std::os::fd::RawFd;
use std::ptr;
use std::sync::{Arc, OnceLock};

use qrcodegen::{QrCode, QrCodeEcc, QrSegment, Version};

use super::{
    json::{self, Json},
    public_feed,
};

const FUNDING_URL: &CStr =
    c"https://raw.githubusercontent.com/saawant12/orbit-store-ps5/main/.github/FUNDING.yml";
const CRYPTO_URL: &CStr =
    c"https://github.com/saawant12/orbit-store-ps5/issues/131#user-content-support-with-crypto";
const CACHE_NAME: &CStr = c"funding.yml";
const CACHE_TEMP: &CStr = c"funding.yml.tmp";
const MAX_YAML: usize = 16_384;
const MAX_LINKS: usize = 16;
const REFRESH: libc::time_t = 6 * 60 * 60;

const PROVIDERS: &[(&str, &str, &str)] = &[
    ("github", "GitHub Sponsors", "https://github.com/sponsors/"),
    ("ko_fi", "Ko-fi", "https://ko-fi.com/"),
    ("patreon", "Patreon", "https://www.patreon.com/"),
    (
        "open_collective",
        "Open Collective",
        "https://opencollective.com/",
    ),
    ("liberapay", "Liberapay", "https://liberapay.com/"),
    ("issuehunt", "IssueHunt", "https://issuehunt.io/r/"),
    (
        "community_bridge",
        "LFX Mentorship",
        "https://mentorship.lfx.linuxfoundation.org/project/",
    ),
    (
        "tidelift",
        "Tidelift",
        "https://tidelift.com/funding/github/",
    ),
    ("polar", "Polar", "https://polar.sh/"),
    ("thanks_dev", "thanks.dev", "https://thanks.dev/"),
];

const QR_VERSION: u8 = 15;
const QR_WIDTH: usize = QR_VERSION as usize * 4 + 17;

unsafe extern "C" {
    fn orbit_state_dir() -> RawFd;
}

struct Link {
    label: CString,
    url: CString,
    qr: Arc<OnceLock<Vec<CString>>>,
}

impl Link {
    fn new(label: CString, url: CString) -> Self {
        Self {
            label,
            url,
            qr: Arc::default(),
        }
    }
}

fn yaml_space(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0b
}

fn trim(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_ascii() && yaml_space(ch as u8))
}

fn unquoted(value: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    let mut quote = None;
    value.bytes().enumerate().filter(move |&(_, byte)| {
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
            return false;
        }
        if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
            return false;
        }
        true
    })
}

fn without_comment(line: &str) -> &str {
    let body = unquoted(line)
        .find(|&(index, byte)| {
            byte == b'#' && (index == 0 || yaml_space(line.as_bytes()[index - 1]))
        })
        .map_or(line, |(index, _)| &line[..index]);
    trim(body)
}

fn crypto_link() -> Link {
    Link::new(c"Support with crypto".to_owned(), CRYPTO_URL.to_owned())
}

fn custom_link(url: &str) -> Option<Link> {
    let address = url.strip_prefix("https://")?;
    if url.bytes().any(|byte| {
        byte.is_ascii_control() || matches!(byte, b'\\' | b' ' | b'<' | b'>' | b'"' | b'\'' | b'@')
    }) {
        return None;
    }
    // Public DNS names, without credentials, literal addresses, or explicit ports.
    let host = address.split(['/', '?', '#']).next()?;
    if host.len() >= 128
        || !host.contains('.')
        || host.starts_with('.')
        || host.ends_with('.')
        || !host.bytes().any(|byte| byte.is_ascii_alphabetic())
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
    {
        return None;
    }
    let normalized = host.to_ascii_lowercase();
    if normalized.contains(".local") || normalized.contains(".internal") {
        return None;
    }
    let url = CString::new(url).ok()?;
    if url.as_c_str() == CRYPTO_URL {
        return Some(crypto_link());
    }
    Some(Link::new(CString::new(host).ok()?, url))
}

fn parse_option(key: &str, raw: &str) -> Option<Link> {
    let raw = trim(raw);
    let value = raw
        .strip_prefix('\'')
        .and_then(|tail| tail.strip_suffix('\''))
        .or_else(|| {
            raw.strip_prefix('"')
                .and_then(|tail| tail.strip_suffix('"'))
        })
        .unwrap_or(raw);
    if value.is_empty() || value.len() > 400 || matches!(value, "null" | "~") {
        return None;
    }
    if key == "custom" {
        return custom_link(value);
    }
    if value.contains("..")
        || value.starts_with('/')
        || value.ends_with('/')
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/' | b'.'))
    {
        return None;
    }
    let &(_, label, base) = PROVIDERS.iter().find(|(provider, _, _)| *provider == key)?;
    Some(Link::new(
        CString::new(label).ok()?,
        CString::new(format!("{base}{value}")).ok()?,
    ))
}

fn parse(raw: &[u8]) -> Option<Vec<Link>> {
    if raw.len() > MAX_YAML || raw.contains(&0) {
        return None;
    }
    let mut links = Vec::<Link>::new();
    let mut append = |key, value| {
        if links.len() < MAX_LINKS
            && let Some(link) = parse_option(key, value)
            && !links.iter().any(|item| item.url == link.url)
        {
            links.push(link);
        }
    };
    let mut key = "";
    for line in std::str::from_utf8(raw).ok()?.lines() {
        let line = without_comment(line);
        if line.is_empty() || line == "---" {
            continue;
        }
        if let Some(item) = line.strip_prefix('-').filter(|item| {
            item.as_bytes()
                .first()
                .is_some_and(|&byte| yaml_space(byte))
        }) {
            append(key, item);
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            key = "";
            continue;
        };
        key = trim(name);
        if key.len() >= 48 {
            key = "";
            continue;
        }
        let value = trim(value);
        if let Some(body) = value.strip_prefix('[') {
            let Some(list) = body.strip_suffix(']') else {
                continue;
            };
            let ends = unquoted(list)
                .filter_map(|(index, byte)| (byte == b',').then_some(index))
                .chain(std::iter::once(list.len()));
            let mut start = 0;
            for end in ends {
                append(key, &list[start..end]);
                start = end + 1;
            }
        } else {
            append(key, value);
        }
    }
    (!links.is_empty()).then_some(links)
}

fn qr_rows(url: &CStr) -> Vec<CString> {
    let segments = match url.to_str() {
        Ok(url) => QrSegment::make_segments(url),
        Err(_) => vec![QrSegment::make_bytes(url.to_bytes())],
    };
    let Ok(code) = QrCode::encode_segments_advanced(
        &segments,
        QrCodeEcc::Medium,
        Version::MIN,
        Version::new(QR_VERSION),
        None,
        true,
    ) else {
        return Vec::new();
    };
    let size = code.size();
    let mut encoded = Vec::with_capacity(size as usize);
    let mut row = [0_u8; QR_WIDTH + 1];
    for y in 0..size {
        for x in 0..size {
            row[x as usize] = if code.get_module(x, y) { b'1' } else { b'0' };
        }
        encoded.push(CString::new(&row[..size as usize]).expect("binary QR row"));
    }
    encoded
}

fn add_qr(object: *mut Json, link: &Link) {
    let encoded = link.qr.get_or_init(|| qr_rows(&link.url));
    if encoded.is_empty() {
        return;
    }
    let rows = unsafe { json::cJSON_AddArrayToObject(object, c"qr".as_ptr()) };
    if rows.is_null() {
        return;
    }
    for row in encoded {
        let string = unsafe { json::cJSON_CreateString(row.as_ptr()) };
        if unsafe { json::cJSON_AddItemToArray(rows, string) } == 0 {
            unsafe { json::cJSON_Delete(string) };
            break;
        }
    }
}

fn links_json(links: &[Link]) -> *mut Json {
    let array = unsafe { json::cJSON_CreateArray() };
    for link in links {
        let item = unsafe { json::cJSON_CreateObject() };
        unsafe {
            json::add_text(item, c"label", &link.label);
            json::add_text(item, c"url", &link.url);
        }
        add_qr(item, link);
        if unsafe { json::cJSON_AddItemToArray(array, item) } == 0 {
            unsafe { json::cJSON_Delete(item) };
            break;
        }
    }
    array
}

#[unsafe(no_mangle)]
unsafe extern "C" fn support_parse(yaml: *const c_char) -> *mut Json {
    let bytes = if yaml.is_null() {
        &[]
    } else {
        unsafe { CStr::from_ptr(yaml) }.to_bytes()
    };
    links_json(&parse(bytes).unwrap_or_default())
}

static STATE: public_feed::Refresh<Vec<Link>> = public_feed::Refresh::new();

fn updated(bytes: &[u8], previous: &[Link]) -> Option<Vec<Link>> {
    let mut links = parse(bytes)?;
    for link in &mut links {
        if let Some(old) = previous.iter().find(|old| old.url == link.url) {
            link.qr = Arc::clone(&old.qr);
        }
    }
    Some(links)
}

fn refresh(directory: RawFd, mut previous: Arc<Vec<Link>>, first: bool) -> Option<Vec<Link>> {
    // Serve a fallback immediately, then make the persisted links available
    // even if the first remote request is slow or fails.
    if first
        && let Some(bytes) = public_feed::read_cache(directory, CACHE_NAME, MAX_YAML)
        && let Some(links) = updated(&bytes, &previous)
    {
        previous = STATE.publish(links);
    }
    let (status, bytes) = public_feed::fetch(FUNDING_URL, c"ORBIT_TEST_SUPPORT_URL", MAX_YAML);
    if status != 200 {
        return None;
    }
    let links = updated(&bytes, &previous)?;
    STATE.persist(directory, CACHE_NAME, CACHE_TEMP, &bytes);
    Some(links)
}

pub(super) fn stop() {
    STATE.stop();
}

pub(super) fn status() -> *mut Json {
    let directory = unsafe { orbit_state_dir() };
    let now = unsafe { libc::time(ptr::null_mut()) };
    let (links, refreshing) = STATE.poll(
        "Orbit support",
        now,
        REFRESH,
        || vec![crypto_link()],
        move |previous, first| refresh(directory, previous, first),
    );
    let result = unsafe { json::cJSON_CreateObject() };
    unsafe { json::cJSON_AddBoolToObject(result, c"refreshing".as_ptr(), refreshing.into()) };
    let links = links_json(&links);
    if unsafe { json::cJSON_AddItemToObject(result, c"links".as_ptr(), links) } == 0 {
        unsafe { json::cJSON_Delete(links) };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn support_refresh_serves_cached_links_and_reuses_unchanged_qr_rows() {
        static CACHE: public_feed::Refresh<Vec<Link>> = public_feed::Refresh::new();
        let (send, receive) = mpsc::channel();
        let (before, refreshing) = CACHE.poll(
            "support fixture",
            10,
            REFRESH,
            || parse(b"github: user1").unwrap(),
            move |previous, _| {
                let bytes = receive.recv().unwrap();
                updated(bytes, &previous)
            },
        );
        assert!(refreshing);
        let rows = before[0].qr.get_or_init(|| qr_rows(&before[0].url));
        assert!(!rows.is_empty());
        let (during, refreshing) = CACHE.poll("support fixture", 11, REFRESH, Vec::new, |_, _| {
            panic!("duplicate refresh")
        });
        assert!(refreshing && Arc::ptr_eq(&before, &during));
        send.send(&b"patreon: user2\ngithub: user1"[..]).unwrap();
        CACHE.stop();
        let (after, refreshing) = CACHE.poll("support fixture", 12, REFRESH, Vec::new, |_, _| {
            panic!("refresh before deadline")
        });
        assert!(!refreshing);
        assert!(Arc::ptr_eq(&before[0].qr, &after[1].qr));
        assert!(!Arc::ptr_eq(&before[0].qr, &after[0].qr));

        // An invalid refresh leaves the last usable links intact.
        CACHE.poll(
            "support fixture",
            10 + REFRESH,
            REFRESH,
            Vec::new,
            |previous, _| updated(b"custom: http://invalid", &previous),
        );
        CACHE.stop();
        let (retained, _) = CACHE.poll(
            "support fixture",
            11 + REFRESH,
            REFRESH,
            Vec::new,
            |_, _| panic!("refresh before deadline"),
        );
        assert!(Arc::ptr_eq(&after, &retained));
    }
}
