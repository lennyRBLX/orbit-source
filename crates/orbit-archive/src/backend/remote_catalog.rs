use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{self, NonNull};

use sha2::{Digest, Sha256};

use super::{
    json::{self, Json, cJSON_GetObjectItemCaseSensitive as field},
    release::{Release, set, text},
    remote_file::token,
    remote_map::{Object, map_link},
    remote_release::hex,
    remote_saved::{provider_link_url, remote_link_host},
    remote_url::fixture_path,
};

const VISIBLE_LIMIT: usize = 2048;
const MIRROR_RESERVE: usize = 2048;
const SCAN_LIMIT: usize = 3 * VISIBLE_LIMIT;
const PSPKG_LIMIT: usize = 8192;
const TITLE_LIMIT: usize = 128;

/// Owns storage allocated with libc because native callers release it with free.
struct Table {
    data: *mut Release,
    capacity: usize,
    len: usize,
}

impl Table {
    fn new() -> Self {
        Self {
            data: ptr::null_mut(),
            capacity: 0,
            len: 0,
        }
    }

    fn reserve(&mut self, capacity: usize) -> Result<(), ()> {
        if self.capacity >= capacity {
            return Ok(());
        }
        let size = size_of::<Release>().checked_mul(capacity).ok_or(())?;
        let data = NonNull::new(unsafe { libc::realloc(self.data.cast(), size) }).ok_or(())?;
        self.data = data.as_ptr().cast();
        self.capacity = capacity;
        Ok(())
    }

    fn slot(&self, index: usize) -> *mut Release {
        debug_assert!(index < self.capacity);
        unsafe { self.data.add(index) }
    }

    fn row(&self, index: usize) -> &Release {
        debug_assert!(index < self.len);
        unsafe { &*self.slot(index) }
    }

    fn copy(&mut self, from: usize, to: usize) {
        unsafe { ptr::copy(self.slot(from), self.slot(to), 1) };
    }

    fn push(&mut self, release: &Release) -> Result<(), ()> {
        if self.len == self.capacity {
            self.reserve((self.capacity * 2).max(16))?;
        }
        unsafe { self.slot(self.len).write(*release) };
        self.len += 1;
        Ok(())
    }

    fn set_mirror(&mut self, index: usize, key: &[u8]) {
        set(unsafe { &mut (*self.slot(index)).mirror_key }, key);
    }

    fn sort_and_deduplicate(&mut self) {
        if self.len < 2 {
            return;
        }
        let mut indices: Vec<_> = (0..self.len).collect();
        indices.sort_unstable_by(|&a, &b| self.row(a).id().cmp(self.row(b).id()).then(a.cmp(&b)));
        let mut destinations = vec![0; self.len];
        for (position, original) in indices.into_iter().enumerate() {
            destinations[original] = position;
        }
        for index in 0..self.len {
            while destinations[index] != index {
                let target = destinations[index];
                unsafe {
                    ptr::swap_nonoverlapping(self.slot(index), self.slot(target), 1);
                }
                destinations.swap(index, target);
            }
        }
        let mut unique = 1;
        for index in 1..self.len {
            if self.row(unique - 1).id() != self.row(index).id() {
                self.copy(index, unique);
                unique += 1;
            }
        }
        self.len = unique;
    }

    fn into_raw(mut self) -> *mut c_void {
        std::mem::replace(&mut self.data, ptr::null_mut()).cast()
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        unsafe { libc::free(self.data.cast()) };
    }
}

struct Document(*mut Json);

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

pub(super) fn pspkg_platform(source: &CStr) -> Option<&'static CStr> {
    match source.to_bytes() {
        b"pspkg-ps5" => Some(c"PS5"),
        b"pspkg-ps4" => Some(c"PS4"),
        _ => None,
    }
}

fn find<T: PartialEq>(haystack: &[T], needle: &[T]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|candidate| candidate == needle)
}

