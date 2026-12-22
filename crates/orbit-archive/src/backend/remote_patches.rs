//! Fixed-origin PlayStation patch metadata and artwork lookup.
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_void},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
    time::{Duration, Instant},
};

use crate::{
    pspkg::{PspkgLink, compare_versions, patch_matches, title_id_offset, version},
    title_id::Platform,
};

use super::{
    extract::copy_text,
    http_response::Request,
    json,
    private_state::Secret,
    release::{Release, set, text},
    remote_fetch::OwnedResponse,
    remote_file::write_bytes,
    remote_html::{Html, Tag},
};

const CHOICE_LIMIT: usize = 256;

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
    fn curl_easy_escape(
        curl: *mut c_void,
        value: *const c_char,
        length: std::ffi::c_int,
    ) -> *mut c_char;
    fn curl_free(ptr: *mut c_void);
    fn OPENSSL_cleanse(ptr: *mut c_void, len: usize);
}

#[derive(Clone, Copy)]
struct Service {
    ps5: bool,
}

impl Service {
    fn prefix(self) -> &'static [u8] {
        if self.ps5 { b"PPSA" } else { b"CUSA" }
    }

    fn domain(self) -> &'static [u8] {
        if self.ps5 {
            b"prosperopatches.com"
        } else {
            b"orbispatches.com"
        }
    }

    fn origin(self) -> Option<Cow<'static, CStr>> {
        if !unsafe { orbit_backend_test_mode() } {
            return Some(Cow::Borrowed(if self.ps5 {
                c"https://prosperopatches.com"
            } else {
                c"https://orbispatches.com"
            }));
        }
        let env = if self.ps5 {
            "ORBIT_TEST_PROSPEROPATCHES_URL"
        } else {
            "ORBIT_TEST_ORBISPATCHES_URL"
        };
        let url = std::env::var_os(env)?;
        let bytes = url.as_encoded_bytes();
        if !bytes.starts_with(b"http://127.0.0.1:") {
            return None;
        }
        Some(Cow::Owned(CString::new(bytes).ok()?))
    }

    fn title_id(self, id: &[u8]) -> bool {
        let expected = if self.ps5 {
            Platform::Ps5
        } else {
            Platform::Ps4
        };
        Platform::from_title_id(id) == Some(expected)
    }

    fn search(self, term: &CStr, cancel: Option<&AtomicBool>) -> Option<Request> {
        let origin = self.origin()?;
        if term.is_empty() {
            return None;
        }
        let escaped = unsafe { curl_easy_escape(ptr::null_mut(), term.as_ptr(), 0) };
        if escaped.is_null() {
            return None;
        }
        let address = bounded_address(
            &[
                origin.to_bytes(),
                b"/api/internal/search?term=",
                unsafe { CStr::from_ptr(escaped) }.to_bytes(),
            ],
            768,
        );
        unsafe { curl_free(escaped.cast()) };
        patch_json(&address?, None, None, cancel)
    }

    fn search_title(self, id: &CStr, cancel: Option<&AtomicBool>, title: &mut Title) {
        let Some(reply) = self.search(id, cancel) else {
            return;
        };
        let found = unsafe { json::children(reply.field(c"results")) }
            .find(|&entry| unsafe { json::text(entry, c"titleid") } == id);
        let Some(found) = found else {
            return;
        };
        let name = unsafe { json::text(found, c"name") };
        if name.count_bytes() < title.name.len() {
            set(&mut title.name, name.to_bytes());
        }
        let region: &[u8] = match unsafe { json::text(found, c"region") }.to_bytes() {
            b"US" => b"USA",
            b"EU" => b"EUR",
            b"JP" => b"JPN",
            b"AS" => b"ASIA",
            region => region,
        };
        if (2..5).contains(&region.len()) && region.iter().all(u8::is_ascii_uppercase) {
            set(&mut title.region, region);
        }
    }

    fn title(
        self,
        id: &CStr,
        cancel: Option<&AtomicBool>,
        mut title: Option<&mut Title>,
        deadline: Option<Instant>,
    ) -> Option<Versions> {
        let stopped = || {
            cancel.is_some_and(|flag| flag.load(AtomicOrdering::Relaxed))
                || deadline.is_some_and(|end| Instant::now() >= end)
        };
        if stopped() {
            return None;
        }
        let origin = self.origin()?;
        let cached = PATCHES.lock().ok().and_then(|mut cache| {
            cached_patches(&mut cache, &origin, self.ps5, id, Instant::now())
        });
        if let Some((saved, versions)) = cached {
            if let Some(title) = title {
                *title = saved;
            }
            return Some(versions);
        }
        let url = bounded_address(&[origin.to_bytes(), b"/", id.to_bytes()], 256)?;
        if let Some(title) = &mut title {
            self.search_title(id, cancel, title);
            if stopped() {
                return None;
            }
        }
        let page = OwnedResponse::patch(&url, cancel, true, None, None);
        let body = page.body().filter(|_| {
            page.ok && !page.truncated() && text(&page.response().url) == url.as_c_str()
        })?;
        let key = page_key(body, id, self, title.as_deref_mut())?;
        if stopped() {
            return None;
        }
        let api = bounded_address(&[origin.to_bytes(), b"/api/internal/loadpatches"], 256)?;
        let mut form = Secret::<128>::EMPTY;
        let mut value = [
            b"{\"titleid\":\"".as_slice(),
            id.to_bytes(),
            b"\",\"key\":\"",
            key.text().to_bytes(),
            b"\"}",
        ]
        .concat();
        form.replace(&value);
        unsafe { OPENSSL_cleanse(value.as_mut_ptr().cast(), value.len()) };
        let reply = patch_json(&api, Some(form.text()), Some(&url), cancel)?;
        if stopped()
            || reply.text(c"titleid") != id
            || unsafe { json::cJSON_IsArray(reply.field(c"patches")) } == 0
        {
            return None;
        }
        let versions = validated_versions(
            self.ps5,
            unsafe { json::children(reply.field(c"patches")) }
                .map(|entry| unsafe { json::text(entry, self.version_key()) }),
        );
        // Only enrichment resolves name and region. A version-only miss
        // must neither hide these fields nor prevent a subsequent refetch.
        if let Some(title) = title
            && let Ok(mut cache) = PATCHES.lock()
        {
            remember_patches(
                &mut cache,
                PatchEntry {
                    origin: origin.into_owned(),
                    ps5: self.ps5,
                    id: id.to_owned(),
                    title: *title,
                    versions: Arc::clone(&versions),
                    checked: Instant::now(),
                },
            );
        }
        Some(versions)
    }

    fn version_key(self) -> &'static CStr {
        if self.ps5 { c"content_ver" } else { c"version" }
    }
}

