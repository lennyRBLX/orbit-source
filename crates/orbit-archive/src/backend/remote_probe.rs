//! Provider metadata and verified file identity, over the bounded provider transport.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void},
    ptr,
    sync::{Arc, Condvar, Mutex, PoisonError, atomic::AtomicBool},
    time::{Duration, Instant},
};

use super::{
    extract::copy_text,
    http_response::Request as JsonDocument,
    json,
    release::{Release, set, text},
    remote_fetch::{OwnedResponse, ProbeOptions as Request, Response},
    remote_file::{set_direct_file, set_file_format},
    remote_handoff::{orbit_remote_rootz_metadata, rootz_download},
    remote_html::{
        Html, filename as html_filename, page_link, page_metadata, safe_name, size_value,
    },
    remote_metadata::{FileMetadata, Status},
    remote_saved::{filename_matches, provider_link_url, remote_metadata_option},
    remote_status::{archive_login, challenge, interactive, missing},
    remote_url::{browser_provider, filename, remote_archive_url},
    transfer_validation::{Sample, sample_suffix, valid_file},
};

const MISSING: c_int = -2;
const TIMED_OUT: c_uint = 28; // CURLE_OPERATION_TIMEDOUT
const REDIRECT_LIMIT: c_uint = 47; // CURLE_TOO_MANY_REDIRECTS
const MIN_SAMPLE: i64 = 8;
const MAX_FILE_SIZE: i64 = 9_007_199_254_740_991;
const CACHE_TTL: Duration = Duration::from_secs(30);
const CACHE_CAP: usize = 8;

const REMOVED: &CStr = /* i18n */
    c"The source no longer has this file. Choose another download option if there is one.";
const BAD_DIRECT: &CStr = /* i18n */ c"This URL did not return a downloadable PKG, FPKG, ZIP, 7z or RAR with a filename and size.";
const UNSUPPORTED: &CStr = /* i18n */ c"This option uses an unsupported download format.";
/// The provider's file server refuses this console's address for a while.
pub(super) const BANNED: c_int = -3;
pub(super) const BANNED_TEXT: &CStr = /* i18n */
    c"The provider has temporarily banned this connection's IP address. Trying another download option.";
const UNVERIFIED: &CStr = /* i18n */
    c"The provider did not return a verifiable PKG, FPKG, RAR or ZIP.";

struct FileProof {
    effective_url: *const c_char,
    name: *const c_char,
    sample: *const Sample,
    used: usize,
    size: i64,
    direct: bool,
    page: bool,
}

#[repr(C)]
struct Info {
    file: FileProof,
    host: *const c_char,
    status: c_long,
    code: c_uint,
    ok: bool,
    has_body: bool,
    truncated: bool,
    error_page: bool,
    redirect_rejected: bool,
    challenge: bool,
    archive_login: bool,
    missing: bool,
    interactive: bool,
}

#[repr(C)]
pub(super) struct PageLink {
    pub(super) url: [c_char; 2048],
    pub(super) filename: [c_char; 160],
    pub(super) pinned: bool,
    pub(super) recognized: bool,
}

impl PageLink {
    pub(super) const EMPTY: Self = Self {
        url: [0; 2048],
        filename: [0; 160],
        pinned: false,
        recognized: false,
    };
}

unsafe extern "C" {
    fn provider_browser_source(provider: *const c_char) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn archive_account_refusal(url: *const c_char, error: *mut c_char, capacity: usize);
    fn provider_disposition_name(url: *const c_char, name: *mut c_char, capacity: usize) -> bool;
    fn archive_account_signed_in() -> bool;
}

struct Probe<'cancel>(OwnedResponse<'cancel>);

// Collection is synchronous. A completed probe exposes only immutable memory
// until its last owner returns the captured body to the allocator.
unsafe impl Send for Probe<'_> {}
unsafe impl Sync for Probe<'_> {}

impl<'cancel> Probe<'cancel> {
    fn fetch(url: &CStr, options: Request, cancel: Option<&'cancel AtomicBool>) -> Self {
        Self(OwnedResponse::probe(url, cancel, options))
    }

    fn info(&self, metadata: bool) -> Info {
        let response = self.0.response();
        Info {
            file: FileProof::from_response(response),
            host: response.effective_host.as_ptr(),
            status: response.status,
            code: response.code,
            ok: self.0.ok,
            has_body: response.body().is_some(),
            truncated: response.capture.truncated,
            error_page: response.capture.error_page,
            redirect_rejected: response.capture.redirect_rejected,
            challenge: metadata && challenge(response),
            archive_login: metadata && archive_login(response),
            missing: missing(response),
            interactive: metadata && interactive(response),
        }
    }

    fn body(&self) -> Option<&CStr> {
        self.0.body()
    }