/// The scanner also imports Arabic titles separately. General sources only
/// consume listings from the corresponding original platform section.
pub(super) unsafe fn source_package(entry: *const Json, source: &CStr) -> bool {
    let Some(platform) = pspkg_platform(source) else {
        return true;
    };
    let id = unsafe { json::text(entry, c"id") }.to_bytes();
    if !id.starts_with(b"pspkg-")
        || id.starts_with(b"pspkg-arabic-")
        || unsafe { json::text(entry, c"category") } != platform
    {
        return false;
    }
    let description = unsafe { json::text(entry, c"description") }.to_bytes();
    if let Some(start) = find(description, b"\nSource: http://127.0.0.1:")
        && let Some(path) = fixture_path(&description[start + b"\nSource: ".len()..])
        && path
            .get(1..4)
            .is_some_and(|name| name.eq_ignore_ascii_case(platform.to_bytes()))
        && path.get(4) == Some(&b'/')
    {
        return true;
    }
    let section = if platform == c"PS5" {
        b"\nSource: https://pspkg.com/ps5/"
    } else {
        b"\nSource: https://pspkg.com/ps4/"
    };
    find(description, section).is_some()
}

struct Provider {
    domains: &'static [&'static [u8]],
    labels: &'static [&'static [u8]],
}

const PROVIDERS: &[Provider] = &[
    Provider {
        domains: &[b"akirabox.com", b"akirabox.to"],
        labels: &[b"akirabox com", b"akirabox to", b"akira box", b"akirabox"],
    },
    Provider {
        domains: &[b"vikingfile.com", b"vik1ngfile.site", b"vik1ngf1le.online"],
        labels: &[
            b"vikingfile com",
            b"vik1ngfile site",
            b"vik1ngf1le online",
            b"vikingfile",
            b"viking",
            b"viki",
        ],
    },
    Provider {
        domains: &[b"datanodes.to", b"datanodes.co"],
        labels: &[
            b"datanodes to",
            b"datanodes co",
            b"data nodes",
            b"datanodes",
            b"data",
        ],
    },
    Provider {
        domains: &[b"rootz.so"],
        labels: &[b"rootz so", b"rootz"],
    },
    Provider {
        domains: &[b"gofile.io"],
        labels: &[b"gofile io", b"gofile"],
    },
    Provider {
        domains: &[b"filekeeper.net"],
        labels: &[b"filekeeper net", b"file keeper", b"filekeeper", b"filek"],
    },
    Provider {
        domains: &[b"1fichier.com"],
        labels: &[b"1fichier com", b"1fichier"],
    },
    Provider {
        domains: &[b"archive.org"],
        labels: &[b"archive org", b"archive"],
    },
    Provider {
        domains: &[b"mediafire.com"],
        labels: &[b"mediafire com", b"mediafire"],
    },
    Provider {
        domains: &[b"buzzheavier.com"],
        labels: &[b"buzzheavier com", b"buzzheavier"],
    },
    Provider {
        domains: &[b"rapidgator.net"],
        labels: &[b"rapidgator net", b"rapidgator"],
    },
    Provider {
        domains: &[b"datavaults.co"],
        labels: &[b"datavaults co", b"datavaults", b"vault"],
    },
];

pub(super) fn provider_index(host: &[u8]) -> Option<usize> {
    PROVIDERS
        .iter()
        .position(|provider| provider.domains.contains(&host))
}

fn normalized_label(mut label: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(label.len());
    let mut space = false;
    while let Some((&byte, rest)) = label.split_first() {
        if let Some(mark) = ["·", "—", "–"]
            .iter()
            .find(|mark| label.starts_with(mark.as_bytes()))
        {
            label = &label[mark.len()..];
            space = true;
            continue;
        }
        label = rest;
        if byte.is_ascii() && !byte.is_ascii_alphanumeric() && byte != b'+' {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(b' ');
        }
        out.push(byte.to_ascii_lowercase());
        if out.len() >= 128 {
            return None;
        }
        space = false;
    }
    Some(out)
}

fn variant(label: &[u8], provider: usize) -> Option<Vec<u8>> {
    let mut normalized = normalized_label(label)?;
    for label in PROVIDERS[provider].labels {
        let mut cursor = 0;
        while let Some(relative) = find(&normalized[cursor..], label) {
            let start = cursor + relative;
            let end = start + label.len();
            cursor = end;
            if (start > 0 && normalized[start - 1] != b' ')
                || (end < normalized.len() && normalized[end] != b' ')
            {
                continue;
            }
            if end < normalized.len() {
                normalized.drain(start..end + 1);
            } else {
                normalized.truncate(start.saturating_sub(1));
            }
            return Some(normalized);
        }
    }
    None
}

