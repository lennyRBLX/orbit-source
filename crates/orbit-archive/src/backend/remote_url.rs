use std::ffi::{CStr, CString, c_char, c_int};

use crate::pspkg::{fixture_origin_allowed, page_identity};

use super::{
    provider_network::{DISALLOW_USER, Part, Url, public_url},
    remote_file::{classify_file, valid_filename, write_bytes},
};

const LOOPBACK: &[u8] = b"http://127.0.0.1:";
const BROWSER_CAPACITY: usize = 256;
const FILE_CAPACITY: usize = 160;
const ALLOW_SPACE: u32 = 1 << 11;
const URL_ENCODE: u32 = 1 << 7;
const NO_PORT: c_int = 15;

pub(super) fn fixture_path(address: &[u8]) -> Option<&[u8]> {
    if !fixture_origin_allowed() {
        return None;
    }
    let address = address.strip_prefix(LOOPBACK)?;
    Some(&address[address.iter().position(|&byte| byte == b'/')?..])
}

pub(super) fn percent_decode(mut value: &[u8], strict: bool, capacity: usize) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len().min(capacity));
    let digit = |byte: u8| char::from(byte).to_digit(16).map(|value| value as u8);
    while let Some((&first, rest)) = value.split_first() {
        let pair = (first == b'%')
            .then(|| {
                rest.first()
                    .copied()
                    .and_then(digit)
                    .zip(rest.get(1).copied().and_then(digit))
            })
            .flatten();
        let byte = if let Some((high, low)) = pair {
            value = &rest[2..];
            (high << 4) | low
        } else {
            if strict && first == b'%' {
                return None;
            }
            value = rest;
            first
        };
        if byte == 0 || (strict && (byte < 32 || byte == 127)) || decoded.len() + 1 >= capacity {
            return None;
        }
        decoded.push(byte);
    }
    Some(decoded)
}

pub(super) fn filename(address: &CStr, capacity: usize) -> Option<Vec<u8>> {
    let path = Url::parse(address, 0)?.part(Part::Path)?;
    let path = path.as_ref().to_bytes();
    let last = path.iter().rposition(|&byte| byte == b'/')?;
    percent_decode(&path[last + 1..], false, capacity).filter(|name| !name.is_empty())
}

