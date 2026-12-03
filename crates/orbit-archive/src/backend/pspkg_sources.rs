//! Provider links discovered on a PSPKG download page.
//!
//! PSPKG's download.php routes need the Cloudflare clearance earned in the
//! console browser. Once a route resolves to a provider URL (VikingFile,
//! DataNodes, 1fichier, ...), that URL is an ordinary catalogue source: it is
//! listed with the game's other sources and downloaded through the same
//! provider flow, including any provider verification in the browser.
//!
//! One file is usually offered on several hosts. Links in the same PSPKG
//! section (edition + group label), links to the same provider URL, and links
//! whose files share a normalised name and size are one source. Its primary
//! provider is downloaded first; the other hosts are ordered fallbacks in
//! `Release.pspkg_mirrors`, which the normal mirror flow tries in turn.
use std::{
    ffi::{CStr, CString, c_char},
    sync::{Mutex, PoisonError},
};

use crate::{pspkg::PspkgLink, title_id::Platform};

use super::{
    pspkg_mirrors,
    release::{Release, set, text},
    remote_saved::archive_route,
    remote_url::browser_provider,
};

/// Discovered sources stay listed for the rest of the session. Oldest first.
const LIMIT: usize = 256;

struct Source {
    /// Every provider URL folded into this source, primary first.
    routes: Vec<Vec<u8>>,
    /// Provider hosts in download order, without repeats.
    providers: Vec<CString>,
    /// Short labels describing the file (version, edition, firmware...).
    keywords: Vec<CString>,
    release: Release,
}

/// A listed source and what the Sources list shows about it.
pub(super) struct Listed {
    pub(super) release: Release,
    pub(super) providers: Vec<CString>,
    pub(super) keywords: Vec<CString>,
}

static SOURCES: Mutex<Vec<Source>> = Mutex::new(Vec::new());
static LOADED: std::sync::Once = std::sync::Once::new();

/// Rebuilds the sources saved by earlier sessions, once.
fn loaded() {
    LOADED.call_once(|| {
        for (listing, links) in store::load() {
            add(&listing, &links);
        }
    });
}

/// The fetched PSPKG links behind discovered sources, saved in Orbit's state
/// directory. Only what rebuilding a source needs is kept: provider URLs,
/// file facts and labels. PSPKG session data is never written.
mod store {
    use std::ffi::{CStr, c_char};
    use std::sync::{Mutex, PoisonError};

    use crate::pspkg::PspkgLink;

    use super::super::release::{Release, set, text};

    const FILE: &CStr = c"pspkg-sources.v1";
    const TEMP: &CStr = c"pspkg-sources.v1.tmp";
    const LISTINGS: usize = 64;
    const LIMIT: usize = 4 * 1024 * 1024;
    const FIELD: u8 = 0x1f;

    static SAVED: Mutex<Vec<(Release, Vec<PspkgLink>)>> = Mutex::new(Vec::new());

    fn texts(link: &mut PspkgLink) -> [&mut [c_char]; 21] {
        [
            &mut link.provider[..], &mut link.url, &mut link.filename, &mut link.title_id,
            &mut link.patch_title_id, &mut link.version, &mut link.patch_version,
            &mut link.region, &mut link.patch_region, &mut link.edition, &mut link.edition_id,
            &mut link.link_id, &mut link.group, &mut link.label, &mut link.content_kind,
            &mut link.archive_password, &mut link.format, &mut link.compression,
            &mut link.option_id, &mut link.reason, &mut link.game_name,
        ]
    }

    fn clean(value: &[u8]) -> bool {
        !value.iter().any(|&byte| byte < 0x20)
    }