    fn filename(&self, release: &Release, name: &mut [c_char]) -> bool {
        let Some(body) = self.body() else {
            return false;
        };
        let url = text(&self.0.response().url);
        if let Some((filename, _)) = html_filename(
            &Html(body),
            release,
            browser_provider(url.to_bytes()) == c"datavaults",
        ) {
            set(name, filename.to_bytes());
            true
        } else {
            false
        }
    }

    fn rootz(&self, release: &Release, metadata: &mut FileMetadata) {
        let response = self.0.response();
        if let Some(body) = self.body() {
            unsafe {
                orbit_remote_rootz_metadata(
                    body.as_ptr(),
                    response.url.as_ptr(),
                    response.cancel,
                    release,
                    metadata,
                )
            };
        }
    }
}

enum Cached<T> {
    Loading,
    Ready { expires: Instant, probe: Arc<T> },
}

struct CacheEntry<T> {
    url: CString,
    range: bool,
    response: Cached<T>,
}

struct ResponseCache<T> {
    entries: Mutex<[Option<CacheEntry<T>>; CACHE_CAP]>,
    changed: Condvar,
}

static CACHE: ResponseCache<Probe<'static>> = ResponseCache::new();

pub(super) fn expire_metadata(now: Option<Instant>) -> Option<Instant> {
    CACHE.expire(now)
}

fn cached_metadata(url: &CStr, range: bool) -> Option<Arc<Probe<'static>>> {
    CACHE.get(url, range, || {
        Probe::fetch(url, Request::metadata(range), None)
    })
}

impl<T> ResponseCache<T> {
    const fn new() -> Self {
        Self {
            entries: Mutex::new([const { None }; CACHE_CAP]),
            changed: Condvar::new(),
        }
    }

    /// Retire only completed responses. Readers may still hold their own Arc.
    /// A missing deadline flushes all ready entries at shutdown.
    fn expire(&self, now: Option<Instant>) -> Option<Instant> {
        let mut retired = [const { None }; CACHE_CAP];
        let mut next = None;
        let mut cache = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        for (entry, old) in cache.iter_mut().zip(&mut retired) {
            if let Some(CacheEntry {
                response: Cached::Ready { expires, .. },
                ..
            }) = entry
            {
                if now.is_none_or(|now| *expires <= now) {
                    *old = entry.take();
                } else {
                    next = Some(next.map_or(*expires, |time: Instant| time.min(*expires)));
                }
            }
        }
        drop(cache);
        drop(retired);
        next
    }

    fn get(&self, url: &CStr, range: bool, fetch: impl FnOnce() -> T) -> Option<Arc<T>> {
        if url.count_bytes() >= 2048 {
            return None;
        }
        let mut cache = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = loop {
            let now = Instant::now();
            let hit = cache.iter().flatten().find_map(|entry| {
                if entry.range != range || entry.url.as_c_str() != url {
                    return None;
                }
                match &entry.response {
                    Cached::Ready { expires, .. } if *expires <= now => None,
                    response => Some(response),
                }
            });
            match hit {
                Some(Cached::Loading) => {
                    cache = self
                        .changed
                        .wait(cache)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Some(Cached::Ready { probe, .. }) => return Some(probe.clone()),
                None => {
                    break cache
                        .iter()
                        .enumerate()
                        .filter_map(|(index, entry)| match entry {
                            None => Some((None, index)),
                            Some(CacheEntry {
                                response: Cached::Ready { expires, .. },
                                ..
                            }) => Some((Some(*expires), index)),
                            Some(_) => None,
                        })
                        .min()
                        .map(|(_, index)| index);
                }
            }
        };
        let retired = slot.and_then(|slot| {
            cache[slot].replace(CacheEntry {
                url: url.to_owned(),
                range,
                response: Cached::Loading,
            })
        });
        drop(cache);
        drop(retired);

        let probe = Arc::new(fetch());
        if let Some(slot) = slot {
            let mut cache = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let first = !cache
                .iter()
                .flatten()
                .any(|entry| matches!(entry.response, Cached::Ready { .. }));
            // Loading slots are reserved and cannot be evicted.
            cache[slot]
                .as_mut()
                .expect("loading provider response")
                .response = Cached::Ready {
                expires: Instant::now() + CACHE_TTL,
                probe: probe.clone(),
            };
            self.changed.notify_all();
            drop(cache);
            // A public lookup outside the worker can start a new expiry window.
            if first {
                super::remote_metadata::signal(false);
            }
        }
        Some(probe)
    }
}

fn metadata_response(
    url: &CStr,
    direct: bool,
    archive: bool,
    metadata: &mut FileMetadata,
) -> Option<Arc<Probe<'static>>> {
    if !archive {
        return cached_metadata(url, direct);
    }
    // Probe public access first. Never put a signed-in response in the public cache.
    let public = Probe::fetch(url, Request::metadata(direct), None);
    metadata.archive_requires_login = public.info(true).archive_login;
    if metadata.archive_requires_login && unsafe { archive_account_signed_in() } {
        let request = Request {
            archive_session: true,
            ..Request::metadata(direct)
        };
        Some(Arc::new(Probe::fetch(url, request, None)))
    } else {
        Some(Arc::new(public))
    }
}

