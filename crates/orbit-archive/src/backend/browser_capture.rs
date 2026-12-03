//! Orchestrates a single selected browser download with shared route validation.
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr, slice,
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};

use super::{
    browser_match::{URL_CAP, selected_url},
    browser_scan::{Match, Reader, ScanResult},
    browser_session::worker::{active, collection::Collection},
    extract::copy_text,
    http_response::Message,
    private_state::{Secret, scrub},
    ps5_browser::{
        TARGET_LIMIT, Target, probe_target_active, probe_target_read, probe_target_scan_slice,
        probe_pspkg_targets_find, probe_targets_find,
    },
    release::{Release, set, text},
    links::probe_captured,
};

const SESSION_SECONDS: libc::time_t = 120;
const VERIFIED_RETRY_MS: i64 = 3_000;
const BUDGET: u64 = 1 << 30;
const SCAN_SLICE: usize = 1024 * 1024;
const RETRY_SLOTS: usize = 6;
const RETRY_MS: i64 = 8_000;
const FAILURE_LIMIT: usize = 18;

const DID_NOT_OPEN: &str = /* i18n */
    "The native download page did not open. Return to Orbit and try again.";
const NO_ROUTE: &str = /* i18n */ "No matching download route was found.";
const COULD_NOT_OPEN: &str = /* i18n */
    "The PS5 browser could not open. Return to Orbit and try again.";
const MULTIPLE: &str = /* i18n */
    "Close other PS5 browser pages, then try opening this download again.";
const UNREADABLE: &str = /* i18n */
    "Orbit could not read the PS5 browser status. Return to Orbit and try again.";
const NOT_READY: &str = /* i18n */
    "The PS5 browser did not become ready. Return to Orbit and try again.";
const WINDOW_ENDED: &str = /* i18n */
    "No matching download was found within the verification window. Return to Orbit to try again.";
const VALIDATING: &CStr = /* i18n */
    c"Checking the selected file before adding it to Downloads…";
const WAITING: &CStr = /* i18n */ c"Waiting for a fresh download link from the provider…";