fn row_provider(row: &Release) -> Option<usize> {
    let mut host = [0; 254];
    let release = row;
    if !unsafe { remote_link_host(release, host.as_mut_ptr(), host.len()) } {
        return None;
    }
    let host = unsafe { CStr::from_ptr(host.as_ptr()) }.to_bytes();
    if host == b"127.0.0.1" {
        let url = unsafe { CStr::from_ptr(provider_link_url(release)) }.to_bytes();
        let path = fixture_path(url)?.strip_prefix(b"/metadata/")?;
        let slash = path.iter().position(|&byte| byte == b'/')?;
        return provider_index(&path[..slash]);
    }
    provider_index(host)
}

struct Origin {
    package: usize,
    link: *const Json,
}

struct OptionRow {
    package: usize,
    index: usize,
    variant: Vec<u8>,
    provider: usize,
}

impl OptionRow {
    fn cmp_variant(&self, other: &Self, rows: &Table, bundled: bool) -> std::cmp::Ordering {
        let order = (&self.package, &self.variant).cmp(&(&other.package, &other.variant));
        if order.is_ne() || !bundled {
            return order;
        }
        let a = rows.row(self.index);
        let b = rows.row(other.index);
        text(&a.remote_version)
            .cmp(text(&b.remote_version))
            .then(a.display_size.cmp(&b.display_size))
    }
}

fn mirror_hash(identity: &[u8]) -> Vec<u8> {
    let mut hash = Vec::with_capacity(64);
    hex(Sha256::digest(identity), &mut hash);
    hash
}

fn file_mirror(row: &Release) -> Vec<u8> {
    let size = row.size.to_string();
    let identity = [
        b"file".as_slice(),
        text(&row.title_id).to_bytes(),
        text(&row.format).to_bytes(),
        text(&row.compression).to_bytes(),
        text(&row.sha256).to_bytes(),
        size.as_bytes(),
        text(&row.remote_version).to_bytes(),
        text(&row.remote_region).to_bytes(),
        text(&row.filename).to_bytes(),
    ]
    .join(&b'/');
    mirror_hash(&identity)
}

fn filename_hint(row: &Release) -> &CStr {
    if row.remote_filename_synthetic {
        c""
    } else {
        text(&row.remote_filename)
    }
}

fn package_mirror(rows: &Table, options: &[OptionRow]) -> Option<Vec<u8>> {
    let mut identity = b"package/".to_vec();
    let mut providers = 0u16;
    let mut size = 0;
    let mut last = None;
    let first = rows.row(options[0].index);
    for option in options {
        let row = rows.row(option.index);
        let provider = 1u16 << option.provider;
        if let Some(previous) = last {
            let previous = rows.row(previous);
            if previous.id() == row.id() {
                continue;
            }
            if text(&previous.compression) != text(&row.compression)
                || filename_hint(previous) != filename_hint(row)
            {
                return None;
            }
        }
        if providers & provider != 0
            || text(&row.format) != text(&first.format)
            || text(&row.remote_version) != text(&first.remote_version)
            || text(&row.remote_region) != text(&first.remote_region)
            || text(&row.remote_edition) != text(&first.remote_edition)
            || (size != 0 && row.display_size != 0 && row.display_size != size)
        {
            return None;
        }
        if row.display_size != 0 {
            size = row.display_size;
        }
        providers |= provider;
        identity.extend_from_slice(row.id().to_bytes());
        identity.push(b'/');
        last = Some(option.index);
    }
    (providers.count_ones() > 1).then(|| mirror_hash(&identity))
}