fn prove(
    release: &Release,
    proof: &FileProof,
    url: &CStr,
    page_name: &CStr,
) -> Result<Release, c_int> {
    let actual = unsafe { CStr::from_ptr(proof.name) };
    let effective = unsafe { CStr::from_ptr(proof.effective_url) };
    let mut inferred = [0; 160];
    let disposition = |url: &CStr, out: &mut [c_char]| unsafe {
        provider_disposition_name(url.as_ptr(), out.as_mut_ptr(), out.len())
    };
    if actual.is_empty()
        && !(release.remote_page
            && (disposition(effective, &mut inferred) || disposition(url, &mut inferred)))
    {
        inferred[0] = 0;
        if !page_name.is_empty() {
            set(&mut inferred, page_name.to_bytes());
        } else {
            if let Some(name) = filename(effective, inferred.len()) {
                set(&mut inferred, &name);
            }
            if release.filename[0] != 0 && text(&release.filename) != text(&inferred) {
                inferred[0] = 0;
                if let Some(name) = filename(url, inferred.len()) {
                    set(&mut inferred, &name);
                }
            }
        }
    }
    let actual = if actual.is_empty() {
        text(&inferred)
    } else {
        actual
    };
    if (!proof.direct && !safe_name(actual))
        || (release.filename[0] != 0 && !filename_matches(release, actual.to_bytes()))
    {
        return Err(-1);
    }

    let mut file = *release;
    let sample = unsafe { &*proof.sample };
    let suffix = sample_suffix(sample, proof.used);
    if proof.direct {
        set_direct_file(&mut file, actual)
    } else {
        let detected = release
            .remote_page
            .then_some(suffix)
            .flatten()
            .map(CStr::to_bytes);
        set_file_format(&mut file, actual, true, detected, true)
    }
    .map_err(|error| error as c_int)?;
    if release.compression[0] != 0 && text(&release.compression) != text(&file.compression) {
        return Err(1);
    }
    if proof.page
        || !(MIN_SAMPLE..=MAX_FILE_SIZE).contains(&proof.size)
        || (release.size != 0 && release.size != proof.size)
        || !valid_file(&file, sample, proof.used)
    {
        return Err(-1);
    }
    set(&mut file.url, url.to_bytes());
    file.size = proof.size;
    Ok(file)
}

impl FileProof {
    fn from_response(response: &Response<'_>) -> Self {
        Self {
            effective_url: response.url.as_ptr(),
            name: response.name.as_ptr(),
            sample: &response.capture.sample,
            used: response.capture.used,
            size: response.size,
            direct: response.direct,
            page: response.capture.page,
        }
    }
}

pub(super) fn prove_response(
    file: &Release,
    response: &Response<'_>,
    requested: &CStr,
) -> Result<Release, c_int> {
    prove(file, &FileProof::from_response(response), requested, c"")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_download_verify(
    release: *mut Release,
    url: *const c_char,
    cancel: *const AtomicBool,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let source = unsafe { text(&(*release).source) };
    let direct = source == c"direct-url";
    let archive = !direct && unsafe { remote_archive_url(url) };
    let collect = archive || matches!(source.to_bytes(), b"remote" | b"pspkg");
    let url = unsafe { CStr::from_ptr(url) };
    let request = Request {
        collect_page: collect,
        range: true,
        archive_session: archive,
        direct,
        ..Request::default()
    };
    let probe = Probe::fetch(url, request, unsafe { cancel.as_ref() });
    let info = probe.info(false);
    let result = if info.missing {
        Err(MISSING)
    } else if info.ok {
        prove(unsafe { &*release }, &info.file, url, c"")
    } else {
        Err(-1)
    };
    // A file server that bans the address answers with a short page
    // ("IP Banned for …") instead of the file.
    let result = match result {
        Err(-1) if banned(&probe, url, unsafe { cancel.as_ref() }) => Err(BANNED),
        other => other,
    };
    match result {
        Ok(file) => {
            unsafe { release.write(file) };
            0
        }
        Err(code) => {
            let reason = if code == BANNED {
                BANNED_TEXT
            } else if code == MISSING {
                REMOVED
            } else if direct {
                BAD_DIRECT
            } else if code > 0 {
                UNSUPPORTED
            } else {
                UNVERIFIED
            };
            unsafe { copy_text(error, capacity, reason.to_bytes()) };
            code
        }
    }
}

fn ban_page(body: &[u8]) -> bool {
    body.windows(9)
        .any(|part| part.eq_ignore_ascii_case(b"ip banned"))
}

/// Whether the download URL answered with an IP-ban page. Reads the page
/// again when the first request did not keep its body.
fn banned(probe: &Probe, url: &CStr, cancel: Option<&AtomicBool>) -> bool {
    match probe.body() {
        Some(body) => ban_page(body.to_bytes()),
        None => page_banned(url, cancel),
    }
}

fn page_banned(url: &CStr, cancel: Option<&AtomicBool>) -> bool {
    let request = Request {
        collect_page: true,
        range: true,
        ..Request::default()
    };
    let page = Probe::fetch(url, request, cancel);
    page.body().is_some_and(|body| ban_page(body.to_bytes()))
}

/// Classify a failed check of `url`: true when the provider banned this IP.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_download_banned(
    url: *const c_char,
    cancel: *const AtomicBool,
) -> bool {
    page_banned(unsafe { CStr::from_ptr(url) }, unsafe { cancel.as_ref() })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_download_confirm_missing(
    url: *const c_char,
    cancel: *const AtomicBool,
) -> bool {
    let archive = unsafe { remote_archive_url(url) };
    let request = Request {
        archive_session: archive,
        ..Request::metadata(archive)
    };
    Probe::fetch(unsafe { CStr::from_ptr(url) }, request, unsafe {
        cancel.as_ref()
    })
    .info(false)
    .missing
}

const ARCHIVE_DETAILS: &[u8] = b"https://archive.org/details/";
const ARCHIVE_DOWNLOAD: &[u8] = b"https://archive.org/download/";
const ARCHIVE_METADATA: &[u8] = b"https://archive.org/metadata/";
const AMBIGUOUS: &CStr = /* i18n */
    c"This option lists several files. Choose a mirror that identifies one download.";
const VERIFY_PAGE: &CStr = /* i18n */ c"Open the provider page and complete its verification.";
const RESOLVE_FAILED: &CStr = /* i18n */ c"The provider file could not be verified.";

struct ArchiveItem<'a> {
    id: &'a [u8],
    target: Option<Vec<u8>>,
}