#[repr(C)]
struct Control {
    cancel: *mut AtomicBool,
    native_dialog: bool,
}

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
    fn orbit_browser_capture_control() -> Control;
    fn orbit_browser_capture_opened() -> bool;
    fn orbit_browser_capture_started();
    fn orbit_browser_capture_scanned(bytes: u64, count: u32, found: bool);
    fn orbit_browser_capture_validate(
        release: *mut Release,
        etag: *mut c_char,
        modified: *mut c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn probe_browser_open(url: *const c_char) -> c_int;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn remote_download_verify(
        release: *mut Release,
        url: *const c_char,
        cancel: *const AtomicBool,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn OPENSSL_cleanse(data: *mut c_void, size: usize);
}

struct Candidate(Release);

impl Drop for Candidate {
    fn drop(&mut self) {
        unsafe {
            OPENSSL_cleanse(
                ptr::from_mut(&mut self.0).cast(),
                std::mem::size_of::<Release>(),
            )
        };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_browser_verify_community(
    release: *mut Release,
    locator: *const Release,
    url: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let control = unsafe { orbit_browser_capture_control() };
    let mut file = Candidate(unsafe { *release });
    let locator = unsafe { &*locator };
    file.0.filename = locator.filename;
    file.0.format = locator.format;
    let result = unsafe { remote_download_verify(&mut file.0, url, control.cancel, error, cap) };
    if result == 0 {
        unsafe { *release = file.0 };
    }
    result
}

fn delay() {
    thread::sleep(Duration::from_millis(100));
}

fn monotonic_ms() -> i64 {
    let mut now = std::mem::MaybeUninit::<libc::timespec>::uninit();
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) } != 0 {
        return 0;
    }
    let now = unsafe { now.assume_init() };
    now.tv_sec * 1000 + now.tv_nsec / 1_000_000
}

struct Targets {
    targets: [Target; TARGET_LIMIT],
    count: usize,
}

impl Targets {
    fn new() -> Self {
        Self {
            targets: [Target::EMPTY; TARGET_LIMIT],
            count: 0,
        }
    }

    fn refresh(&mut self, control: &Control, deadline: libc::time_t, pspkg: bool) -> Result<usize, c_int> {
        let mut found = [Target::EMPTY; TARGET_LIMIT];
        let count = unsafe {
            if pspkg {
                probe_pspkg_targets_find(found.as_mut_ptr(), found.len())
            } else {
                probe_targets_find(found.as_mut_ptr(), found.len())
            }
        };
        if count < 0 || count as usize > found.len() {
            return Err(count);
        }
        let count = count as usize;
        for target in &mut found[..count] {
            target.cancel = control.cancel;
            target.deadline = deadline;
            if let Some(old) = self.targets[..self.count]
                .iter()
                .find(|old| target.same_process(old))
            {
                target.cursor = old.cursor;
            }
        }
        self.targets = found;
        self.count = count;
        Ok(count)
    }
}

struct Rejected {
    url: Secret<URL_CAP>,
    until: i64,
}

/// Shapes of links that looked like the selected file's but were not taken,
/// with IDs, tokens and query values masked. Shown in the browser status so
/// a provider that changed its download links can be diagnosed.
static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
const SEEN_LIMIT: usize = 8;

fn seen() -> std::sync::MutexGuard<'static, Vec<String>> {
    SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn seen_routes() -> Vec<String> {
    seen().clone()
}

/// The page's own ID: its last path segment that is not a fixed word.
fn page_token(page: &[u8]) -> Option<&[u8]> {
    page.split(|&b| b == b'?').next()?
        .rsplit(|&b| b == b'/')
        .find(|part| part.len() >= 6 && !matches!(*part, b"file" | b"download"))
}

/// Whether `url` belongs to the selected file's provider or names its page.
fn related(release: &Release, url: &[u8]) -> bool {
    let page = text(&release.browser_url).to_bytes();
    if url == page {
        return false;
    }
    let Some(rest) = url.strip_prefix(b"https://") else {
        return false;
    };
    let host_end = rest.iter().position(|&b| matches!(b, b'/' | b'?')).unwrap_or(rest.len());
    let (host, path) = rest.split_at(host_end);
    let lower = path.to_ascii_lowercase();
    if lower.starts_with(b"/_next/")
        || lower.starts_with(b"/favicon")
        || [&b".js"[..], b".css", b".png", b".svg", b".jpg", b".webp", b".ico", b".woff", b".woff2", b".json"]
            .iter()
            .any(|ext| lower.split(|&b| b == b'?').next().unwrap_or_default().ends_with(ext))
    {
        return false;
    }
    let source = text(&release.source).to_bytes();
    (!source.is_empty() && host.windows(source.len()).any(|part| part == source))
        || page_token(page).is_some_and(|token| url.windows(token.len()).any(|part| part == token))
}

/// `url` with IDs and long segments replaced by their length and query
/// values dropped, e.g. `https://dl.example.to/<12>/<name>.pkg?expires=&sig=`.
fn shape(url: &[u8]) -> String {
    let (base, query) = match url.iter().position(|&b| b == b'?') {
        Some(at) => (&url[..at], Some(&url[at + 1..])),
        None => (url, None),
    };
    let rest = base.strip_prefix(b"https://").unwrap_or(base);
    let mut parts = rest.split(|&b| b == b'/');
    let mut out = String::from("https://");
    out.push_str(&String::from_utf8_lossy(parts.next().unwrap_or_default()));
    for part in parts {
        out.push('/');
        let dot = part.iter().rposition(|&b| b == b'.');
        let extension = dot
            .map(|dot| &part[dot + 1..])
            .filter(|ext| (1..=5).contains(&ext.len()) && ext.iter().all(u8::is_ascii_alphanumeric));
        if let Some(extension) = extension {
            out.push_str("<name>.");
            out.push_str(&String::from_utf8_lossy(extension));
        } else if part.len() > 24 || (part.len() >= 6 && part.iter().any(u8::is_ascii_digit)) {
            // IDs and tokens; plain words such as "download" stay readable.
            out.push_str(&format!("<{}>", part.len()));
        } else {
            out.push_str(&String::from_utf8_lossy(part));
        }
    }
    if let Some(query) = query {
        out.push('?');
        let keys: Vec<String> = query
            .split(|&b| b == b'&')
            .map(|pair| {
                let key = pair.split(|&b| b == b'=').next().unwrap_or_default();
                let key = &key[..key.len().min(32)];
                format!("{}=", String::from_utf8_lossy(key))
            })
            .collect();
        out.push_str(&keys.join("&"));
    }
    out.truncate(240);
    out
}

fn note_seen(release: &Release, url: &CStr) {
    let url = url.to_bytes();
    if !related(release, url) {
        return;
    }
    let shape = shape(url);
    let mut seen = seen();
    if seen.len() < SEEN_LIMIT && !seen.contains(&shape) {
        seen.push(shape);
    }
}

struct Matcher<'a> {
    release: &'a Release,
    rejected: &'a [Rejected],
    now: i64,
    found: Option<Secret<URL_CAP>>,
}