    fn encode(saved: &[(Release, Vec<PspkgLink>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (listing, links) in saved {
            let head = [&listing.id[..], &listing.game_id, &listing.title, &listing.platform]
                .map(|field| text(field).to_bytes());
            if !head.iter().all(|value| clean(value)) {
                continue;
            }
            out.push(b'L');
            for value in head {
                out.push(FIELD);
                out.extend_from_slice(value);
            }
            out.push(b'\n');
            for link in links {
                let mut copy = *link;
                let values: Vec<Vec<u8>> =
                    texts(&mut copy).iter().map(|field| text(field).to_bytes().to_vec()).collect();
                if !values.iter().all(|value| clean(value)) {
                    continue;
                }
                out.push(b'K');
                for value in &values {
                    out.push(FIELD);
                    out.extend_from_slice(value);
                }
                let flags = [link.intermediate, link.external_page, link.size_exact, link.archive_requires_login]
                    .map(|flag| if flag { b'1' } else { b'0' });
                out.push(FIELD);
                out.extend_from_slice(format!("{}", link.size).as_bytes());
                out.push(FIELD);
                out.extend_from_slice(&flags);
                out.push(FIELD);
                out.extend_from_slice(format!("{}", link.mirror_of).as_bytes());
                out.push(b'\n');
            }
        }
        out
    }

    pub(super) fn decode(bytes: &[u8]) -> Vec<(Release, Vec<PspkgLink>)> {
        let mut saved: Vec<(Release, Vec<PspkgLink>)> = Vec::new();
        for line in bytes.split(|&byte| byte == b'\n') {
            let mut fields = line.split(|&byte| byte == FIELD);
            match fields.next() {
                Some(b"L") => {
                    let values: Vec<&[u8]> = fields.collect();
                    if values.len() != 4 {
                        continue;
                    }
                    let mut listing = Release::empty();
                    set(&mut listing.id, values[0]);
                    set(&mut listing.game_id, values[1]);
                    set(&mut listing.title, values[2]);
                    set(&mut listing.platform, values[3]);
                    saved.push((listing, Vec::new()));
                }
                Some(b"K") => {
                    let values: Vec<&[u8]> = fields.collect();
                    let Some((_, links)) = saved.last_mut() else { continue };
                    if values.len() != 24 {
                        continue;
                    }
                    // The native choice consists of zero-valid arrays and scalars.
                    let mut link: PspkgLink = unsafe { std::mem::zeroed() };
                    for (field, value) in texts(&mut link).into_iter().zip(&values) {
                        if value.len() < field.len() {
                            set(field, value);
                        }
                    }
                    let number = |value: &[u8]| std::str::from_utf8(value).ok().and_then(|v| v.parse::<i64>().ok());
                    link.size = number(values[21]).unwrap_or(0);
                    let flags = values[22];
                    let flag = |at: usize| flags.get(at) == Some(&b'1');
                    link.intermediate = flag(0);
                    link.external_page = flag(1);
                    link.size_exact = flag(2);
                    link.archive_requires_login = flag(3);
                    link.mirror_of = number(values[23]).and_then(|v| u16::try_from(v).ok()).unwrap_or(0);
                    links.push(link);
                }
                _ => {}
            }
        }
        saved
    }

    #[cfg(not(test))]
    unsafe extern "C" {
        fn orbit_state_dir() -> std::os::fd::RawFd;
    }

    /// Saved links from earlier sessions, newest last.
    pub(super) fn load() -> Vec<(Release, Vec<PspkgLink>)> {
        #[cfg(test)]
        let bytes: Option<Vec<u8>> = None;
        #[cfg(not(test))]
        let bytes = super::super::public_feed::read_cache(unsafe { orbit_state_dir() }, FILE, LIMIT);
        let saved = bytes.map(|bytes| decode(&bytes)).unwrap_or_default();
        *SAVED.lock().unwrap_or_else(PoisonError::into_inner) = saved.clone();
        saved
    }

    /// Keeps the latest links of each listing (by listing id) and saves them.
    pub(super) fn remember(listing: &Release, links: &[PspkgLink]) {
        let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
        saved.retain(|(known, _)| known.id() != listing.id());
        if saved.len() >= LISTINGS {
            saved.remove(0);
        }
        let mut kept = Release::empty();
        set(&mut kept.id, listing.id().to_bytes());
        set(&mut kept.game_id, text(&listing.game_id).to_bytes());
        set(&mut kept.title, text(&listing.title).to_bytes());
        set(&mut kept.platform, text(&listing.platform).to_bytes());
        saved.push((kept, links.to_vec()));
        let bytes = encode(&saved);
        drop(saved);
        #[cfg(not(test))]
        if bytes.len() <= LIMIT {
            let _ = super::super::state_file::replace_and_sync(unsafe { orbit_state_dir() }, FILE, TEMP, &bytes);
        }
        #[cfg(test)]
        let _ = (bytes, FILE, TEMP, LIMIT);
    }

    #[cfg(test)]
    pub(super) fn round_trip(listing: &Release, links: &[PspkgLink]) -> Vec<(Release, Vec<PspkgLink>)> {
        decode(&encode(&[(*listing, links.to_vec())]))
    }
}

fn route(link: &PspkgLink) -> Option<&CStr> {
    if link.provider[0] != 0 {
        return Some(text(&link.provider));
    }
    // A non-intermediate choice already names its provider route.
    let url = text(&link.url);
    let pspkg = url
        .to_bytes()
        .strip_prefix(b"https://")
        .is_some_and(|rest| rest.starts_with(b"pspkg.com/") || rest.starts_with(b"www.pspkg.com/"));
    (!link.intermediate
        && !link.external_page
        && link.reason[0] == 0
        && link.option_id[0] != 0
        && !pspkg
        && !url.is_empty())
    .then_some(url)
}

fn extension(name: &[u8]) -> &[u8] {
    name.iter()
        .rposition(|&byte| byte == b'.')
        .filter(|&dot| dot != 0)
        .map_or(&[], |dot| &name[dot + 1..])
}

/// Builds the catalogue source for one resolved PSPKG choice.
pub(super) fn source(listing: &Release, link: &PspkgLink) -> Option<Release> {
    let url = route(link)?;
    if browser_provider(url.to_bytes()) == c"pspkg" || link.archive_requires_login {
        return None;
    }
    let mut release = Release::empty();
    set(&mut release.source, b"remote");
    set(&mut release.remote_catalog_id, b"protobuf");
    set(&mut release.game_id, text(&listing.game_id).to_bytes());
    set(&mut release.platform, text(&listing.platform).to_bytes());
    set(&mut release.format, b"Unknown");
    let title = text(&listing.title).to_bytes();
    if text(&link.content_kind) == c"addon" {
        let name = [&link.group[..], &link.filename, &link.label, &link.edition]
            .into_iter()
            .map(text)
            .find(|value| !value.is_empty())
            .unwrap_or(c"")
            .to_bytes();
        set(&mut release.title, &[title, " · ".as_bytes(), name].concat());
    } else {
        set(&mut release.title, title);
    }
    let title_id = [text(&link.patch_title_id), text(&link.title_id)]
        .into_iter()
        .find(|id| Platform::from_title_id(id.to_bytes()).is_some())
        .unwrap_or(c"");
    set(&mut release.title_id, title_id.to_bytes());
    let version = if link.patch_version[0] != 0 {
        text(&link.patch_version)
    } else {
        text(&link.version)
    };
    set(&mut release.remote_version, version.to_bytes());
    set(&mut release.remote_edition, text(&link.edition).to_bytes());
    let region = if link.patch_region[0] != 0 {
        text(&link.patch_region)
    } else {
        text(&link.region)
    };
    set(&mut release.remote_region, region.to_bytes());
    let name = text(&link.filename);
    if !archive_route(
        &mut release,
        url,
        name,
        extension(name.to_bytes()),
        link.size.max(0),
        !link.size_exact,
    ) {
        return None;
    }
    if text(&release.format) == c"Unknown" && link.format[0] != 0 {
        set(&mut release.format, text(&link.format).to_bytes());
    }
    if release.compression[0] == 0 && link.compression[0] != 0 {
        let compression = text(&link.compression).to_bytes().to_ascii_lowercase();
        set(&mut release.compression, &compression);
    }
    set(
        &mut release.archive_password,
        text(&link.archive_password).to_bytes(),
    );
    Some(release)
}

/// Download preference among hosts that offer the same file.
fn provider_rank(url: &[u8]) -> u8 {
    match browser_provider(url).to_bytes() {
        b"vikingfile" => 0,
        b"akirabox" => 1,
        b"datanodes" => 2,
        b"1fichier" => 3,
        b"" | b"pspkg" => 5,
        _ => 4,
    }
}

fn host(url: &[u8]) -> &[u8] {
    let rest = url
        .strip_prefix(b"https://")
        .or_else(|| url.strip_prefix(b"http://"))
        .unwrap_or(url);
    let end = rest
        .iter()
        .position(|&byte| matches!(byte, b'/' | b'?' | b'#' | b':'))
        .unwrap_or(rest.len());
    let host = &rest[..end];
    host.strip_prefix(b"www.").unwrap_or(host)
}

fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16);
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex),
                bytes.get(index + 2).copied().and_then(hex),
            )
        {
            out.push((high * 16 + low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

/// The file name a provider URL carries in its last path segment, if any.
fn url_filename(url: &[u8]) -> Vec<u8> {
    let path = url.split(|&byte| byte == b'?' || byte == b'#').next().unwrap_or(&[]);
    let last = path.rsplit(|&byte| byte == b'/').next().unwrap_or(&[]);
    let name = percent_decode(last);
    if extension(&name).is_empty() {
        Vec::new()
    } else {
        name
    }
}

/// File names compared case-insensitively without spaces, punctuation or
/// the "[PSPKG.com]" tag uploaders add.
pub(super) fn normalized_name(name: &[u8]) -> Vec<u8> {
    let lower = name.to_ascii_lowercase();
    let mut kept = Vec::with_capacity(lower.len());
    let mut index = 0;
    while index < lower.len() {
        if lower[index..].starts_with(b"pspkg.com") {
            index += b"pspkg.com".len();
            continue;
        }
        if lower[index].is_ascii_alphanumeric() {
            kept.push(lower[index]);
        }
        index += 1;
    }
    kept
}

/// Exact sizes must be equal; an estimate may differ by about 2%.
pub(super) fn same_size(first: (i64, bool), other: (i64, bool)) -> bool {
    let ((left, left_exact), (right, right_exact)) = (first, other);
    if left <= 0 || right <= 0 {
        return false;
    }
    if left_exact && right_exact {
        return left == right;
    }
    let (low, high) = (left.min(right) as i128, left.max(right) as i128);
    (high - low) * 50 <= high
}

/// What grouping needs to know about one resolved provider link.
#[derive(Default)]
pub(super) struct Entry {
    /// Edition and group label; empty when the link has no section.
    pub(super) section: Vec<u8>,
    pub(super) route: Vec<u8>,
    pub(super) name: Vec<u8>,
    pub(super) size: i64,
    pub(super) exact: bool,
    pub(super) kind: Vec<u8>,
    pub(super) password: Vec<u8>,
}

fn entry(link: &PspkgLink, route: &[u8]) -> Entry {
    let label = text(&link.group).to_bytes();
    let label: Vec<u8> = label
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(&b' ')
        .to_ascii_lowercase();
    let section = if label.is_empty() {
        Vec::new()
    } else {
        [text(&link.edition_id).to_bytes(), b"\0", &label].concat()
    };
    let name = text(&link.filename).to_bytes();
    // A URL's last segment is a file name only when it has an extension:
    // "/f/<token>" (VikingFile) or "/<code>/file" (AkiraBox) name nothing.
    let name = if name.is_empty() {
        let guess = url_filename(route);
        let named = guess
            .iter()
            .rposition(|&byte| byte == b'.')
            .is_some_and(|dot| dot > 0 && guess.len() - dot >= 2 && guess.len() - dot <= 6);
        if named { guess } else { Vec::new() }
    } else {
        name.to_vec()
    };
    Entry {
        section,
        route: route.to_vec(),
        name: normalized_name(&name),
        size: link.size,
        exact: link.size_exact,
        kind: text(&link.content_kind).to_bytes().to_vec(),
        password: text(&link.archive_password).to_bytes().to_vec(),
    }
}

/// Two links are different files when both report a size and the sizes
/// disagree (beyond the estimate tolerance), or their archive passwords
/// differ. Hosts often rename one upload, so a name alone never splits a
/// PSPKG section; across sections, `same_file` needs name and size to match.
fn conflicting(first: &Entry, other: &Entry) -> bool {
    let sizes = first.size > 0
        && other.size > 0
        && !same_size((first.size, first.exact), (other.size, other.exact));
    sizes || first.password != other.password
}

fn same_file(first: &Entry, other: &Entry) -> bool {
    !first.name.is_empty()
        && first.name == other.name
        && same_size((first.size, first.exact), (other.size, other.exact))
        && first.password == other.password
        && (first.kind.is_empty() || other.kind.is_empty() || first.kind == other.kind)
}

/// Groups links that are the same file. Groups keep the order of their first
/// link, and links keep their page order inside a group.
pub(super) fn groups(entries: &[Entry]) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..entries.len()).collect();
    // Union-find can chain A~B~C into one group even when A and C conflict
    // (a section link with no name bridging two different files). Check the
    // whole candidate group before joining.
    fn root(parent: &mut [usize], mut index: usize) -> usize {
        while parent[index] != index {
            parent[index] = parent[parent[index]];
            index = parent[index];
        }
        index
    }
    for first in 0..entries.len() {
        for other in first + 1..entries.len() {
            let (left, right) = (&entries[first], &entries[other]);
            // One file: the same provider URL, the same name and size, or the
            // same PSPKG section when nothing known about the files disagrees.
            let same = left.route == right.route
                || same_file(left, right)
                || (!left.section.is_empty()
                    && left.section == right.section
                    && !conflicting(left, right));
            if !same {
                continue;
            }
            let (a, b) = (root(&mut parent, first), root(&mut parent, other));
            if a == b {
                continue;
            }
            let joined = |parent: &mut [usize], top: usize| -> Vec<usize> {
                (0..entries.len()).filter(|&index| root(parent, index) == top).collect()
            };
            let (left_group, right_group) = (joined(&mut parent, a), joined(&mut parent, b));
            let clash = left_group.iter().any(|&l| {
                right_group.iter().any(|&r| {
                    entries[l].route != entries[r].route && conflicting(&entries[l], &entries[r])
                })
            });
            if !clash {
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut grouped: Vec<Vec<usize>> = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    for index in 0..entries.len() {
        let top = root(&mut parent, index);
        match roots.iter().position(|&known| known == top) {
            Some(at) => grouped[at].push(index),
            None => {
                roots.push(top);
                grouped.push(vec![index]);
            }
        }
    }
    grouped
}

fn push_keyword(keywords: &mut Vec<CString>, value: &[u8]) {
    if keywords
        .iter()
        .any(|known| known.to_bytes().eq_ignore_ascii_case(value))
    {
        return;
    }
    if let Ok(value) = CString::new(value) {
        keywords.push(value);
    }
}

fn digits(text: &[u8], at: usize) -> usize {
    text[at..].iter().take_while(|byte| byte.is_ascii_digit()).count()
}

/// Version numbers such as 01.002.001 or v1.500, written as "v01.002.001".
fn versions(text: &[u8], found: &mut Vec<Vec<u8>>) {
    let mut index = 0;
    while index < text.len() {
        let open = |at: usize| at == 0 || !(text[at - 1].is_ascii_alphanumeric() || text[at - 1] == b'.');
        // A leading "v" belongs to the version: "(v01.002.001)".
        let boundary = open(index) || (matches!(text[index - 1], b'v' | b'V') && open(index - 1));
        let lead = digits(text, index);
        if !boundary || lead == 0 || lead > 2 {
            index += lead.max(1);
            continue;
        }
        let mut end = index + lead;
        let mut parts = 1;
        while end < text.len() && text[end] == b'.' {
            let width = digits(text, end + 1);
            if !(2..=3).contains(&width) {
                break;
            }
            end += 1 + width;
            parts += 1;
        }
        let closed = end == text.len() || !(text[end].is_ascii_alphanumeric() || (text[end] == b'.' && digits(text, end + 1) > 0));
        if parts >= 2 && closed {
            let version = [b"v".as_slice(), &text[index..end]].concat();
            if !found.contains(&version) {
                found.push(version);
            }
        }
        index = end.max(index + 1);
    }
}

/// Firmware ranges such as "4.xx-10.xx", "9.xx to 11.xx" or "4.xx+".
fn firmware(text: &[u8], found: &mut Vec<Vec<u8>>) {
    let lower = text.to_ascii_lowercase();
    let mut index = 0;
    let at = |index: usize| -> Option<(u8, usize)> {
        let width = digits(&lower, index);
        if width == 0 || width > 2 || (index > 0 && lower[index - 1].is_ascii_digit()) {
            return None;
        }
        let end = index + width;
        lower[end..].starts_with(b".xx").then(|| {
            let number = std::str::from_utf8(&lower[index..end]).ok()?.parse().ok()?;
            Some((number, end + 3))
        })?
    };
    while index < lower.len() {
        let Some((low, end)) = at(index) else {
            index += 1;
            continue;
        };
        let rest = &lower[end..];
        let spaces = |offset: usize| rest[offset..].iter().take_while(|byte| **byte == b' ').count();
        let mut cursor = spaces(0);
        let separator = if rest[cursor..].starts_with(b"-") || rest[cursor..].starts_with(b"~") {
            1
        } else if rest[cursor..].starts_with(b"to ") {
            2
        } else {
            0
        };
        let mut range = None;
        if separator != 0 {
            cursor += separator;
            cursor += spaces(cursor);
            if let Some((high, after)) = at(end + cursor) {
                range = Some((high, after));
            }
        }
        let value = if let Some((high, after)) = range {
            index = after;
            format!("{low}.xx-{high}.xx")
        } else if rest.starts_with(b"+") {
            index = end + 1;
            format!("{low}.xx+")
        } else {
            index = end;
            format!("{low}.xx")
        };
        let value = value.into_bytes();
        if !found.contains(&value) {
            found.push(value);
        }
    }
}

/// Short labels for a source: version, edition words, DLC, backport and
/// firmware ranges, in that order and without repeats.
pub(super) fn keywords<'a>(texts: impl IntoIterator<Item = &'a [u8]> + Clone) -> Vec<CString> {
    let mut keywords = Vec::new();
    let mut found = Vec::new();
    for text in texts.clone() {
        versions(text, &mut found);
    }
    for version in &found {
        push_keyword(&mut keywords, version);
    }
    let words: Vec<Vec<u8>> = texts
        .clone()
        .into_iter()
        .flat_map(|text| text.split(|byte| !byte.is_ascii_alphanumeric()))
        .filter(|word| !word.is_empty())
        .map(<[u8]>::to_ascii_lowercase)
        .collect();
    let has = |names: &[&[u8]]| words.iter().any(|word| names.contains(&word.as_slice()));
    for (names, label) in [
        (&[b"ultimate".as_slice()][..], b"Ultimate".as_slice()),
        (&[b"deluxe"], b"Deluxe"),
        (&[b"special"], b"Special"),
        (&[b"edition"], b"Edition"),
        (&[b"dlc", b"dlcs"], b"DLC"),
        (&[b"backport", b"backported"], b"Backport"),
    ] {
        if has(names) {
            push_keyword(&mut keywords, label);
        }
    }
    let mut ranges = Vec::new();
    for text in texts {
        firmware(text, &mut ranges);
    }
    for range in &ranges {
        // "4.xx" alone adds nothing when "4.xx+" or "4.xx-10.xx" is listed.
        let bare = !range.contains(&b'-') && !range.ends_with(b"+");
        if bare
            && ranges
                .iter()
                .any(|other| other != range && other.starts_with(range))
        {
            continue;
        }
        push_keyword(&mut keywords, range);
    }
    keywords
}

fn is_version(keyword: &CStr) -> bool {
    keyword.to_bytes().first() == Some(&b'v')
}

fn is_firmware(keyword: &CStr) -> bool {
    keyword.to_bytes().windows(3).any(|part| part.eq_ignore_ascii_case(b".xx"))
}

/// "v01.002.001" and "v1.002.001" name the same version.
fn version_value(keyword: &CStr) -> Vec<u64> {
    keyword.to_bytes()[1..]
        .split(|&byte| byte == b'.')
        .map(|part| std::str::from_utf8(part).ok().and_then(|part| part.parse().ok()).unwrap_or(u64::MAX))
        .collect()
}

/// Keywords for one source: its own name and section first, then a version
/// or firmware range from the PSPKG file title only when those name none.
pub(super) fn source_keywords(specific: &[&[u8]], general: &[&[u8]]) -> Vec<CString> {
    let mut chosen = keywords(specific.iter().copied());
    let fallback = keywords(general.iter().copied());
    if !chosen.iter().any(|keyword| is_version(keyword)) {
        let versions: Vec<CString> = fallback.iter().filter(|keyword| is_version(keyword)).cloned().collect();
        chosen.splice(0..0, versions);
    }
    if !chosen.iter().any(|keyword| is_firmware(keyword)) {
        chosen.extend(fallback.iter().filter(|keyword| is_firmware(keyword)).cloned());
    }
    let mut unique: Vec<CString> = Vec::new();
    for keyword in chosen {
        let same = |known: &CString| {
            known == &keyword
                || (is_version(known) && is_version(&keyword) && version_value(known) == version_value(&keyword))
        };
        if !unique.iter().any(same) {
            unique.push(keyword);
        }
    }
    unique
}

struct Candidate<'a> {
    link: &'a PspkgLink,
    route: Vec<u8>,
    release: Release,
}

/// Builds one source from links that are the same file.
fn merged(members: &[&Candidate]) -> Vec<Source> {
    let mut ordered: Vec<&Candidate> = Vec::new();
    for member in members {
        if !ordered.iter().any(|known| known.route == member.route) {
            ordered.push(member);
        }
    }
    // Stable: page order is kept between hosts of the same rank.
    ordered.sort_by_key(|member| provider_rank(&member.route));
    let Some((first, rest)) = ordered.split_first() else {
        return Vec::new();
    };
    let mut release = first.release;
    let mut routes = vec![first.route.clone()];
    let mut providers = Vec::new();
    fn add_provider(providers: &mut Vec<CString>, route: &[u8]) {
        let host = host(route);
        if !host.is_empty() && !providers.iter().any(|known| known.to_bytes() == host) {
            providers.extend(CString::new(host).ok());
        }
    }
    add_provider(&mut providers, &first.route);
    let mut encoded = Vec::new();
    let mut separate = Vec::new();
    for member in rest {
        let url = CString::new(member.route.clone()).ok();
        let fallback = url.as_ref().is_some_and(|url| {
            pspkg_mirrors::page_fallback(url.to_bytes())
                && pspkg_mirrors::encode((true, url), &mut encoded)
        });
        if fallback {
            routes.push(member.route.clone());
            add_provider(&mut providers, &member.route);
        } else {
            // A host Orbit cannot open as a fallback stays its own source.
            separate.push(*member);
        }
    }
    // The largest known size stands in when the primary host gave none.
    if release.size <= 0 && release.display_size <= 0 {
        release.display_size = ordered
            .iter()
            .map(|member| member.link.size)
            .max()
            .unwrap_or(0);
    }
    if release.filename[0] == 0 && release.remote_filename[0] == 0 {
        if let Some(named) = ordered.iter().find(|member| member.release.remote_filename[0] != 0) {
            set(&mut release.remote_filename, text(&named.release.remote_filename).to_bytes());
        }
    }
    if !encoded.is_empty() {
        set(&mut release.pspkg_mirrors, &encoded);
        if !pspkg_mirrors::valid(&release) {
            release.pspkg_mirrors[0] = 0;
            routes.truncate(1);
            providers.truncate(1);
            separate = rest.to_vec();
        }
    }
    // The file's own name and section describe it; the PSPKG file title and
    // listed version only fill in what those leave out.
    let specific: Vec<&[u8]> = members
        .iter()
        .flat_map(|member| [&member.link.filename[..], &member.link.group].map(|field| text(field).to_bytes()))
        .chain(members.iter().map(|member| url_filename_ref(&member.route)))
        .collect();
    let mut general: Vec<&[u8]> = members
        .iter()
        .flat_map(|member| [&member.link.edition[..], &member.link.label].map(|field| text(field).to_bytes()))
        .collect();
    for member in members {
        for field in [&member.link.patch_version, &member.link.version] {
            let value = text(field).to_bytes();
            if !value.is_empty() && !general.contains(&value) {
                general.push(value);
            }
        }
    }
    let keywords = source_keywords(&specific, &general);
    let mut sources = vec![Source {
        routes,
        providers,
        keywords,
        release,
    }];
    for member in separate {
        sources.extend(merged(&[member]));
    }
    sources
}

/// The last path segment of a URL when it looks like a file name.
fn url_filename_ref(url: &[u8]) -> &[u8] {
    let path = url.split(|&byte| byte == b'?' || byte == b'#').next().unwrap_or(&[]);
    let last = path.rsplit(|&byte| byte == b'/').next().unwrap_or(&[]);
    if extension(last).is_empty() { &[] } else { last }
}

/// Lists the resolved provider routes of a fetched PSPKG page as sources, one
/// per file.
/// Lists every resolved provider route of a fetched PSPKG page as a source,
/// and remembers the page's links so the sources survive a restart.
pub(super) fn register(listing: &Release, links: &[PspkgLink]) {
    loaded();
    add(listing, links);
    store::remember(listing, links);
}

fn add(listing: &Release, links: &[PspkgLink]) {
    let candidates: Vec<Candidate> = links
        .iter()
        .filter_map(|link| {
            let release = source(listing, link)?;
            let route = route(link)?.to_bytes().to_vec();
            Some(Candidate {
                link,
                route,
                release,
            })
        })
        .collect();
    let entries: Vec<Entry> = candidates
        .iter()
        .map(|candidate| entry(candidate.link, &candidate.route))
        .collect();
    let mut sources = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    for group in groups(&entries) {
        let members: Vec<&Candidate> = group.iter().map(|&index| &candidates[index]).collect();
        for source in merged(&members) {
            // A new fetch replaces sources that share a provider URL with it.
            sources.retain(|known| {
                known.release.id() != source.release.id()
                    && !known.routes.iter().any(|route| source.routes.contains(route))
            });
            if sources.len() >= LIMIT {
                sources.remove(0);
            }
            sources.push(source);
        }
    }
}

pub(super) fn find(id: &CStr) -> Option<Release> {
    loaded();
    let sources = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    sources
        .iter()
        .find(|known| known.release.id() == id)
        .map(|known| known.release)
}

/// The listed source for a PSPKG choice, if its provider route was resolved.
pub(super) fn id_for(link: &PspkgLink) -> Option<[c_char; 24]> {
    loaded();
    let route = route(link)?.to_bytes();
    let sources = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    sources
        .iter()
        .rev()
        .find(|known| known.routes.iter().any(|known| known == route))
        .map(|known| {
            let mut id = [0; 24];
            set(&mut id, known.release.id().to_bytes());
            id
        })
}

pub(super) fn for_game(game: &CStr, platform: &CStr) -> Vec<Listed> {
    loaded();
    let sources = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    sources
        .iter()
        .filter(|known| {
            text(&known.release.game_id) == game
                && (platform.is_empty() || text(&known.release.platform) == platform)
        })
        .map(|known| Listed {
            release: known.release,
            providers: known.providers.clone(),
            keywords: known.keywords.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Route classification asks the native service whether fixtures are allowed.
    // Unit tests link without the C service, so answer as a production build.
    #[unsafe(no_mangle)]
    extern "C" fn orbit_backend_test_mode() -> bool {
        false
    }

    fn link(provider: &CStr, filename: &[u8]) -> PspkgLink {
        // The native choice consists of zero-valid arrays and scalars.
        let mut link: PspkgLink = unsafe { std::mem::zeroed() };
        set(&mut link.provider, provider.to_bytes());
        set(&mut link.url, b"https://pspkg.com/download.php?id=64007");
        set(&mut link.filename, filename);
        set(&mut link.title_id, b"PPSA08560");
        set(&mut link.version, b"1.500");
        set(&mut link.option_id, b"rs-pspkg--26734ebae8b6");
        link.intermediate = true;
        link.size = 73_770_000_000;
        link
    }

    fn listing() -> Release {
        let mut release = Release::empty();
        set(&mut release.id, b"pspkg-ps5-7521");
        set(&mut release.game_id, b"split-fiction");
        set(&mut release.title, b"Split Fiction");
        set(&mut release.platform, b"ps5");
        release
    }

    #[test]
    fn pspkg_routes_become_one_source_per_file_with_fallbacks() {
        // resolved provider routes become catalogue sources
        {
            let viking = link(
                c"https://vikingfile.com/f/AbCdEf1234",
                b"split fiction UP0006-PPSA08560_00-SPLITGAME0000000-A01500-V01500.pkg",
            );
            let release = source(&listing(), &viking).expect("provider source");
            assert_eq!(text(&release.source), c"remote");
            assert_eq!(text(&release.remote_catalog_id), c"protobuf");
            assert!(release.id().to_bytes().starts_with(b"rs-pb-"));
            assert!(release.remote_page);
            assert_eq!(
                text(&release.browser_url),
                c"https://vikingfile.com/f/AbCdEf1234"
            );
            assert_eq!(text(&release.title_id), c"PPSA08560");
            assert_eq!(text(&release.game_id), c"split-fiction");

            register(&listing(), std::slice::from_ref(&viking));
            assert_eq!(find(release.id()).map(|found| found.id().to_owned()), Some(release.id().to_owned()));
            assert_eq!(
                id_for(&viking).map(|id| text(&id).to_owned()),
                Some(release.id().to_owned())
            );
            assert!(
                for_game(c"split-fiction", c"ps5")
                    .iter()
                    .any(|found| found.release.id() == release.id())
            );
        }
        // unresolved pspkg routes are not sources
        {
            let mut pending = link(c"", b"Game.pkg");
            assert!(source(&listing(), &pending).is_none());
            // A direct choice that still points at PSPKG is not a provider route.
            pending.intermediate = false;
            assert!(source(&listing(), &pending).is_none());
        }
        // gta sections and shared urls become one source per file
        {
            let entries: Vec<Entry> = GTA
                .iter()
                .map(|(edition, group, url)| entry(&gta_link(*edition, group, url), url.as_bytes()))
                .collect();
            let grouped = groups(&entries);
            assert_eq!(grouped.len(), 8);
            // "Dlcs by Scene (ultimate)" (edition 1) and "DLCs  By Scene" (edition 2)
            // share their provider URLs, so they are one file with four hosts.
            let dlcs = grouped.iter().find(|group| group.contains(&3)).unwrap();
            let mut urls: Vec<&str> = dlcs.iter().map(|&index| GTA[index].2).collect();
            urls.sort_unstable();
            urls.dedup();
            assert_eq!(urls.len(), 4);
            assert!(dlcs.contains(&23) && dlcs.contains(&28));
            // The same Pro Fix URL listed in two editions is one source.
            assert!(grouped.iter().any(|group| group == &vec![4, 5]));
        }
        // one file on several hosts is one source with ordered fallbacks
        {
            let group = "Dlcs by Scene (ultimate)";
            let mut links: Vec<PspkgLink> = [
                "https://sharer.sh/4tWYZkY",
                "https://filekeeper.net/cn7fenfsy3ta/13_DLCs_Scene[PSPKG.com].zip",
                "https://akirabox.to/k0emb95yyGVb/file",
                "https://vikingfile.com/f/CvuoiWBG5g",
            ]
            .iter()
            .map(|url| gta_link(1, group, url))
            .collect();
            for link in &mut links {
                set(&mut link.filename, b"13_DLCs_Scene[PSPKG.com].zip");
                set(&mut link.game_name, b"GTA VI");
                link.size = 21_474_836_480;
            }
            let mut listing = listing();
            set(&mut listing.game_id, b"gta-vi-merge-test");
            register(&listing, &links);
            let listed = for_game(c"gta-vi-merge-test", c"ps5");
            let merged = listed
                .iter()
                .find(|found| found.providers.len() > 1)
                .expect("merged source");
            assert_eq!(
                text(&merged.release.browser_url),
                c"https://vikingfile.com/f/CvuoiWBG5g"
            );
            let hosts: Vec<&[u8]> = merged.providers.iter().map(|host| host.to_bytes()).collect();
            assert_eq!(hosts[..2], [b"vikingfile.com".as_slice(), b"akirabox.to"]);
            assert!(pspkg_mirrors::valid(&merged.release));
            let fallbacks: Vec<Release> = pspkg_mirrors::routes(&merged.release, c"").collect();
            assert_eq!(fallbacks.len(), hosts.len() - 1);
            assert_eq!(
                text(&fallbacks[0].browser_url),
                c"https://akirabox.to/k0emb95yyGVb/file"
            );
            assert!(fallbacks[0].remote_provider_page[0] == 0);
            assert!(fallbacks[0].id().to_bytes().starts_with(b"rs-p-"));
            assert_eq!(
                pspkg_mirrors::route(&merged.release, fallbacks[0].id()).map(|route| route.id().to_owned()),
                Some(fallbacks[0].id().to_owned())
            );
            // Every host's PSPKG choice points at the merged source.
            for link in &links[1..] {
                if pspkg_mirrors::page_fallback(route(link).unwrap().to_bytes()) {
                    assert_eq!(
                        id_for(link).map(|id| text(&id).to_owned()),
                        Some(merged.release.id().to_owned())
                    );
                }
            }
            assert!(merged.keywords.iter().any(|keyword| keyword.to_bytes() == b"DLC"));
            assert!(merged.keywords.iter().any(|keyword| keyword.to_bytes() == b"Ultimate"));
        }
        // saved links rebuild the same sources
        {
            let viking = link(
                c"https://vikingfile.com/f/AbCdEf1234",
                b"split fiction UP0006-PPSA08560_00-SPLITGAME0000000-A01500-V01500.pkg",
            );
            let restored = store::round_trip(&listing(), std::slice::from_ref(&viking));
            assert_eq!(restored.len(), 1);
            let (saved_listing, saved_links) = &restored[0];
            assert_eq!(text(&saved_listing.game_id), c"split-fiction");
            assert_eq!(saved_links.len(), 1);
            let before = source(&listing(), &viking).unwrap();
            let after = source(saved_listing, &saved_links[0]).unwrap();
            assert_eq!(before.id(), after.id());
            assert_eq!(saved_links[0].size, viking.size);
            assert_eq!(saved_links[0].intermediate, viking.intermediate);
        }
    }

    const GTA: &[(u8, &str, &str)] = &[
        (0, "Game +backport 4.xx+ + all fixes +Dlcs(ultimate)", "https://filekeeper.net/1tu6mkoexkn0/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg"),
        (0, "Game +backport 4.xx+ + all fixes +Dlcs(ultimate)", "https://vikingfile.com/f/gLNced2xaa"),
        (0, "Game +backport 4.xx+ + all fixes +Dlcs(ultimate)", "https://akirabox.to/N2p3D0r5p3Ma/file"),
        (1, "Dlcs by Scene (ultimate)", "https://vikingfile.com/f/CvuoiWBG5g"),
        (0, "Pro Fix (9.xx to 11.xx)", "https://vikingfile.com/f/hYvow5rkoM"),
        (1, "Pro Fix (9.xx to 11.xx)", "https://vikingfile.com/f/hYvow5rkoM"),
        (1, "Game +backport 4.xx+ + all fixes", "https://vikingfile.com/f/yS718PNbbC"),
        (0, "Game +backport 4.xx+ + all fixes +Dlcs(ultimate)", "https://sharer.sh/S57TbVp"),
        (2, "Game (v01.002.001)PKG", "https://akirabox.com/k0emb954lGVb/file"),
        (1, "Dlcs by Scene (ultimate)", "https://filekeeper.net/cn7fenfsy3ta/13_DLCs_Scene[PSPKG.com].zip"),
        (1, "Dlcs by Scene (ultimate)", "https://akirabox.to/k0emb95yyGVb/file"),
        (2, "Game (v01.002.001)PKG", "https://datanodes.to/adhdtiorsk26/CODENAME-VICE-Compressed.7z"),
        (2, "Game (v01.002.001)PKG", "https://sharer.sh/6Il5uBR"),
        (2, "Game (v01.002.001)PKG", "https://filekeeper.net/4i99stl8b5ys/Grand_Theft_Auto_VI_(GTA_6)_-_Game_(v01.002.001[PKG]-[PSPKG.com].7z"),
        (1, "Dlcs by Scene (ultimate)", "https://sharer.sh/4tWYZkY"),
        (2, "Game (v01.002.001)PKG", "https://vikingfile.com/f/kktIQt2AM6"),
        (2, "Game (v01.002.001)Dump", "https://akirabox.com/2WVGrvXyMGkx/file"),
        (2, "Game (v01.002.001)Dump", "https://datanodes.to/p67rpqj70uly/CODENAME-VICE.7z"),
        (2, "Game (v01.002.001)Dump", "https://sharer.sh/d13QxKz"),
        (2, "Game (v01.002.001)Dump", "https://filekeeper.net/o4l42ttnjnm9/CODENAME-VICE[PSPKG.com].7z"),
        (2, "Game (v01.002.001)Dump", "https://vikingfile.com/f/v2SvoG0Qeb"),
        (2, "Game (v01.002.001)Dump", "https://gofile.io/d/5ee5EnOb"),
        (2, "Game (v01.002.001)Dump", "https://ffdl.cybar.to/vpm9prasjrr9"),
        (2, "DLCs  By Scene", "https://vikingfile.com/f/CvuoiWBG5g"),
        (2, "DLCs  By Scene", "https://filekeeper.net/cn7fenfsy3ta/13_DLCs_Scene[PSPKG.com].zip"),
        (2, "DLCs  By Scene", "https://sharer.sh/4tWYZkY"),
        (3, "New (pro slim fat)Backport 4.xx-10.xx (Recommended) @nick_eb", "https://vikingfile.com/f/IcQmX3tvmx"),
        (3, "Game pkg 01.002.001", "https://sharer.sh/oltom0X"),
        (2, "DLCs  By Scene", "https://akirabox.to/k0emb95yyGVb/file"),
        (3, "Game pkg 01.002.001", "https://akirabox.to/dkD3Y2vPozLQ/file"),
        (3, "Game pkg 01.002.001", "https://vikingfile.com/f/54VHFcPHGM"),
        (3, "Game pkg 01.002.001", "https://filekeeper.net/7qfq2jpsh9r3/Grand_Theft_Auto_VI_[PPSA38500]_[v01.002]-[PSPKG.com].pkg"),
    ];

    fn gta_link(edition: u8, group: &str, url: &str) -> PspkgLink {
        let mut link = link(&CString::new(url).unwrap(), b"");
        set(&mut link.edition_id, format!("{}", 29000 + u32::from(edition)).as_bytes());
        set(&mut link.group, group.as_bytes());
        link.size = 0;
        link
    }

    #[test]
    fn sources_merge_only_matching_files() {
        // matching names and sizes merge across sections
        {
            let file = |section: &[u8], route: &[u8], name: &[u8], size, exact| Entry {
                section: section.to_vec(),
                route: route.to_vec(),
                name: normalized_name(name),
                size,
                exact,
                ..Entry::default()
            };
            let entries = [
                file(b"1\0dlcs", b"https://a/1", b"13_DLCs_Scene[PSPKG.com].zip", 21_474_836_480, true),
                file(b"3\0dlcs by scene", b"https://b/2", b"13 DLCs Scene.zip", 21_200_000_000, false),
                file(b"3\0other", b"https://c/3", b"13 DLCs Scene.zip", 21_474_836_481, true),
                file(b"4\0other", b"https://d/4", b"13 DLCs Scene.zip", 25_000_000_000, false),
                file(b"", b"https://e/5", b"Other.zip", 21_474_836_480, true),
            ];
            let grouped = groups(&entries);
            // 1 and 2 match by name and estimate. 3 is exact and one byte off the
            // exact size in 1, so it is a different file even though it is within
            // 2% of the estimate in 2. 4 is 16% larger.
            assert_eq!(grouped, vec![vec![0, 1], vec![2], vec![3], vec![4]]);
            assert!(same_size((100, false), (102, true)));
            assert!(!same_size((100, false), (103, true)));
            assert!(!same_size((100, true), (101, true)));
            assert!(!same_size((0, false), (0, false)));
            assert_eq!(
                normalized_name(b"CODENAME-VICE[PSPKG.com].7z"),
                normalized_name(b"codename vice.7z")
            );
        }
        // a shared section never merges different files
        {
            let entry = |section: &[u8], route: &[u8], name: &[u8], size: i64| Entry {
                section: section.to_vec(),
                route: route.to_vec(),
                name: normalized_name(name),
                size,
                exact: false,
                kind: Vec::new(),
                password: Vec::new(),
            };
            let entries = [
                entry(b"1\0game", b"https://vikingfile.com/f/aaaaaaaaaa", b"Game.pkg", 200_900_000_000),
                // Same section, a name-less host: joins the game.
                entry(b"1\0game", b"https://sharer.sh/Abc1", b"", 0),
                // Same section but a different file (a DLC zip): stays separate.
                entry(b"1\0game", b"https://akirabox.to/bbbbbbbbbbbb/file", b"13_DLCs_Scene.zip", 5_000_000),
                // Another section, same name and size within 2%: merges with the game.
                entry(b"2\0other", b"https://filekeeper.net/cccccccccccc/Game.pkg", b"Game.pkg", 200_950_000_000),
            ];
            assert_eq!(groups(&entries), vec![vec![0, 1, 3], vec![2]]);
        }
    }

    fn labels(texts: &[&str]) -> Vec<String> {
        keywords(texts.iter().map(|text| text.as_bytes()))
            .into_iter()
            .map(|keyword| keyword.into_string().unwrap())
            .collect()
    }

    #[test]
    fn source_keywords_name_version_edition_and_firmware() {
        // keywords name version edition dlc backport and firmware
        {
            assert_eq!(
                labels(&[
                    "GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg",
                    "Game +backport 4.xx+ + all fixes +Dlcs(ultimate)",
                ]),
                ["v01.002.001", "Ultimate", "DLC", "Backport", "4.xx+"]
            );
            assert_eq!(
                labels(&["New (pro slim fat)Backport 4.xx-10.xx (Recommended) @nick_eb"]),
                ["Backport", "4.xx-10.xx"]
            );
            assert_eq!(labels(&["Pro Fix (9.xx to 11.xx)"]), ["9.xx-11.xx"]);
            assert_eq!(
                labels(&["Game (v01.002.001)PKG", "Special Edition", "1.500"]),
                ["v01.002.001", "v1.500", "Special", "Edition"]
            );
            // Sizes, title IDs and content IDs are not versions.
            assert!(labels(&["UP0006-PPSA08560_00-SPLITGAME0000000-A01500-V01500.pkg", "73.7 GB"]).is_empty());
        }
        // source keywords prefer the file and merge equal versions
        {
            let names = |list: Vec<CString>| list.iter().map(|k| k.to_str().unwrap().to_owned()).collect::<Vec<_>>();
            let pro = source_keywords(
                &[b"PPSA38500_00-GRANDTHEFTAUTO00-ProFix [PSPKG.com].pkg", b"Pro Fix (9.xx to 11.xx)"],
                &[b"BP 4.xx+ - PKG - (v01.002.001) - all fixes (Direct PKG)", b"Viki", b"1.002.001"],
            );
            assert_eq!(names(pro), ["v01.002.001", "9.xx-11.xx"]);
            let backport = source_keywords(
                &[b"PKG-Backport-Grand Theft Auto VI PPSA38500 v01.002.002 [PSPKG.com].zip", b"Backport PKG (4.xx-10.xx)"],
                &[b"PPSA38500 01.002.001 PKG (Old Release)", b"01.002.001"],
            );
            assert_eq!(names(backport), ["v01.002.002", "Backport", "4.xx-10.xx"]);
        }
    }
}