impl<'a> ArchiveItem<'a> {
    fn parse(page: &'a CStr, filename_capacity: usize) -> Option<Self> {
        let address = page.to_bytes();
        let (path, target) = if let Some(path) = address.strip_prefix(ARCHIVE_DOWNLOAD) {
            (path, Some(filename(page, filename_capacity)?))
        } else {
            (address.strip_prefix(ARCHIVE_DETAILS)?, None)
        };
        let count = path
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(byte))
            .count();
        let separator = path.get(count);
        if count == 0
            || (target.is_some() && separator != Some(&b'/'))
            || (target.is_none() && separator.is_some_and(|byte| !b"/?".contains(byte)))
            || ARCHIVE_METADATA.len() + count >= 2048
        {
            return None;
        }
        Some(Self {
            id: &path[..count],
            target,
        })
    }

    fn metadata_url(&self) -> CString {
        CString::new([ARCHIVE_METADATA, self.id].concat()).expect("validated Archive.org item ID")
    }

    fn address(&self, name: &[u8], capacity: usize) -> Option<CString> {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut url = ARCHIVE_DOWNLOAD.to_vec();
        url.extend(self.id);
        url.push(b'/');
        for &byte in name {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                url.push(byte);
            } else {
                url.extend([
                    b'%',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 15)],
                ]);
            }
        }
        (url.len() < capacity).then(|| CString::new(url).expect("encoded Archive.org URL"))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ArchiveError {
    Unavailable,
    Missing,
    Login,
    Multiple,
}

struct ArchiveEntry<'a> {
    name: &'a CStr,
    source: &'a CStr,
    restricted: bool,
    size: Option<&'a CStr>,
}

struct ArchiveSelection<'a> {
    file: Release,
    address: Option<CString>,
    restricted: bool,
    size: Option<&'a CStr>,
}

fn archive_entries(document: &JsonDocument) -> impl Iterator<Item = ArchiveEntry<'_>> {
    unsafe { json::children(document.field(c"files")) }.map(|entry| {
        let private = unsafe { json::cJSON_GetObjectItemCaseSensitive(entry, c"private".as_ptr()) };
        let size = unsafe {
            json::cJSON_GetStringValue(json::cJSON_GetObjectItemCaseSensitive(
                entry,
                c"size".as_ptr(),
            ))
        };
        ArchiveEntry {
            name: unsafe { json::text(entry, c"name") },
            source: unsafe { json::text(entry, c"source") },
            restricted: unsafe {
                json::cJSON_IsTrue(private) != 0 || json::text(entry, c"private") == c"true"
            },
            size: (!size.is_null()).then(|| unsafe { CStr::from_ptr(size) }),
        }
    })
}

fn select_archive<'a>(
    item: &ArchiveItem<'_>,
    release: &Release,
    entries: impl Iterator<Item = ArchiveEntry<'a>>,
    signed_in: bool,
    address_capacity: Option<usize>,
) -> Result<ArchiveSelection<'a>, ArchiveError> {
    let mut matched = None;
    let mut needs_login = false;
    for entry in entries {
        let name = entry.name.to_bytes();
        let mut file = *release;
        if item.target.as_deref().is_some_and(|target| target != name)
            || entry.source != c"original"
            || set_file_format(&mut file, entry.name, true, None, false).is_err()
        {
            continue;
        }
        if entry.restricted && !signed_in {
            needs_login = true;
            continue;
        }
        if matched.is_some() {
            return Err(ArchiveError::Multiple);
        }
        let address = address_capacity.and_then(|cap| item.address(name, cap));
        if address_capacity.is_none() || address.is_some() {
            matched = Some(ArchiveSelection {
                file,
                address,
                restricted: entry.restricted,
                size: entry.size,
            });
        }
    }
    matched.ok_or(if needs_login {
        ArchiveError::Login
    } else {
        ArchiveError::Unavailable
    })
}