unsafe extern "C" fn match_route(context: *mut c_void, bytes: *const u8, length: usize) -> bool {
    let matcher = unsafe { &mut *context.cast::<Matcher<'_>>() };
    let bytes = unsafe { slice::from_raw_parts(bytes, length) };
    matcher.found = selected_url(matcher.release, bytes, |seen| {
        let rejected = matcher
            .rejected
            .iter()
            .any(|last| matcher.now < last.until && last.url.text() == seen);
        if !rejected {
            note_seen(matcher.release, seen);
        }
        rejected
    });
    matcher.found.is_some()
}

unsafe extern "C" fn scan_active(context: *mut c_void) -> bool {
    active() && unsafe { probe_target_active(context) }
}

fn browser_reader(matches: Match, context: *mut c_void, span: usize) -> Reader {
    Reader {
        context: ptr::null_mut(),
        read: Some(probe_target_read),
        active: Some(scan_active),
        matches: Some(matches),
        match_context: context,
        match_span: span,
        remaining: BUDGET,
        attempted: 0,
        readable: 0,
        failures: 0,
    }
}

struct Capture<'a> {
    release: &'a mut Release,
    community: *mut Release,
    etag: *mut c_char,
    modified: *mut c_char,
    error: *mut c_char,
    cap: usize,
    /// The provider banned this IP: stop waiting so another mirror is tried.
    banned: bool,
}

