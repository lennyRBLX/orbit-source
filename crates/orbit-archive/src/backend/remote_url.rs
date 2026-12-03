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
    /// Letters and digits with at least one digit or capital, so short site
    /// paths such as `/status` or `/report` are never taken for a file id.
    Mixed,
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
    /// The page may also carry the file name as one trailing path segment,
    /// as in `https://datavaults.co/<id>/<name>`. That URL is still the page.
    named: bool,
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
            named: false,
        }
    }

    const fn named(mut self) -> Self {
        self.named = true;
        self
    }

    fn valid_id(&self, id: &[u8]) -> bool {
        let length = id
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric()
                    || match self.id {
                        PageId::Slug => b"_-".contains(byte),
                        PageId::Archive => b"_.-".contains(byte),
                        PageId::Alphanumeric | PageId::Mixed | PageId::Rapidgator => false,
                    }
            })
            .count();
        if !self.size.contains(&length) {
            return false;
        }
        let (id, rest) = id.split_at(length);
        if self.named
            && let Some(name) = rest.strip_prefix(b"/")
        {
            return !name.is_empty() && !name.iter().any(|byte| b"/?".contains(byte));
        }
        match self.id {
            PageId::Mixed => {
                id.iter()
                    .any(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
                    && rest == self.suffix
            }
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

use PageId::{Alphanumeric, Archive, Mixed, Rapidgator, Slug};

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
    )
    .named(),
    Page::new(
        b"datanodes.co",
        b"/",
        b"",
        c"datanodes",
        12..=12,
        Alphanumeric,
    )
    .named(),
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
    // XFileSharing pages: a 12 character file code, optionally followed by
    // the file name. Other short paths keep the older single-slug shape.
    Page::new(
        b"filekeeper.net",
        b"/",
        b"",
        c"filekeeper",
        12..=12,
        Alphanumeric,
    )
    .named(),
    Page::new(b"filekeeper.net", b"/", b"", c"filekeeper", 6..=64, Slug),
    Page::new(
        b"datavaults.co",
        b"/",
        b"",
        c"datavaults",
        12..=12,
        Alphanumeric,
    )
    .named(),
    Page::new(b"datavaults.co", b"/", b"", c"datavaults", 6..=64, Slug),
    Page::new(b"sharer.sh", b"/", b"", c"sharer", 5..=16, Mixed),
    Page::new(b"gofile.io", b"/d/", b"", c"gofile", 4..=40, Slug),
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
    PAGES
        .iter()
        .find(|page| {
            page.host == host
                && path
                    .strip_prefix(page.prefix)
                    .is_some_and(|id| page.valid_id(id))
        })
        .map_or(c"", |page| page.provider)
}

fn page_host_provider(host: &[u8]) -> &'static CStr {
    PAGES
        .iter()
        .find(|page| page.host == host)
        .map_or(c"", |page| page.provider)
}

/// Whether a provider page may land on `target` and still be the same page.
/// Covers the provider's own pages and the `/download` landing that
/// DataNodes and FileKeeper redirect to after setting their file cookie.
pub(super) fn same_provider_page(initial: &[u8], target: &[u8]) -> bool {
    let provider = browser_provider(initial);
    if provider.is_empty() || provider == c"pspkg" {
        return false;
    }
    if browser_provider(target) == provider {
        return true;
    }
    target
        .strip_prefix(b"https://")
        .and_then(|rest| rest.strip_suffix(b"/download"))
        .is_some_and(|host| page_host_provider(host) == provider)
}