fn identify_mirrors(rows: &mut Table, origins: &[Origin], bundled: bool) {
    let mut options = Vec::new();
    for (index, origin) in origins.iter().enumerate() {
        let row = rows.row(index);
        if row.sha256[0] != 0 {
            let key = file_mirror(row);
            rows.set_mirror(index, &key);
            continue;
        }
        let label = text(&row.remote_label).to_bytes();
        let part = unsafe { !field(origin.link, c"part".as_ptr()).is_null() };
        let checksum = unsafe { json::text(origin.link, c"checksum") };
        let sha = unsafe { json::text(origin.link, c"sha256") };
        if !row.pending()
            || part
            || !checksum.is_empty()
            || !sha.is_empty()
            || token(label, b"part")
            || (bundled && (row.remote_version[0] == 0 || row.display_size == 0))
        {
            continue;
        }
        if let Some(provider) = row_provider(row)
            && let Some(variant) = variant(label, provider)
        {
            options.push(OptionRow {
                package: origin.package,
                index,
                variant,
                provider,
            });
        }
    }
    options.sort_unstable_by(|a, b| {
        a.cmp_variant(b, rows, bundled)
            .then_with(|| rows.row(a.index).id().cmp(rows.row(b.index).id()))
            .then(a.index.cmp(&b.index))
    });
    let not_same =
        |a: &OptionRow, b: &OptionRow, rows: &Table| a.cmp_variant(b, rows, bundled).is_ne();
    let mut start = 0;
    while start < options.len() {
        let end = (start + 1..options.len())
            .find(|&index| not_same(&options[start], &options[index], rows))
            .unwrap_or(options.len());
        let group = &options[start..end];
        if group.len() > 1
            && let Some(hash) = package_mirror(rows, group)
        {
            for option in group {
                rows.set_mirror(option.index, &hash);
            }
        }
        start = end;
    }
}

fn retained(
    keys: impl Iterator<Item = impl AsRef<[u8]>>,
    limit: usize,
    reserve: usize,
) -> Vec<bool> {
    let mut groups = HashMap::new();
    let mut alternates = Vec::new();
    let mut keep = Vec::new();
    let mut visible = 0;
    for (index, key) in keys.enumerate() {
        let key = key.as_ref();
        let (first, rank) = if key.is_empty() {
            (index, 0)
        } else {
            let (first, next) = groups.entry(key.to_vec()).or_insert((index, 0));
            let rank = *next;
            *next += 1;
            (*first, rank)
        };
        let select = rank == 0 && visible < limit;
        visible += usize::from(select);
        if rank > 0 && keep[first] {
            alternates.push((rank, index));
        }
        keep.push(select);
    }
    alternates.sort_unstable();
    for (_, index) in alternates.into_iter().take(reserve) {
        keep[index] = true;
    }
    keep
}

fn retain(rows: &mut Table) {
    if rows.len <= VISIBLE_LIMIT {
        return;
    }
    let keys = (0..rows.len).map(|index| text(&rows.row(index).mirror_key).to_bytes());
    let selected = retained(keys, VISIBLE_LIMIT, MIRROR_RESERVE);
    let mut kept = 0;
    for (i, keep) in selected.into_iter().enumerate() {
        if keep {
            rows.copy(i, kept);
            kept += 1;
        }
    }
    rows.len = kept;
}

struct Package {
    ordinal: usize,
    entry: *const Json,
    first: *const Json,
    next: *const Json,
}