impl Capture<'_> {
    fn fail(&self, error: &str) -> bool {
        unsafe { copy_text(self.error, self.cap, error.as_bytes()) };
        false
    }

    fn pspkg(&self) -> bool {
        text(&self.release.source) == c"pspkg"
    }

    fn fixture(&mut self) -> bool {
        let delay_steps = std::env::var("ORBIT_TEST_CAPTURE_DELAY_MS")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .map_or(1, |ms| ms / 100);
        for _ in 0..delay_steps.min(300) {
            if !active() {
                return false;
            }
            delay();
        }
        if !active() {
            return false;
        }
        let Ok(candidate) = std::env::var("ORBIT_TEST_CAPTURE_URL")
            .map_err(|_| ())
            .and_then(|value| std::ffi::CString::new(value).map_err(|_| ()))
        else {
            return self.fail(NO_ROUTE);
        };
        if !unsafe { provider_capture_url(self.release, candidate.as_ptr()) } {
            return self.fail(NO_ROUTE);
        }
        set(&mut self.release.url, candidate.to_bytes());
        unsafe { orbit_browser_capture_scanned(0, 0, true) };
        if text(&self.release.source) == c"link" {
            let cancel = unsafe { &*orbit_browser_capture_control().cancel };
            let mut error = [0; 256];
            let mut etag = [0; 256];
            let mut modified = [0; 128];
            let ok = probe_captured(self.release, cancel, &mut etag, &mut modified, &mut error);
            if ok {
                unsafe {
                    copy_text(self.etag, 256, text(&etag).to_bytes());
                    copy_text(self.modified, 128, text(&modified).to_bytes());
                }
            } else {
                unsafe { copy_text(self.error, self.cap, text(&error).to_bytes()) };
            }
            return ok;
        }
        self.pspkg()
            || self.community.is_null()
            || unsafe {
                orbit_browser_verify_community(
                    self.community,
                    self.release,
                    candidate.as_ptr(),
                    self.error,
                    self.cap,
                ) == 0
            }
    }

    fn verify(&mut self, url: &CStr) -> bool {
        super::browser_session::lifecycle::capture_state(c"validating", VALIDATING);
        if self.pspkg() {
            return true;
        }
        let mut candidate = Candidate(*self.release);
        set(&mut candidate.0.url, url.to_bytes());
        if text(&candidate.0.source) == c"link" {
            let cancel = unsafe { &*orbit_browser_capture_control().cancel };
            let mut error = [0; 256];
            let mut etag = [0; 256];
            let mut modified = [0; 128];
            let ok = probe_captured(&mut candidate.0, cancel, &mut etag, &mut modified, &mut error);
            if ok {
                *self.release = candidate.0;
                unsafe {
                    copy_text(self.etag, 256, text(&etag).to_bytes());
                    copy_text(self.modified, 128, text(&modified).to_bytes());
                }
            } else {
                unsafe { copy_text(self.error, self.cap, text(&error).to_bytes()) };
            }
            return ok;
        }
        let result = if self.community.is_null() {
            unsafe {
                orbit_browser_capture_validate(
                    &mut candidate.0,
                    self.etag,
                    self.modified,
                    self.error,
                    self.cap,
                )
            }
        } else {
            unsafe {
                orbit_browser_verify_community(
                    self.community,
                    &candidate.0,
                    candidate.0.url.as_ptr(),
                    self.error,
                    self.cap,
                )
            }
        };
        self.banned = result == super::remote_probe::BANNED;
        result == 0
    }

    /// Providers whose page script builds the download link (AkiraBox asks
    /// its API for it). The link is in the page's own process even when the
    /// browser never finishes following it, so that process is read first.
    fn script_route(&self) -> bool {
        let source = text(&self.release.source).to_bytes();
        source == b"akirabox"
            || (source == b"link"
                && super::remote_url::browser_provider(text(&self.release.browser_url).to_bytes())
                    == c"akirabox")
    }

    fn scan(&mut self, control: &Control, validated: &mut bool) -> bool {
        if !active() {
            return false;
        }
        if !control.native_dialog
            && unsafe { probe_browser_open(self.release.browser_url.as_ptr()) } != 0
        {
            return self.fail(COULD_NOT_OPEN);
        }

        seen().clear();
        let seconds = || monotonic_ms() / 1000;
        let deadline = seconds() + SESSION_SECONDS;
        let mut missing_since = seconds();
        let mut targets = Targets::new();
        let mut rejected = Vec::<Rejected>::with_capacity(RETRY_SLOTS);
        let mut failures = 0;
        let mut reader = browser_reader(match_route, ptr::null_mut(), 0);
        let marker = if text(&self.release.source) == c"vikingfile" {
            c"https://vikingfile.com/d/"
        } else {
            c"https://"
        };

        while active() && seconds() < deadline && reader.remaining != 0 {
            let count = match targets.refresh(control, deadline, self.script_route()) {
                Ok(0) => {
                    if seconds() - missing_since >= 10 {
                        return self.fail(NOT_READY);
                    }
                    delay();
                    continue;
                }
                Ok(count) => count,
                Err(-2) => return self.fail(MULTIPLE),
                Err(_) => return self.fail(UNREADABLE),
            };
            missing_since = seconds();
            let before = reader.attempted;
            // Share the same budget fairly, and carry a cursor only for the same process identity.
            for target in &mut targets.targets[..count] {
                if !active() || reader.remaining == 0 {
                    break;
                }
                let mut matched = Matcher {
                    release: self.release,
                    rejected: &rejected,
                    now: monotonic_ms(),
                    found: None,
                };
                reader.context = ptr::from_mut(target).cast();
                reader.match_context = ptr::from_mut(&mut matched).cast();
                let found = unsafe {
                    probe_target_scan_slice(target, &mut reader, marker.as_ptr(), SCAN_SLICE)
                } == ScanResult::Found;
                reader.match_context = ptr::null_mut();
                unsafe { orbit_browser_capture_scanned(reader.attempted, count as u32, found) };
                let Some(route) = matched.found.filter(|_| found && active()) else {
                    continue;
                };
                if self.verify(route.text()) {
                    *validated = !self.pspkg();
                    set(&mut self.release.url, route.text().to_bytes());
                    return true;
                }
                if self.banned {
                    return false;
                }
                super::browser_session::lifecycle::capture_state(c"waiting-link", WAITING);
                let route = Rejected {
                    url: route,
                    until: monotonic_ms() + RETRY_MS,
                };
                if rejected.len() < RETRY_SLOTS {
                    rejected.push(route);
                } else {
                    rejected[failures % RETRY_SLOTS] = route;
                }
                failures += 1;
                if failures >= FAILURE_LIMIT {
                    return false;
                }
            }
            if reader.attempted == before {
                delay();
            }
        }
        if self.cap != 0 && unsafe { *self.error } == 0 {
            return self.fail(WINDOW_ENDED);
        }
        false
    }
}