/// FFDL (`ffdl.cybar.to/<id>`) is a BuzzHeavier redirector: it answers with a
/// redirect to the BuzzHeavier file server for the same file id.
pub(super) fn redirector_route(initial: &[u8], target: &[u8]) -> bool {
    let Some(id) = initial.strip_prefix(b"https://ffdl.cybar.to/") else {
        return false;
    };
    if !(6..=64).contains(&id.len()) || !id.iter().all(u8::is_ascii_alphanumeric) {
        return false;
    }
    let Some((host, path)) = target.strip_prefix(b"https://").and_then(|rest| {
        rest.iter()
            .position(|&b| b == b'/')
            .map(|at| rest.split_at(at))
    }) else {
        return false;
    };
    let server = host == b"buzzheavier.com"
        || host.strip_suffix(b".buzzheavier.com").is_some_and(|label| {
            !label.is_empty()
                && label
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        });
    let route = path.split(|&b| b == b'?').next().unwrap_or_default();
    server
        && (route.strip_prefix(b"/d/") == Some(id) || route.strip_prefix(b"/") == Some(id))
        && !target.contains(&b'#')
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
            b"https://datanodes.co/",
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
    fn provider_urls_stay_bound_to_their_page_rules() {
        // routes preserve provider specific page rules
        {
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
        // provider pages cover new hosts and named pages
        {
            for (url, provider) in [
                (b"https://sharer.sh/4tWYZkY".as_slice(), c"sharer"),
                (b"https://sharer.sh/oltom0X", c"sharer"),
                (b"https://sharer.sh/status", c""),
                (b"https://sharer.sh/report", c""),
                (b"https://sharer.sh/api/v1/download-grants", c""),
                (b"https://gofile.io/d/5ee5EnOb", c"gofile"),
                (b"https://gofile.io/d/", c""),
                (b"https://datavaults.co/031dx2d6gmvo", c"datavaults"),
                (b"https://datavaults.co/031dx2d6gmvo/PPSA03190.exfat", c"datavaults"),
                (b"https://datavaults.co/031dx2d6gmvo/a/b.exfat", c""),
                (
                    b"https://filekeeper.net/7qfq2jpsh9r3/Grand_Theft_Auto_VI_[PPSA38500]_[v01.002]-[PSPKG.com].pkg",
                    c"filekeeper",
                ),
                (b"https://filekeeper.net/images/FileKeeper.png", c""),
                (b"https://filekeeper.net/download", c"filekeeper"),
                (b"https://datanodes.to/adhdtiorsk26/CODENAME-VICE-Compressed.7z", c"datanodes"),
                (b"https://datanodes.co/adhdtiorsk26", c"datanodes"),
                (b"https://datanodes.to/download", c""),
                (b"https://akirabox.com/2WVGrvXyMGkx/file", c"akirabox"),
                (b"https://akirabox.to/dkD3Y2vPozLQ/file", c"akirabox"),
                (b"https://vik1ngfile.site/f/54VHFcPHGM", c"vikingfile"),
                (b"https://vik1ngf1le.online/f/54VHFcPHGM", c"vikingfile"),
                (b"https://rootz.so/d/10DTs0", c"rootz"),
                // FFDL redirects straight to a file; it is not a page.
                (b"https://ffdl.cybar.to/vpm9prasjrr9", c""),
            ] {
                assert_eq!(browser_provider(url), provider, "{}", String::from_utf8_lossy(url));
            }
        }
        // provider landings and redirectors stay bound to their page
        {
            assert!(same_provider_page(
                b"https://datanodes.to/adhdtiorsk26",
                b"https://datanodes.to/download"
            ));
            assert!(same_provider_page(
                b"https://filekeeper.net/7qfq2jpsh9r3/Game.pkg",
                b"https://filekeeper.net/download"
            ));
            assert!(same_provider_page(
                b"https://akirabox.com/k0emb954lGVb/file",
                b"https://akirabox.to/k0emb954lGVb/file"
            ));
            assert!(!same_provider_page(
                b"https://datanodes.to/adhdtiorsk26",
                b"https://filekeeper.net/download"
            ));
            assert!(!same_provider_page(
                b"https://datanodes.to/adhdtiorsk26",
                b"https://datanodes.to/download/other"
            ));
            assert!(!same_provider_page(
                b"https://example.com/a",
                b"https://example.com/download"
            ));
            assert!(redirector_route(
                b"https://ffdl.cybar.to/vpm9prasjrr9",
                b"https://ts.buzzheavier.com/d/vpm9prasjrr9?v=token"
            ));
            assert!(!redirector_route(
                b"https://ffdl.cybar.to/vpm9prasjrr9",
                b"https://ts.buzzheavier.com/d/otherfile000?v=token"
            ));
            assert!(!redirector_route(
                b"https://ffdl.cybar.to/vpm9prasjrr9",
                b"https://buzzheavier.com.evil.to/d/vpm9prasjrr9"
            ));
        }
    }
}