fn parse_catalog(
    root: *const Json,
    source: &CStr,
    title: Option<&CStr>,
) -> Result<(Table, usize), ()> {
    let packages = unsafe { field(root, c"packages".as_ptr()) };
    if unsafe { json::cJSON_IsArray(packages) } == 0 {
        return Err(());
    }
    let pspkg = pspkg_platform(source).is_some();
    let limit = if title.is_some() {
        TITLE_LIMIT
    } else if pspkg {
        PSPKG_LIMIT
    } else {
        SCAN_LIMIT
    };
    let mut rows = Table::new();
    let mut candidate = Release::empty();
    let mut best = Release::empty();
    let map = |entry, link, candidate: &mut Release| unsafe {
        map_link(candidate, Object::new(entry), Object::new(link), source)
    };
    let mut skipped = 0;
    let mut remaining = Vec::new();
    let mut origins = Vec::new();
    let mut titles = HashSet::new();
    for (ordinal, entry) in unsafe { json::children(packages) }.enumerate() {
        if !unsafe { source_package(entry, source) }
            || title.is_some_and(|id| unsafe { json::text(entry, c"titleId") != id })
        {
            continue;
        }
        let links = unsafe { field(entry, c"downloadLinks".as_ptr()) };
        if rows.len == limit || unsafe { json::cJSON_IsArray(links) } == 0 {
            skipped += 1;
            continue;
        }
        let mut first = ptr::null();
        let mut best_rank = None;
        let mut unsupported = false;
        for link in unsafe { json::children(links) } {
            if let Err(error) = map(entry, link, &mut candidate) {
                unsupported |= error as c_int > 0;
                continue;
            }
            let rank = candidate.rank();
            if best_rank.is_none_or(|previous| rank > previous) {
                best_rank = Some(rank);
                first = link;
                best = candidate;
            }
            if rank == 2 {
                break;
            }
        }
        if first.is_null() {
            skipped += usize::from(!unsupported);
            continue;
        }
        if titles.insert(text(&best.title_id).to_bytes().to_vec()) {
            rows.push(&best)?;
            origins.push(Origin {
                package: ordinal,
                link: first,
            });
        } else {
            first = ptr::null();
        }
        remaining.push(Package {
            ordinal,
            entry,
            first,
            next: unsafe { (*links).child },
        });
    }

    // Retain round-robin order so a large release cannot crowd out other titles.
    while rows.len < limit {
        let mut more = false;
        for package in &mut remaining {
            while let Some(link) = unsafe { package.next.as_ref() } {
                let address = package.next;
                package.next = link.next;
                if address == package.first || map(package.entry, address, &mut candidate).is_err()
                {
                    continue;
                }
                rows.push(&candidate)?;
                origins.push(Origin {
                    package: package.ordinal,
                    link: address,
                });
                break;
            }
            more |= !package.next.is_null();
            if rows.len == limit {
                break;
            }
        }
        if !more {
            break;
        }
    }

    identify_mirrors(&mut rows, &origins, source == c"padrino");
    if title.is_none() && !pspkg {
        retain(&mut rows);
    }
    rows.sort_and_deduplicate();
    Ok((rows, skipped))
}

/// Keeps outputs empty when the feed cannot be decoded. The input has a NUL
/// terminator just past its reported length, as required by the catalog API.
unsafe fn parse(
    body: *const c_char,
    length: usize,
    source: *const c_char,
    title: *const c_char,
    releases: *mut *mut c_void,
    count: *mut usize,
    skipped: *mut usize,
) -> c_int {
    unsafe {
        releases.write(ptr::null_mut());
        count.write(0);
        skipped.write(0);
    }
    let Some(c_length) = length.checked_add(1) else {
        return -1;
    };
    if length > isize::MAX as usize
        || unsafe { std::slice::from_raw_parts(body.cast::<u8>(), length) }.contains(&0)
    {
        return -1;
    }
    let root =
        Document(unsafe { json::cJSON_ParseWithLengthOpts(body, c_length, ptr::null_mut(), 1) });
    let source = unsafe { CStr::from_ptr(source) };
    let title = (!title.is_null()).then(|| unsafe { CStr::from_ptr(title) });
    let Ok((rows, omitted)) = parse_catalog(root.0, source, title) else {
        return -1;
    };
    unsafe {
        count.write(rows.len);
        releases.write(rows.into_raw());
        skipped.write(omitted);
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_catalog_parse(
    body: *const c_char,
    length: usize,
    source: *const c_char,
    releases: *mut *mut c_void,
    count: *mut usize,
    skipped: *mut usize,
) -> c_int {
    unsafe { parse(body, length, source, ptr::null(), releases, count, skipped) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_catalog_title(
    body: *const c_char,
    length: usize,
    source: *const c_char,
    title: *const c_char,
    releases: *mut *mut c_void,
    count: *mut usize,
) -> c_int {
    unsafe { parse(body, length, source, title, releases, count, &mut 0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_reserve_one_mirror_per_group_and_drop_only_the_failed_provider() {
        // mirror reserve prefers a first alternate per visible group
        {
            let keys = ["a", "a", "a", "b", "b", "", "c", "c"];
            assert_eq!(
                retained(keys.into_iter(), 2, 2),
                [true, true, false, true, true, false, false, false]
            );
        }
        // only the matching provider is removed from variant
        {
            let provider = provider_index(b"datanodes.to").unwrap();
            assert_eq!(
                variant("Datanodes.to — Deluxe + DLC".as_bytes(), provider),
                Some(b"deluxe + dlc".to_vec())
            );
            assert_eq!(
                variant(b"Deluxe Data Nodes", provider),
                Some(b"deluxe".to_vec())
            );
            assert_eq!(variant(b"Deluxe Rootz", provider), None);
        }
    }
}