fn await_dialog() -> bool {
    for _ in 0..300 {
        if !active() {
            return false;
        }
        if unsafe { orbit_browser_capture_opened() } {
            return active();
        }
        delay();
    }
    false
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_browser_capture(
    release: *mut Release,
    community: *mut Release,
    etag: *mut c_char,
    modified: *mut c_char,
    validated: *mut bool,
    error: *mut c_char,
    cap: usize,
) -> bool {
    let state = unsafe { orbit_browser_capture_control() };
    let validated = unsafe { &mut *validated };
    *validated = false;
    let mut capture = Capture {
        release: unsafe { &mut *release },
        community,
        etag,
        modified,
        error,
        cap,
        banned: false,
    };
    if state.native_dialog && !await_dialog() {
        return capture.fail(DID_NOT_OPEN);
    }
    unsafe { orbit_browser_capture_started() };
    if unsafe { orbit_backend_test_mode() } {
        let ok = capture.fixture();
        *validated = ok && text(&capture.release.source) == c"link";
        ok
    } else {
        capture.scan(&state, validated)
    }
}

const REVEAL_SPAN: usize = 128 * 1024;
const REVEAL_PREFIX: &[u8] = br#"{"success":true"#;
const PSPKG_OPEN: &str = /* i18n */
    "The PSPKG page did not open. Return to Orbit and try again.";
const PSPKG_BROWSER: &str = /* i18n */ "The PS5 browser could not open the PSPKG page.";
const PSPKG_STATUS: &str = /* i18n */ "Orbit could not read the PS5 browser status.";
const PSPKG_WAIT: &CStr = /* i18n */
    c"Complete PSPKG verification if shown, then wait for its download choices.";

pub(super) fn pspkg_language<'a>(page: &'a CStr, output: &'a mut [c_char]) -> &'a CStr {
    let bytes = page.to_bytes();
    let suffix = if bytes.contains(&b'?') {
        b"&lang=en"
    } else {
        b"?lang=en"
    };
    if bytes.len() + suffix.len() >= output.len() {
        return page;
    }
    let length = bytes.len();
    set(output, bytes);
    set(&mut output[length..], suffix);
    text(output)
}

unsafe extern "C" {
    fn orbit_browser_pspkg_scan_stats(bytes: u64, processes: u32, candidates: u32);
}

fn scan_reveals(bytes: &[u8], mut reveal: impl FnMut(&[u8]) -> bool) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let prefix = REVEAL_PREFIX.iter().flat_map(|&byte| [byte, 0]);
    for (start, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'{') {
        let rest = &bytes[start..];
        let window = &rest[..rest.len().min(REVEAL_SPAN)];
        if rest.len() > REVEAL_PREFIX.len() && rest.starts_with(REVEAL_PREFIX) && reveal(window) {
            return true;
        }
        if rest.len() < (REVEAL_PREFIX.len() + 1) * 2
            || !rest
                .iter()
                .copied()
                .zip(prefix.clone())
                .all(|(got, expected)| got == expected)
        {
            continue;
        }
        let mut json = Vec::new();
        if json.try_reserve_exact(window.len() / 2 * 6 + 1).is_err() {
            continue;
        }
        for &pair in window.as_chunks::<2>().0 {
            let unit = u16::from_le_bytes(pair);
            if unit == 0 {
                break;
            }
            if unit < 0x80 {
                json.push(unit as u8);
            } else {
                // Keep UTF-16 code units in JSON escapes, including paired surrogates.
                json.extend_from_slice(b"\\u");
                for shift in [12, 8, 4, 0] {
                    json.push(HEX[usize::from((unit >> shift) & 15)]);
                }
            }
        }
        let verified = reveal(&json);
        scrub(&mut json);
        if verified {
            return true;
        }
    }
    false
}