pub(super) fn lower_host(address: &CStr) -> Option<Vec<u8>> {
    let host = Url::parse(address, DISALLOW_USER)?.part(Part::Host)?;
    let host = host.as_ref().to_bytes().to_ascii_lowercase();
    let host = host.strip_prefix(b"www.").unwrap_or(&host);
    (!host.is_empty()).then(|| host.to_vec())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_url_filename(url: *const c_char, out: *mut c_char, cap: usize) -> bool {
    filename(unsafe { CStr::from_ptr(url) }, cap)
        .is_some_and(|name| unsafe { write_bytes(out, cap, &name) })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_archive_url(url: *const c_char) -> bool {
    let url = unsafe { CStr::from_ptr(url) };
    let address = url.to_bytes();
    if fixture_origin_allowed() && address.starts_with(LOOPBACK) {
        return fixture_path(address)
            .is_some_and(|path| path.starts_with(b"/pspkg-provider/archive.org/"));
    }
    address.starts_with(b"https://")
        && lower_host(url).is_some_and(|host| {
            host.len() < 254
                && (host == b"archive.org" || (host.len() > 12 && host.ends_with(b".archive.org")))
        })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_percent_decode(
    src: *const c_char,
    length: usize,
    out: *mut c_char,
    cap: usize,
) -> bool {
    let value = unsafe { std::slice::from_raw_parts(src.cast(), length) };
    percent_decode(value, true, cap).is_some_and(|value| unsafe { write_bytes(out, cap, &value) })
}

#[derive(Clone, Copy)]
enum PageId {
    Alphanumeric,
    Slug,
    Archive,
    Rapidgator,
}

struct Page {
    host: &'static [u8],
    prefix: &'static [u8],
    suffix: &'static [u8],
    provider: &'static CStr,
    size: std::ops::RangeInclusive<usize>,
    id: PageId,
}

impl Page {
    const fn new(
        host: &'static [u8],
        prefix: &'static [u8],
        suffix: &'static [u8],
        provider: &'static CStr,
        size: std::ops::RangeInclusive<usize>,
        id: PageId,
    ) -> Self {
        Self {
            host,
            prefix,
            suffix,
            provider,
            size,
            id,
        }
    }

    fn valid_id(&self, id: &[u8]) -> bool {
        let length = id
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric()
                    || match self.id {
                        PageId::Slug => b"_-".contains(byte),
                        PageId::Archive => b"_.-".contains(byte),
                        PageId::Alphanumeric | PageId::Rapidgator => false,
                    }
            })
            .count();
        if !self.size.contains(&length) {
            return false;
        }
        let (id, rest) = id.split_at(length);
        match self.id {
            PageId::Rapidgator => id.iter().all(u8::is_ascii_hexdigit) && rapidgator_name(rest),
            PageId::Archive => {
                !id.starts_with(b".")
                    && !id.windows(2).any(|part| part == b"..")
                    && rest == self.suffix
            }
            _ => rest == self.suffix,
        }
    }
}

use PageId::{Alphanumeric, Archive, Rapidgator, Slug};

const PAGES: &[Page] = &[
    Page::new(b"buzzheavier.com", b"/", b"", c"buzzheavier", 6..=64, Slug),
    Page::new(
        b"akirabox.com",
        b"/",
        b"/file",
        c"akirabox",
        12..=12,
        Alphanumeric,
    ),
    Page::new(
        b"akirabox.to",
        b"/",
        b"/file",
        c"akirabox",
        12..=12,
        Alphanumeric,
    ),
    Page::new(
        b"vikingfile.com",
        b"/f/",
        b"",
        c"vikingfile",
        10..=10,
        Alphanumeric,
    ),
    Page::new(
        b"vik1ngfile.site",
        b"/f/",
        b"",
        c"vikingfile",
        10..=10,
        Alphanumeric,
    ),
    Page::new(
        b"vik1ngf1le.online",
        b"/f/",
        b"",
        c"vikingfile",
        10..=10,
        Alphanumeric,
    ),
    Page::new(
        b"v1kingf1le.online",
        b"/f/",
        b"",
        c"vikingfile",
        10..=10,
        Alphanumeric,
    ),
    Page::new(
        b"1fichier.com",
        b"/?",
        b"",
        c"1fichier",
        20..=20,
        Alphanumeric,
    ),
    Page::new(b"rootz.so", b"/d/", b"", c"rootz", 4..=64, Slug),
    Page::new(b"www.rootz.so", b"/d/", b"", c"rootz", 4..=64, Slug),
    Page::new(
        b"rapidgator.net",
        b"/file/",
        b"/",
        c"rapidgator",
        32..=32,
        Rapidgator,
    ),
    Page::new(
        b"datanodes.to",
        b"/",
        b"",
        c"datanodes",
        12..=12,
        Alphanumeric,
    ),
    Page::new(
        b"datanodes.co",
        b"/",
        b"",
        c"datanodes",
        12..=12,
        Alphanumeric,
    ),
    Page::new(
        b"filekeeper.net",
        b"/f/",
        b"",
        c"filekeeper",
        32..=32,
        Alphanumeric,
    ),
    Page::new(
        b"datavaults.co",
        b"/f/",
        b"",
        c"datavaults",
        32..=32,
        Alphanumeric,
    ),
    Page::new(b"filekeeper.net", b"/", b"", c"filekeeper", 6..=64, Slug),
    Page::new(b"datavaults.co", b"/", b"", c"datavaults", 6..=64, Slug),
    Page::new(
        b"archive.org",
        b"/details/",
        b"",
        c"archive",
        1..=120,
        Archive,
    ),
];

fn rapidgator_name(rest: &[u8]) -> bool {
    let Some(name) = rest.strip_prefix(b"/") else {
        return false;
    };
    if name.len() <= 5 || !name.ends_with(b".html") || name.iter().any(|byte| b"/?#".contains(byte))
    {
        return false;
    }
    let Some(decoded) = percent_decode(name, true, FILE_CAPACITY) else {
        return false;
    };
    !decoded.iter().any(|byte| b"?#%".contains(byte))
        && CString::new(decoded).is_ok_and(|name| valid_filename(&name))
}

pub(super) fn browser_provider(address: &[u8]) -> &'static CStr {
    if address.len() >= BROWSER_CAPACITY
        || address
            .iter()
            .any(|byte| !(33..127).contains(byte) || b"\\#".contains(byte))
    {
        return c"";
    }
    let ascii = std::str::from_utf8(address).expect("validated ASCII URL");
    if page_identity(ascii).is_some() {
        return c"pspkg";
    }
    if let Some(path) = fixture_path(address) {
        for (prefix, provider) in [
            (b"/pspkg-provider/vikingfile.com/".as_slice(), c"vikingfile"),
            (b"/pspkg-provider/buzzheavier.com/", c"buzzheavier"),
            (b"/pspkg-provider/datavaults.co/", c"datavaults"),
        ] {
            if path.starts_with(prefix) {
                return provider;
            }
        }
    }
    let Some(address) = address.strip_prefix(b"https://") else {
        return c"";
    };
    let Some(slash) = address.iter().position(|&byte| byte == b'/') else {
        return c"";
    };
    let (host, path) = address.split_at(slash);
    for page in PAGES {
        if page.host == host
            && let Some(id) = path.strip_prefix(page.prefix)
        {
            return if page.valid_id(id) {
                page.provider
            } else {
                c""
            };
        }
    }
    c""
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_browser_provider(url: *const c_char) -> *const c_char {
    if url.is_null() {
        return c"".as_ptr();
    }
    browser_provider(unsafe { CStr::from_ptr(url).to_bytes() }).as_ptr()
}

pub(super) fn normalize(raw: &CStr, capacity: usize) -> Option<Vec<u8>> {
    let bytes = raw.to_bytes();
    if bytes.len() >= capacity
        || bytes.starts_with(b"https://1fichier.com?")
        || bytes
            .iter()
            .any(|byte| *byte < 32 || *byte == 127 || b"\\#".contains(byte))
        || bytes.windows(4).any(|part| part == b"/../")
        || bytes.windows(3).any(|part| part == b"/./")
    {
        return None;
    }
    let url = Url::parse(raw, DISALLOW_USER | ALLOW_SPACE | URL_ENCODE)?;
    if !matches!(url.part_result(Part::Port), Err(NO_PORT))
        && !(fixture_origin_allowed() && bytes.starts_with(LOOPBACK))
    {
        return None;
    }
    let normalized = url.part(Part::Url)?;
    let normalized = normalized.as_ref();
    if normalized.count_bytes() >= capacity || !public_url(Some(normalized), false) {
        return None;
    }
    let mut route = normalized.to_bytes();
    if !route.contains(&b'?') {
        if let Some(shorter) = route.strip_suffix(b"/")
            && !browser_provider(shorter).is_empty()
        {
            route = shorter;
        }
        for prefix in [
            b"https://filekeeper.net/".as_slice(),
            b"https://datavaults.co/",
            b"https://datanodes.to/",
        ] {
            if let Some(rest) = route.strip_prefix(prefix)
                && let Some(slash) = rest.iter().position(|&byte| byte == b'/')
                && !rest[slash + 1..].contains(&b'/')
            {
                let trimmed = &route[..prefix.len() + slash];
                if !browser_provider(trimmed).is_empty()
                    && let Ok(current) = CString::new(route)
                    && let Some(name) = filename(&current, FILE_CAPACITY)
                    && let Ok(name) = CString::new(name)
                    && classify_file(&name, FILE_CAPACITY, true, None, c"").is_ok()
                {
                    route = trimmed;
                }
                break;
            }
        }
    }
    Some(route.to_vec())
}

pub(super) fn normalize_archive(raw: &CStr, capacity: usize) -> Option<Vec<u8>> {
    let bytes = raw.to_bytes();
    let Some(marker) = bytes.iter().position(|&byte| byte == b'#') else {
        return normalize(raw, capacity);
    };
    let (route, fragment) = bytes.split_at(marker);
    if bytes.len() >= capacity
        || fragment
            .iter()
            .any(|byte| !(33..127).contains(byte) || *byte == b'\\')
    {
        return None;
    }
    // Archived links can carry filename hints in fragments. The archive
    // already stores the filename separately, so validate only the request URL.
    normalize(&CString::new(route).ok()?, capacity)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_provider_page(
    url: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> bool {
    let Some(route) = normalize(unsafe { CStr::from_ptr(url) }, cap) else {
        return false;
    };
    unsafe { write_bytes(out, cap, &route) };
    !matches!(browser_provider(&route).to_bytes(), b"" | b"pspkg")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_external_page(url: *const c_char) -> bool {
    external_page(unsafe { CStr::from_ptr(url).to_bytes() })
}

pub(super) fn external_page(address: &[u8]) -> bool {
    let marker = address
        .iter()
        .position(|&byte| byte == b'#')
        .unwrap_or(address.len());
    let (base, fragment) = address.split_at(marker);
    if address.len() >= 2048
        || !base
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
        || fragment
            .iter()
            .any(|byte| !(33..127).contains(byte) || *byte == b'\\')
        || base[8..].iter().find(|byte| b"/?:".contains(byte)) != Some(&b'/')
    {
        return false;
    }
    let Ok(base) = CString::new(base) else {
        return false;
    };
    if !public_url(Some(&base), false) {
        return false;
    }
    let Some(host) = lower_host(&base) else {
        return false;
    };
    let Some(dot) = host.iter().rposition(|&byte| byte == b'.') else {
        return false;
    };
    host.len() < 254
        && host.get(dot + 1).is_some_and(u8::is_ascii_alphabetic)
        && host
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(byte))
        && host != b"pspkg.com"
        && !host.ends_with(b".pspkg.com")
        && !matches!(&host[dot..], b".local" | b".localhost" | b".internal")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_preserve_provider_specific_page_rules() {
        assert_eq!(browser_provider(b"https://www.rootz.so/d/a-b_"), c"rootz");
        assert_eq!(browser_provider(b"https://www.rootz.so/d/a-b_?x=1"), c"");
        assert_eq!(
            browser_provider(b"https://archive.org/details/a.b"),
            c"archive"
        );
        assert_eq!(browser_provider(b"https://archive.org/details/a..b"), c"");
        assert_eq!(
            browser_provider(
                b"https://rapidgator.net/file/0123456789abcdef0123456789abcdef/Game%20Name.html"
            ),
            c"rapidgator"
        );
        assert_eq!(
            browser_provider(
                b"https://rapidgator.net/file/0123456789abcdef0123456789abcdef/Game%2fName.html"
            ),
            c""
        );
    }

    #[test]
    fn decoding_preserves_percent_policy() {
        assert_eq!(
            percent_decode(b"x%2Fy+q.pkg", false, 16).unwrap(),
            b"x/y+q.pkg"
        );
        assert_eq!(percent_decode(b"x%z.pkg", false, 16).unwrap(), b"x%z.pkg");
        assert!(percent_decode(b"x%z.pkg", true, 16).is_none());
        assert!(percent_decode(b"x%00y.pkg", false, 16).is_none());
    }
}