#[derive(Clone, Copy)]
struct Title {
    name: [c_char; 128],
    region: [c_char; 5],
}

impl Title {
    const EMPTY: Self = Self {
        name: [0; 128],
        region: [0; 5],
    };
}

// Patch components are at most three digits each. Retain only validated
// public fields, never the HTML, the form key or an upstream response.
type PatchVersion = [c_char; 12];
type Versions = Arc<[PatchVersion]>;
const PATCH_TTL: Duration = Duration::from_secs(30);
const PATCH_TITLES: usize = 64;
const PATCH_ROWS: usize = 256;

struct PatchEntry {
    origin: CString,
    ps5: bool,
    id: CString,
    title: Title,
    versions: Versions,
    checked: Instant,
}

static PATCHES: Mutex<VecDeque<PatchEntry>> = Mutex::new(VecDeque::new());

fn cached_patches(
    cache: &mut VecDeque<PatchEntry>,
    origin: &CStr,
    ps5: bool,
    id: &CStr,
    now: Instant,
) -> Option<(Title, Versions)> {
    cache.retain(|row| now.saturating_duration_since(row.checked) < PATCH_TTL);
    cache
        .iter()
        .find(|row| row.ps5 == ps5 && row.id.as_c_str() == id && row.origin.as_c_str() == origin)
        .map(|row| (row.title, Arc::clone(&row.versions)))
}