unsafe extern "C" fn pspkg_match(collection: *mut c_void, bytes: *const u8, length: usize) -> bool {
    // The scanner calls this synchronously with our live collection context.
    let collection = unsafe { &mut *collection.cast::<Collection<'_>>() };
    if collection.progress().1 {
        return true;
    }
    let memory = unsafe { slice::from_raw_parts(bytes, length) };
    let verified = scan_reveals(memory, |json| collection.reveal(json));
    if !verified {
        collection.fallback(memory);
    }
    verified
}

pub(super) fn scan_pspkg(
    page: &CStr,
    collection: &mut Collection<'_>,
    error: &mut Message,
) -> bool {
    let control = unsafe { orbit_browser_capture_control() };
    let mut fail = |message: &str| {
        set(&mut error.0, message.as_bytes());
        false
    };
    if control.native_dialog {
        if !await_dialog() {
            return fail(PSPKG_OPEN);
        }
    } else if unsafe { probe_browser_open(page.as_ptr()) } != 0 {
        return fail(PSPKG_BROWSER);
    }
    super::browser_session::lifecycle::capture_state(c"waiting-link", PSPKG_WAIT);

    let deadline = monotonic_ms() / 1000 + SESSION_SECONDS;
    let mut targets = Targets::new();
    let mut last_new = 0;
    let marker = collection.marker();
    let collection = ptr::from_mut(collection);
    let cancel = unsafe { control.cancel.as_ref() }.map(|cancel| &*cancel);
    let mut verified_at = monotonic_ms();
    let mut reader = browser_reader(pspkg_match, collection.cast(), REVEAL_SPAN);
    while active() && monotonic_ms() / 1000 < deadline && reader.remaining != 0 {
        // The browser's cookies become usable as soon as its check passes.
        if monotonic_ms() - verified_at >= VERIFIED_RETRY_MS {
            verified_at = monotonic_ms();
            if unsafe { (*collection).progress().0 == 0 }
                && unsafe { (*collection).try_verified(control.native_dialog, cancel) }
            {
                break;
            }
        }
        let Ok(count) = targets.refresh(&control, deadline, true) else {
            return fail(PSPKG_STATUS);
        };
        let mut progress = unsafe { (*collection).progress() };
        for target in &mut targets.targets[..count] {
            if !active() || reader.remaining == 0 || progress.1 {
                break;
            }
            reader.context = ptr::from_mut(target).cast();
            unsafe { probe_target_scan_slice(target, &mut reader, marker.as_ptr(), SCAN_SLICE) };
            let next = unsafe { (*collection).progress() };
            if next.0 > progress.0 {
                last_new = monotonic_ms();
            }
            progress = next;
        }
        unsafe {
            orbit_browser_pspkg_scan_stats(reader.attempted, count as u32, progress.0 as u32)
        };
        if progress.1 || (progress.0 != 0 && monotonic_ms() - last_new >= 1_500) {
            break;
        }
        delay();
    }
    true
}

#[cfg(test)]
mod seen_tests {
    use super::*;

    #[test]
    fn captures_only_provider_download_links_and_masks_identifiers() {
        // notes only links of the provider or page
        {
            let mut release = Release::empty();
            set(&mut release.source, b"akirabox");
            set(&mut release.browser_url, b"https://akirabox.to/N2p3D0r5p3Ma/file");
            assert!(related(&release, b"https://dl.akirabox.xyz/x/y"));
            assert!(related(&release, b"https://cdn.other.test/N2p3D0r5p3Ma/f"));
            assert!(!related(&release, b"https://akirabox.to/N2p3D0r5p3Ma/file"));
            assert!(!related(&release, b"https://akirabox.to/_next/static/a.js"));
            assert!(!related(&release, b"https://www.googletagmanager.com/gtag/js"));
        }
        // selected pspkg reveals preserve wide labels and skip unrelated text
        {
            let input = r#"{"success":true,"label":"龍♛🚀"}"#;
            let mut wide = vec![0xff];
            wide.extend(input.encode_utf16().flat_map(|value| value.to_le_bytes()));
            wide.extend_from_slice(&[0; 2]);
            assert!(scan_reveals(&wide, |json| json
                == br#"{"success":true,"label":"\u9f8d\u265b\ud83d\ude80"}"#));
            assert!(!scan_reveals(br#"{"success":false}"#, |_| panic!(
                "unrelated reply"
            )));
        }
        // shapes mask ids and query values
        {
            assert_eq!(
                shape(b"https://dl3.akirabox.to/download/N2p3D0r5p3Ma/GTA_VI.pkg?expires=123&sig=secret"),
                "https://dl3.akirabox.to/download/<12>/<name>.pkg?expires=&sig="
            );
            assert_eq!(shape(b"https://akirabox.to/api/x"), "https://akirabox.to/api/x");
        }
    }
}
