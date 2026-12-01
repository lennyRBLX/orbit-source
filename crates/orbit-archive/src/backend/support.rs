// GitHub's public funding configuration. Keep links in their published order.
use std::ffi::{CStr, CString, c_char};
use std::os::fd::RawFd;
use std::ptr;
use std::sync::{Mutex, PoisonError};

use qrcodegen::{QrCode, QrCodeEcc, QrSegment, Version};

use super::{
    json::{self, Json},
    public_feed, state_file,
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

#[derive(Debug, PartialEq, Eq)]
struct Link {
    label: CString,
    url: CString,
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
    Link {
        label: c"Support with crypto".to_owned(),
        url: CRYPTO_URL.to_owned(),
    }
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
    Some(Link {
        label: CString::new(host).ok()?,
        url,
    })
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
    Some(Link {
        label: CString::new(label).ok()?,
        url: CString::new(format!("{base}{value}")).ok()?,
    })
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

fn add_qr(object: *mut Json, url: &CStr) {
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
        return;
    };
    let rows = unsafe { json::cJSON_AddArrayToObject(object, c"qr".as_ptr()) };
    if rows.is_null() {
        return;
    }
    let size = code.size();
    let mut row = [0_u8; QR_WIDTH + 1];
    for y in 0..size {
        for x in 0..size {
            row[x as usize] = if code.get_module(x, y) { b'1' } else { b'0' };
        }
        let string = unsafe { json::cJSON_CreateString(row.as_ptr().cast()) };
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
        add_qr(item, &link.url);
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

struct State {
    links: Option<Vec<Link>>,
    checked: Option<libc::time_t>,
}

static STATE: Mutex<State> = Mutex::new(State {
    links: None,
    checked: None,
});

pub(super) fn status() -> *mut Json {
    let directory = unsafe { orbit_state_dir() };
    let now = unsafe { libc::time(ptr::null_mut()) };
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    if state.links.is_none() {
        state.links = Some(
            public_feed::read_cache(directory, CACHE_NAME, MAX_YAML)
                .and_then(|raw| parse(&raw))
                .unwrap_or_else(|| vec![crypto_link()]),
        );
    }
    if state
        .checked
        .is_none_or(|checked| now < checked || now.saturating_sub(checked) >= REFRESH)
    {
        state.checked = Some(now);
        let (status, bytes) = public_feed::fetch(FUNDING_URL, c"ORBIT_TEST_SUPPORT_URL", MAX_YAML);
        if status == 200
            && let Some(links) = parse(&bytes)
        {
            let _ = state_file::replace_and_sync(directory, CACHE_NAME, CACHE_TEMP, &bytes);
            state.links = Some(links);
        }
    }

    let result = unsafe { json::cJSON_CreateObject() };
    let links = links_json(state.links.as_deref().unwrap_or_default());
    if unsafe { json::cJSON_AddItemToObject(result, c"links".as_ptr(), links) } == 0 {
        unsafe { json::cJSON_Delete(links) };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_public_addresses_and_rejects_invalid_destinations() {
        let raw = b"custom: [https://valid.example/path?q=1#anchor, https://127.0.0.1/,
          https://host.LOCAL/path, https://user@valid.example/, https://valid.example:443/]";
        // GitHub's FUNDING.yml uses one line for a bracketed list.
        let raw = raw
            .iter()
            .copied()
            .filter(|&byte| byte != b'\n')
            .collect::<Vec<_>>();
        let links = parse(&raw).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].url.as_c_str(),
            c"https://valid.example/path?q=1#anchor"
        );
    }

    #[test]
    fn preserves_order_deduplicates_and_bounds_links() {
        let mut raw = String::from(
            "github: [\"first\", second, first] # comment\ncustom:\n - 'https://my.example/a,b#c'\n - https://github.com/sponsors/first\n",
        );
        for number in 0..20 {
            raw.push_str(&format!("patreon: person-{number}\n"));
        }
        let links = parse(raw.as_bytes()).unwrap();
        assert_eq!(links.len(), MAX_LINKS);
        assert_eq!(
            links[0].url.as_c_str(),
            c"https://github.com/sponsors/first"
        );
        assert_eq!(
            links[1].url.as_c_str(),
            c"https://github.com/sponsors/second"
        );
        assert_eq!(links[2].url.as_c_str(), c"https://my.example/a,b#c");
        assert_eq!(
            links[15].url.as_c_str(),
            c"https://www.patreon.com/person-12"
        );
        assert!(parse(&[b' '; MAX_YAML + 1]).is_none());
        assert!(parse(b"github: accepted\0\n").is_none());
    }
}