fn remember_patches(cache: &mut VecDeque<PatchEntry>, entry: PatchEntry) {
    if entry.versions.is_empty() || entry.versions.len() > PATCH_ROWS {
        return;
    }
    cache.retain(|old| old.ps5 != entry.ps5 || old.id != entry.id || old.origin != entry.origin);
    if cache.len() == PATCH_TITLES {
        cache.pop_front();
    }
    cache.push_back(entry);
}

fn validated_versions<'a>(ps5: bool, raw: impl Iterator<Item = &'a CStr>) -> Versions {
    raw.filter_map(|value| {
        let bytes = value.to_bytes();
        if !patch_matches(bytes, bytes, ps5) {
            return None;
        }
        let mut version = [0; 12];
        set(&mut version, bytes);
        Some(version)
    })
    .collect()
}

fn bounded_address(parts: &[&[u8]], cap: usize) -> Option<CString> {
    let bytes = parts.concat();
    if bytes.len() >= cap {
        return None;
    }
    CString::new(bytes).ok()
}

fn parse_json(body: &CStr) -> Request {
    let raw = unsafe {
        json::cJSON_ParseWithLengthOpts(
            body.as_ptr(),
            body.to_bytes_with_nul().len(),
            ptr::null_mut(),
            1,
        )
    };
    Request(raw)
}

fn patch_json(
    url: &CStr,
    post: Option<&CStr>,
    referer: Option<&CStr>,
    cancel: Option<&AtomicBool>,
) -> Option<Request> {
    let response = OwnedResponse::patch(url, cancel, false, post, referer);
    if !response.ok
        || !response.json()
        || response.truncated()
        || text(&response.response().url) != url
    {
        return None;
    }
    let reply = parse_json(response.body()?);
    (unsafe { json::cJSON_IsTrue(reply.field(c"success")) } != 0).then_some(reply)
}

fn matching_key(tag: &Tag<'_>, id: &CStr, service: Service) -> Option<Secret<65>> {
    if !tag.is(b"div") || text(&tag.attribute::<16>(c"id")) != c"dynpatch" {
        return None;
    }
    let mut found = Secret::<65>::EMPTY;
    if service.ps5 {
        if text(&tag.attribute::<10>(c"data-titleid")) != id {
            return None;
        }
        let mut key = tag.attribute::<65>(c"data-key");
        found.replace(text(&key).to_bytes());
        unsafe { OPENSSL_cleanse(key.as_mut_ptr().cast(), key.len()) };
    } else {
        let mut params = tag.attribute::<128>(c"data-loadparams");
        for byte in &mut params {
            if *byte == b'\'' as c_char {
                *byte = b'"' as c_char;
            }
        }
        let mut parsed = parse_json(text(&params));
        unsafe { OPENSSL_cleanse(params.as_mut_ptr().cast(), params.len()) };
        let value = parsed.text(c"key");
        if parsed.text(c"titleid") == id && value.count_bytes() == 64 {
            found.replace(value.to_bytes());
        }
        parsed.scrub(c"key");
    }
    let key = found.text().to_bytes();
    (key.len() == 64 && key.iter().all(u8::is_ascii_hexdigit)).then_some(found)
}

fn page_key(
    body: &CStr,
    id: &CStr,
    service: Service,
    mut title: Option<&mut Title>,
) -> Option<Secret<65>> {
    let page = Html(body);
    let mut cursor = 0;
    while let Some(tag) = page.next(&mut cursor) {
        if let Some(title) = &mut title
            && title.name[0] == 0
            && tag.is(b"title")
        {
            let raw = tag.body::<256>();
            let raw = text(&raw).to_bytes();
            if let Some(name) = raw
                .strip_prefix(id.to_bytes())
                .and_then(|raw| raw.strip_prefix(b": "))
            {
                let suffix = b" | ORBISPatches.com";
                let end = (!service.ps5)
                    .then(|| name.windows(suffix.len()).position(|text| text == suffix))
                    .flatten()
                    .unwrap_or(name.len());
                if end < title.name.len() {
                    set(&mut title.name, &name[..end]);
                }
            }
        }
        if let Some(key) = matching_key(&tag, id, service) {
            return Some(key);
        }
    }
    None
}