fn archive_file(
    page: &CStr,
    release: &Release,
    cancel: Option<&AtomicBool>,
    address_capacity: Option<usize>,
) -> Result<(Option<CString>, FileMetadata), ArchiveError> {
    let item = ArchiveItem::parse(page, release.filename.len()).ok_or(ArchiveError::Unavailable)?;
    let url = item.metadata_url();
    // Only public item JSON is shared. Selection and the current account
    // check below still run for each file, and resolution always fetches fresh.
    let cached;
    let fresh;
    let probe = if cancel.is_none() && address_capacity.is_none() {
        cached = cached_metadata(&url, false).ok_or(ArchiveError::Unavailable)?;
        &*cached
    } else {
        fresh = Probe::fetch(&url, Request::metadata(false), cancel);
        &fresh
    };
    let info = probe.info(false);
    if info.missing {
        return Err(ArchiveError::Missing);
    }
    if !info.ok || info.truncated {
        return Err(ArchiveError::Unavailable);
    }
    let body = probe.body().ok_or(ArchiveError::Unavailable)?;
    let document = JsonDocument::parse(body);
    if unsafe { json::cJSON_IsTrue(document.field(c"is_dark")) } != 0 {
        return Err(ArchiveError::Missing);
    }
    let selection = select_archive(
        &item,
        release,
        archive_entries(&document),
        unsafe { archive_account_signed_in() },
        address_capacity,
    )?;
    let mut metadata = FileMetadata::EMPTY;
    if address_capacity.is_none() {
        file_metadata(&selection.file, &mut metadata);
        metadata.archive_requires_login = selection.restricted;
        if let Some(size) = selection
            .size
            .and_then(|value| size_value(value.to_bytes(), true))
        {
            metadata.size = size.bytes;
            metadata.exact = size.exact;
        }
        metadata.confidence = if metadata.size == 0 { 0 } else { 4 };
        metadata.status = if metadata.size == 0 {
            Status::NoSize
        } else {
            Status::Found
        };
    }
    Ok((selection.address, metadata))
}

pub(super) fn archive_metadata(
    page: &CStr,
    release: &Release,
    cancel: Option<&AtomicBool>,
    metadata: &mut FileMetadata,
) {
    if !page.to_bytes().starts_with(ARCHIVE_DETAILS) {
        return;
    }
    match archive_file(page, release, cancel, None) {
        Ok((_, mut file)) => {
            file.attempted = metadata.attempted;
            file.archive_requires_login |= metadata.archive_requires_login;
            file.http_status = metadata.http_status;
            file.effective_host = metadata.effective_host;
            *metadata = file;
        }
        Err(ArchiveError::Missing) => metadata.status = Status::Missing,
        Err(ArchiveError::Login) => {
            metadata.status = Status::ArchiveLogin;
            metadata.archive_requires_login = true;
        }
        Err(_) => {}
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_remote_archive_metadata(
    page: *const c_char,
    release: *const Release,
    cancel: *const AtomicBool,
    metadata: *mut FileMetadata,
) {
    archive_metadata(
        unsafe { CStr::from_ptr(page) },
        unsafe { &*release },
        unsafe { cancel.as_ref() },
        unsafe { &mut *metadata },
    );
}

pub(super) fn file_metadata(file: &Release, metadata: &mut FileMetadata) {
    set(&mut metadata.filename, text(&file.filename).to_bytes());
    if text(&file.format) != c"Unknown" {
        set(&mut metadata.format, text(&file.format).to_bytes());
    }
    set(
        &mut metadata.compression,
        text(&file.compression).to_bytes(),
    );
}

fn browser_locator(loc: &mut Release, source: &CStr, page: &CStr) -> bool {
    set(&mut loc.source, source.to_bytes());
    if page.count_bytes() >= loc.browser_url.len() {
        return false;
    }
    set(&mut loc.browser_url, page.to_bytes());
    set(&mut loc.url, page.to_bytes());
    unsafe { provider_browser_supported(ptr::from_mut(loc).cast()) }
}

fn resolve(
    release: &mut Release,
    locator: &mut Release,
    cancel: Option<&AtomicBool>,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let selected = unsafe { CStr::from_ptr(provider_link_url(release)) }.to_owned();
    let request = Request {
        collect_page: true,
        archive_session: unsafe { remote_archive_url(selected.as_ptr()) },
        ..Request::default()
    };
    let page = Probe::fetch(&selected, request, cancel);
    let info = page.info(true);
    if info.archive_login {
        unsafe { archive_account_refusal(selected.as_ptr(), error, cap) };
        return -1;
    }
    if info.missing {
        return MISSING;
    }
    if info.challenge || info.interactive {
        let provider = browser_provider(selected.to_bytes());
        if provider != c"pspkg" && unsafe { provider_browser_source(provider.as_ptr()) } {
            *locator = *release;
            if browser_locator(locator, provider, &selected) {
                return 1;
            }
        }
        unsafe { copy_text(error, cap, VERIFY_PAGE.to_bytes()) };
        return -1;
    }
    if !info.ok {
        return -1;
    }
    if !info.file.page {
        return match prove(release, &info.file, &selected, c"") {
            Ok(file) => {
                *release = file;
                0
            }
            Err(_) => -1,
        };
    }
    if !info.has_body || info.file.used == 0 {
        return -1;
    }
    let mut metadata = FileMetadata::EMPTY;
    let rootz = page.body().and_then(|body| {
        let response = page.0.response();
        rootz_download(body, text(&response.url), cancel, release, &mut metadata)
    });
    if metadata.status == Status::Missing {
        return MISSING;
    }
    if let Some(url) = rootz {
        let request = Request {
            collect_page: true,
            range: true,
            ..Request::default()
        };
        let response = Probe::fetch(&url, request, cancel);
        let info = response.info(false);
        if info.missing {
            return MISSING;
        }
        return match info
            .ok
            .then(|| prove(release, &info.file, &url, text(&metadata.filename)))
        {
            Some(Ok(file)) => {
                *release = file;
                0
            }
            _ => -1,
        };
    }
    let effective = unsafe { CStr::from_ptr(info.file.effective_url) };
    let provider = browser_provider(effective.to_bytes());
    let browser = unsafe { provider_browser_source(provider.as_ptr()) };
    if browser {
        *locator = *release;
        let mut name = [0; 160];
        if page.filename(release, &mut name) {
            if set_file_format(locator, text(&name), true, None, true)
                .is_err_and(|error| error as c_int > 0)
            {
                return -1;
            }
            set(&mut locator.filename, text(&name).to_bytes());
        }
        if !browser_locator(locator, provider, effective) {
            return -1;
        }
    }
    if effective.to_bytes().starts_with(ARCHIVE_DETAILS) {
        return match archive_file(effective, release, cancel, Some(release.url.len())) {
            Ok((Some(url), _)) => {
                let result = unsafe {
                    remote_download_verify(
                        release,
                        url.as_ptr(),
                        cancel.map_or(ptr::null(), ptr::from_ref),
                        error,
                        cap,
                    )
                };
                if result == MISSING {
                    MISSING
                } else if result == 0 {
                    0
                } else {
                    -1
                }
            }
            Err(ArchiveError::Missing) => MISSING,
            Err(ArchiveError::Login) => {
                unsafe { archive_account_refusal(selected.as_ptr(), error, cap) };
                -1
            }
            Err(ArchiveError::Multiple) => {
                unsafe { copy_text(error, cap, AMBIGUOUS.to_bytes()) };
                -1
            }
            _ => -1,
        };
    }

    let mut link = PageLink::EMPTY;
    let found = if info.truncated {
        -1
    } else {
        page.body().map_or(-1, |body| {
            page_link(
                body,
                effective,
                release,
                browser.then_some(&*locator),
                &mut link,
            )
        })
    };
    if found == 0 {
        let url = text(&link.url);
        let mut file = *release;
        let mut heading = [0; 160];
        let mut name = c"";
        if link.pinned {
            name = text(&link.filename);
            set(&mut file.filename, name.to_bytes());
        } else if !browser && !link.recognized && page.filename(release, &mut heading) {
            name = text(&heading);
        }
        let request = Request {
            collect_page: true,
            range: true,
            ..Request::default()
        };
        let response = Probe::fetch(url, request, cancel);
        let info = response.info(false);
        if info.missing {
            return MISSING;
        }
        if info.ok
            && let Ok(file) = prove(&file, &info.file, url, name)
        {
            *release = file;
            return 0;
        }
    }
    if browser {
        return 1;
    }
    if found == -2 {
        unsafe { copy_text(error, cap, AMBIGUOUS.to_bytes()) };
    }
    -1
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_download_resolve(
    release: *mut Release,
    locator: *mut Release,
    cancel: *const AtomicBool,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let result = resolve(
        unsafe { &mut *release },
        unsafe { &mut *locator },
        unsafe { cancel.as_ref() },
        error,
        capacity,
    );
    if result == MISSING {
        unsafe { copy_text(error, capacity, REMOVED.to_bytes()) };
    } else if result < 0 && capacity != 0 && !error.is_null() && unsafe { *error } == 0 {
        unsafe { copy_text(error, capacity, RESOLVE_FAILED.to_bytes()) };
    }
    result
}

fn transport_status(info: &Info) -> Option<Status> {
    if info.redirect_rejected
        || info.code == REDIRECT_LIMIT
        || ((300..400).contains(&info.status) && info.code != 0)
    {
        Some(Status::Redirect)
    } else if info.challenge {
        Some(Status::Challenge)
    } else if info.archive_login {
        Some(Status::ArchiveLogin)
    } else if info.missing {
        Some(Status::Missing)
    } else if info.interactive && !info.ok {
        Some(Status::Interactive)
    } else if info.code == TIMED_OUT {
        Some(Status::Timeout)
    } else if info.error_page || (info.status != 0 && !info.ok && info.code == 0) {
        Some(Status::Http)
    } else if !info.ok {
        Some(Status::Network)
    } else if info.truncated && info.file.page {
        Some(Status::TooLarge)
    } else {
        None
    }
}

fn inspect_file(
    release: &Release,
    proof: &FileProof,
    url: &CStr,
    direct: bool,
    metadata: &mut FileMetadata,
) {
    if let Ok(file) = prove(release, proof, url, c"") {
        set(&mut metadata.filename, text(&file.filename).to_bytes());
        if text(&file.format) != c"Unknown" {
            set(&mut metadata.format, text(&file.format).to_bytes());
        }
        set(
            &mut metadata.compression,
            text(&file.compression).to_bytes(),
        );
        metadata.size = file.size;
        metadata.exact = true;
        metadata.confidence = 4;
        metadata.status = Status::Found;
    } else if direct
        && proof.size <= 0
        && valid_file(release, unsafe { &*proof.sample }, proof.used)
    {
        metadata.status = Status::NoSize;
    } else {
        metadata.status = Status::Unsupported;
    }
}

fn provider_metadata(release: &Release, metadata: &mut FileMetadata) -> bool {
    if !unsafe { remote_metadata_option(release) }
        || browser_provider(text(&release.browser_url).to_bytes()) == c"pspkg"
    {
        return false;
    }
    let direct = !release.pending();
    let url = unsafe { CStr::from_ptr(provider_link_url(release)) };
    let archive = unsafe { remote_archive_url(url.as_ptr()) };
    metadata.attempted = true;
    let Some(probe) = metadata_response(url, direct, archive, metadata) else {
        metadata.status = Status::Network;
        return true;
    };
    let info = probe.info(true);
    metadata.http_status = info.status;
    set(
        &mut metadata.effective_host,
        unsafe { CStr::from_ptr(info.host) }.to_bytes(),
    );

    if let Some(status) = transport_status(&info) {
        metadata.status = status;
    } else if !info.file.page {
        inspect_file(release, &info.file, url, direct, metadata);
    } else if !direct && info.has_body {
        if let Some(body) = probe.body() {
            let effective = text(&probe.0.response().url);
            page_metadata(&Html(body), effective, release, metadata);
        }
        if info.interactive && metadata.filename[0] == 0 && metadata.status == Status::NoSize {
            metadata.status = Status::Interactive;
        }
    } else {
        metadata.status = if direct && info.interactive {
            Status::Interactive
        } else {
            Status::NoSize
        };
    }
    if !info.ok
        && direct
        && archive
        && !metadata.archive_requires_login
        && !unsafe { archive_account_signed_in() }
        && matches!(metadata.status, Status::Network | Status::Timeout)
        && matches!(
            archive_file(url, release, None, None),
            Err(ArchiveError::Login)
        )
    {
        metadata.status = Status::ArchiveLogin;
        metadata.archive_requires_login = true;
    }
    if info.ok && info.file.page {
        probe.rootz(release, metadata);
    }
    if info.ok
        && matches!(
            metadata.status,
            Status::Found | Status::NoSize | Status::Ambiguous
        )
    {
        archive_metadata(
            unsafe { CStr::from_ptr(info.file.effective_url) },
            release,
            None,
            metadata,
        );
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_download_metadata(
    release: *const Release,
    metadata: *mut FileMetadata,
) -> bool {
    unsafe { metadata.write(FileMetadata::EMPTY) };
    provider_metadata(unsafe { &*release }, unsafe { &mut *metadata })
}

#[unsafe(no_mangle)]
extern "C" fn remote_metadata_status(status: Status) -> *const c_char {
    match status {
        Status::None => c"not-attempted",
        Status::Found => c"found",
        Status::Missing => c"missing",
        Status::Interactive => c"interactive-verification",
        Status::Challenge => c"challenge",
        Status::Timeout => c"timeout",
        Status::Network => c"network-tls-failure",
        Status::Http => c"http-error",
        Status::Redirect => c"redirected-to-invalid-host",
        Status::TooLarge => c"page-too-large",
        Status::NoSize => c"parse-no-size",
        Status::Ambiguous => c"ambiguous-size",
        Status::Unsupported => c"unsupported-format",
        Status::ArchiveLogin => c"archive-login-required",
    }
    .as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_classifies_bans_redirects_challenges_and_logins() {
        // recognizes ip ban pages
        {
            assert!(ban_page(b"<html><body>IP Banned for 2 hours</body></html>"));
            assert!(ban_page(b"ip banned for 30m"));
            assert!(!ban_page(b"Banned files are removed"));
        }
        // redirects and challenges take precedence over missing and login
        {
            let mut response = info();
            response.status = 403;
            response.missing = true;
            response.archive_login = true;
            response.challenge = true;
            response.redirect_rejected = true;
            assert!(transport_status(&response) == Some(Status::Redirect));
            response.redirect_rejected = false;
            assert!(transport_status(&response) == Some(Status::Challenge));
            response.challenge = false;
            assert!(transport_status(&response) == Some(Status::ArchiveLogin));
            response.archive_login = false;
            assert!(transport_status(&response) == Some(Status::Missing));
        }
    }

    fn info() -> Info {
        Info {
            file: FileProof {
                effective_url: ptr::null(),
                name: ptr::null(),
                sample: ptr::null(),
                used: 0,
                size: 0,
                direct: false,
                page: false,
            },
            host: ptr::null(),
            status: 0,
            code: 0,
            ok: false,
            has_body: false,
            truncated: false,
            error_page: false,
            redirect_rejected: false,
            challenge: false,
            archive_login: false,
            missing: false,
            interactive: false,
        }
    }

    fn archive_entry(
        name: &'static CStr,
        source: &'static CStr,
        restricted: bool,
    ) -> ArchiveEntry<'static> {
        ArchiveEntry {
            name,
            source,
            restricted,
            size: Some(c"2048"),
        }
    }

    #[test]
    fn archive_selects_the_explicit_supported_file_or_reports_ambiguity() {
        // archive selects only original supported files and preserves encoded names
        {
            let release = Release::empty();
            let item = ArchiveItem {
                id: b"fixture",
                target: None,
            };
            let entries = [
                archive_entry(c"cover.zip", c"derivative", false),
                archive_entry(c"readme.txt", c"original", false),
                archive_entry(c"Game Plus+.pkg", c"original", false),
            ];
            let selected = select_archive(&item, &release, entries.into_iter(), false, Some(2048))
                .expect("one supported original");
            assert_eq!(text(&selected.file.filename), c"Game Plus+.pkg");
            assert_eq!(
                selected.address.as_deref(),
                Some(c"https://archive.org/download/fixture/Game%20Plus%2B.pkg")
            );
            assert_eq!(selected.size, Some(c"2048"));
        }
        // Sibling downloads share the public listing. Sweep idle cache ownership
        // at its exact deadline without disrupting loading or a live reader.
        {
            let cache = ResponseCache::new();
            let listing =
                br#"{"files":[{"name":"Public.pkg"},{"name":"Private.pkg","private":true}]}"#;
            let first = ArchiveItem::parse(c"https://archive.org/download/fixture/Public.pkg", 160)
                .unwrap();
            let second =
                ArchiveItem::parse(c"https://archive.org/download/fixture/Private.pkg", 160)
                    .unwrap();
            let reader = cache
                .get(&first.metadata_url(), false, || {
                    assert!(cache.expire(None).is_none());
                    listing.to_vec()
                })
                .unwrap();
            let sibling = cache
                .get(&second.metadata_url(), false, || {
                    panic!("duplicate listing")
                })
                .unwrap();
            assert!(Arc::ptr_eq(&reader, &sibling));
            let old = Arc::downgrade(&reader);
            drop(sibling);
            let expiry = cache.expire(Some(Instant::now())).unwrap();
            assert!(cache.expire(Some(expiry)).is_none());
            assert_eq!(reader.as_slice(), listing);
            drop(reader);
            assert!(old.upgrade().is_none());
            let refreshed = cache
                .get(&first.metadata_url(), false, || b"{}".to_vec())
                .unwrap();
            assert_eq!(refreshed.as_slice(), b"{}");
        }
        // archive distinguishes access and ambiguity from an explicit file
        {
            let release = Release::empty();
            let pending = ArchiveItem {
                id: b"fixture",
                target: None,
            };
            let explicit = ArchiveItem {
                id: b"fixture",
                target: Some(b"Private.pkg".to_vec()),
            };
            let entries = || {
                [
                    archive_entry(c"Public.pkg", c"original", false),
                    archive_entry(c"Private.pkg", c"original", true),
                ]
                .into_iter()
            };
            assert!(matches!(
                select_archive(&pending, &release, entries(), true, None),
                Err(ArchiveError::Multiple)
            ));
            assert!(matches!(
                select_archive(&explicit, &release, entries(), false, None),
                Err(ArchiveError::Login)
            ));
            assert!(
                !select_archive(&pending, &release, entries(), false, None)
                    .unwrap()
                    .restricted
            );
            assert!(
                select_archive(&explicit, &release, entries(), true, None)
                    .unwrap()
                    .restricted
            );
        }
    }
}