fn matching_icon<'a>(icon: &'a CStr, id: &CStr, service: Service) -> Option<&'a [u8]> {
    let host = [
        b"https://cdn.".as_slice(),
        service.domain(),
        b"/titles/",
        id.to_bytes(),
        b"_",
    ]
    .concat();
    let icon = icon.to_bytes();
    let path = icon.strip_prefix(host.as_slice())?;
    let (key, rest) = path.split_at_checked(64)?;
    (key.iter().all(u8::is_ascii_hexdigit) && rest == b"/icon0.webp").then_some(icon)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_patch_artwork_term(release: *const Release) -> *const c_char {
    let Some(release) = (unsafe { release.as_ref() }) else {
        return c"".as_ptr();
    };
    let service = Service {
        ps5: text(&release.platform) == c"ps5",
    };
    if service.title_id(text(&release.title_id).to_bytes()) {
        release.title_id.as_ptr()
    } else if matches!(
        text(&release.remote_catalog_id).to_bytes(),
        b"pspkg-ps5" | b"pspkg-ps4"
    ) {
        release.title.as_ptr()
    } else {
        c"".as_ptr()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_patch_icon(
    term: *const c_char,
    ps5: bool,
    out: *mut c_char,
    cap: usize,
) -> bool {
    let term = unsafe { CStr::from_ptr(term) };
    let service = Service { ps5 };
    let by_id = service.title_id(term.to_bytes());
    let Some(reply) = service.search(term, None) else {
        return false;
    };
    for result in unsafe { json::children(reply.field(c"results")) } {
        let id = unsafe { json::text(result, c"titleid") };
        if !service.title_id(id.to_bytes()) {
            continue;
        }
        let title = unsafe { json::text(result, c"name") };
        if (by_id && term != id)
            || (!by_id && !term.to_bytes().eq_ignore_ascii_case(title.to_bytes()))
        {
            continue;
        }
        let icon = unsafe { json::text(result, c"icon") };
        if let Some(url) = matching_icon(icon, id, service)
            && unsafe { write_bytes(out, cap, url) }
        {
            return true;
        }
    }
    false
}

fn latest_version(versions: &[PatchVersion]) -> Option<&CStr> {
    versions
        .iter()
        .map(|value| text(value))
        .reduce(|best, candidate| {
            if compare_versions(candidate.to_bytes(), best.to_bytes()) == Ordering::Greater {
                candidate
            } else {
                best
            }
        })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_patch_latest_version(
    id: *const c_char,
    ps5: bool,
    output: *mut c_char,
) -> bool {
    let id = unsafe { CStr::from_ptr(id) };
    let service = Service { ps5 };
    unsafe { output.write(0) };
    if !service.title_id(id.to_bytes()) {
        return false;
    }
    let Some(versions) = service.title(id, None, None, None) else {
        return false;
    };
    let Some(best) = latest_version(&versions) else {
        return false;
    };
    unsafe { copy_text(output, 32, best.to_bytes()) };
    true
}

fn embedded_id(value: &[u8]) -> Option<&[u8]> {
    title_id_offset(value).map(|at| &value[at..at + 9])
}

fn choice_id(link: &PspkgLink, service: Service) -> Option<[c_char; 10]> {
    let explicit = text(&link.title_id).to_bytes();
    let filename = embedded_id(text(&link.filename).to_bytes());
    let label = embedded_id(text(&link.label).to_bytes());
    let id = if !explicit.is_empty() {
        explicit
    } else {
        filename.or(label)?
    };
    let title = id.get(..9)?;
    if !title[..4].eq_ignore_ascii_case(service.prefix())
        || !title[4..].iter().all(u8::is_ascii_digit)
        || id.get(9).is_some_and(u8::is_ascii_digit)
        || filename
            .into_iter()
            .chain(label)
            .any(|other| !title.eq_ignore_ascii_case(other))
    {
        return None;
    }
    let mut answer = [0; 10];
    set(&mut answer, &[service.prefix(), &title[4..]].concat());
    Some(answer)
}

fn matching_version<'a>(
    link: &PspkgLink,
    versions: &'a [PatchVersion],
    service: Service,
) -> Option<&'a CStr> {
    if text(&link.content_kind) == c"addon" {
        return None;
    }
    let version = version(
        text(&link.edition).to_bytes(),
        text(&link.filename).to_bytes(),
        true,
        link.version.len(),
    )?;
    let mut matched = None;
    for row in versions {
        let candidate = text(row);
        if patch_matches(version.as_bytes(), candidate.to_bytes(), service.ps5) {
            if matched.is_some_and(|old| old != candidate) {
                return None;
            }
            matched = Some(candidate);
        }
    }
    matched
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_patch_metadata(
    links: *mut PspkgLink,
    length: usize,
    ps5: bool,
    cancel: Option<&AtomicBool>,
) {
    if length == 0 || length > CHOICE_LIMIT || links.is_null() {
        return;
    }
    let links = unsafe { std::slice::from_raw_parts_mut(links, length) };
    let service = Service { ps5 };
    let mut ids: Vec<_> = links
        .iter_mut()
        .map(|link| {
            link.game_name[0] = 0;
            link.patch_version[0] = 0;
            link.patch_title_id[0] = 0;
            link.patch_region[0] = 0;
            choice_id(link, service)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(12);
    for index in 0..length {
        let Some(id) = ids[index] else {
            continue;
        };
        if cancel.is_some_and(|cancel| cancel.load(AtomicOrdering::Relaxed))
            || Instant::now() >= deadline
        {
            break;
        }
        let mut title = Title::EMPTY;
        let reply = service.title(text(&id), cancel, Some(&mut title), Some(deadline));
        for (link, other) in links[index..].iter_mut().zip(ids[index..].iter_mut()) {
            if *other != Some(id) {
                continue;
            }
            *other = None;
            link.game_name = title.name;
            link.patch_region = title.region;
            link.patch_title_id = id;
            if let Some(found) = reply
                .as_ref()
                .and_then(|reply| matching_version(link, reply, service))
            {
                set(&mut link.patch_version, found.to_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_rows_preserve_selected_and_latest_versions_until_expiry() {
        let mut cache = VecDeque::new();
        let now = Instant::now();
        let origin = c"http://127.0.0.1:1234";
        let id = c"PPSA01234";
        let mut title = Title::EMPTY;
        set(&mut title.name, b"Example");
        set(&mut title.region, b"EUR");
        let row = |versions| PatchEntry {
            origin: origin.to_owned(),
            ps5: true,
            id: id.to_owned(),
            title,
            versions,
            checked: now,
        };
        remember_patches(
            &mut cache,
            row(validated_versions(true, [c"invalid"].into_iter())),
        );
        assert!(cached_patches(&mut cache, origin, true, id, now).is_none());
        let versions = validated_versions(true, [c"02.120.000", c"2.130.0", c"9.bad"].into_iter());
        remember_patches(&mut cache, row(versions));
        let (saved, rows) = cached_patches(&mut cache, origin, true, id, now).unwrap();
        assert_eq!(text(&saved.name), c"Example");
        assert_eq!(text(&saved.region), c"EUR");
        // PspkgLink contains only fixed byte arrays, integer and boolean fields.
        let mut link: PspkgLink = unsafe { std::mem::zeroed() };
        set(&mut link.edition, b"Game v2.12 EUR PKG");
        assert_eq!(
            matching_version(&link, &rows, Service { ps5: true }),
            Some(c"02.120.000")
        );
        assert_eq!(latest_version(&rows), Some(c"2.130.0"));
        assert!(cached_patches(&mut cache, origin, false, id, now).is_none());
        assert!(cached_patches(&mut cache, origin, true, c"PPSA01235", now).is_none());
        assert!(cached_patches(&mut cache, c"http://127.0.0.1:4321", true, id, now).is_none());
        assert!(cached_patches(&mut cache, origin, true, id, now + PATCH_TTL).is_none());
    }
}
