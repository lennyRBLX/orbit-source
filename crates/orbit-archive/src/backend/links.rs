// Pasted file links are checked off the HTTP thread and enter the normal queue.
// The batch retains host names and results. URLs are only kept until the worker
// finishes checking them, except for the URL saved with a successfully queued job.
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::{image_format::ImageFormat, pspkg::fixture_origin_allowed};

use super::{
    extract::copy_text,
    json::{self, Json},
    link_drive::{DriveIdentity, SignedUrl, with_drive_locked},
    link_worker::{SubmitError, Worker},
    provider_network::{Part, Url},
    queue::{InitialInstall, create_link_locked},
    queue_link::{job_can_replace_link, job_is_pasted_link, job_replace_link_locked},
    release::{Release, set, text},
    remote_metadata::{FileMetadata, Status},
    remote_release::hex,
    remote_url::browser_provider,
    remote_url::percent_decode,
    state_lock::OrbitLock,
    text::valid_text,
    transfer_probe::{LinkProbe, transfer_probe_link},
};

const MAX_LINKS: usize = 20;
const URL_CAPACITY: usize = 2048;
const FILENAME_LIMIT: usize = 150;
const DRIVE_MISSING: &CStr = /* i18n */ c"Reconnect the selected drive first.";
const STOPPING: &CStr = /* i18n */ c"Orbit is stopping. Nothing was added to Downloads.";
const JOB_MISSING: &CStr = /* i18n */ c"This download is no longer in Downloads.";
const INVALID_URL: &CStr = /* i18n */ c"Paste a download link that starts with https://.";
const STREAM_PKG_ONLY: &CStr = /* i18n */
    c"Only a single PKG file can be installed from its link.";

unsafe extern "C" {
    fn orbit_queue_stopping() -> bool;
    fn orbit_http_download_id(job: *const c_void) -> *const c_char;
    fn provider_content_filename(disposition: *const c_char, out: *mut c_char, cap: usize) -> bool;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn job_create_link_locked(
        release: *const Release,
        drive: *const c_void,
        etag: *const c_char,
        modified: *const c_char,
        torbox: bool,
        error: *mut c_char,
        cap: usize,
        job: *mut *mut c_void,
    ) -> c_int;
    fn random_hex(out: *mut c_char, bytes: usize);
    fn debrid_link_covered_locked(release: *const Release) -> bool;
    fn remote_pspkg_provider_metadata(
        url: *const c_char,
        cancel: Option<&AtomicBool>,
        metadata: *mut FileMetadata,
    ) -> bool;
    fn browser_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn browser_status() -> *mut Json;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn job_complete_provider_link_locked(
        job: *mut c_void,
        release: *const Release,
        etag: *const c_char,
        modified: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_browser_queue_storage_locked() -> *const c_void;
    fn orbit_browser_queue_record_locked(job: *const c_void);
    fn OPENSSL_cleanse(data: *mut c_void, length: usize);
    fn orbit_job_set_stream_install_locked(job: *mut c_void);
    fn orbit_job_clear_stream_install_locked(job: *mut c_void);
    fn package_platform_available(stream: bool) -> bool;
}

unsafe fn optional_str<'a>(value: *const c_char) -> &'a CStr {
    if value.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(value) }
    }
}

fn allowed_link(url: &CStr) -> Option<super::provider_network::Component> {
    let bytes = url.to_bytes();
    if bytes.is_empty()
        || bytes.len() >= URL_CAPACITY
        || !bytes.iter().all(|byte| (33..127).contains(byte))
    {
        return None;
    }
    let url = Url::parse(url, 0)?;
    let (scheme, host) = (url.part(Part::Scheme)?, url.part(Part::Host)?);
    if host.as_ref().is_empty() || !url.has_public_credentials_policy() {
        return None;
    }
    let allowed = if fixture_origin_allowed() {
        scheme.as_ref() == c"http" && host.as_ref() == c"127.0.0.1"
    } else {
        scheme.as_ref() == c"https"
    };
    allowed.then_some(host)
}

fn provider_page(url: &CStr) -> bool {
    matches!(
        browser_provider(url.to_bytes()).to_bytes(),
        b"vikingfile" | b"akirabox"
    )
}

pub(super) fn page_release(url: &CStr) -> Option<Release> {
    if allowed_link(url).is_none() || !provider_page(url) {
        return None;
    }
    let mut release = Release::empty();
    set(&mut release.id, &link_id(url));
    set(&mut release.source, b"link");
    set(&mut release.url, url.to_bytes());
    set(&mut release.browser_url, url.to_bytes());
    set(&mut release.title, b"Download from links");
    Some(release)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn link_url_allowed(url: *const c_char) -> bool {
    allowed_link(unsafe { optional_str(url) }).is_some()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn link_host(url: *const c_char, out: *mut c_char, cap: usize) {
    let url = unsafe { optional_str(url) };
    let host = Url::parse(url, 0).and_then(|url| url.part(Part::Host));
    let host = host.as_ref().map_or(c"", |host| host.as_ref());
    let bytes = if host.count_bytes() < cap {
        host.to_bytes()
    } else {
        b""
    };
    unsafe { copy_text(out, cap, bytes) };
}

fn path_name(url: &CStr) -> Option<Vec<u8>> {
    let path = Url::parse(url, 0)?.part(Part::Path)?;
    let leaf = path
        .as_ref()
        .to_bytes()
        .rsplit(|&byte| byte == b'/')
        .next()?;
    percent_decode(leaf, true, URL_CAPACITY).filter(|name| !name.is_empty())
}

fn clean_name(raw: &[u8], limit: usize) -> Vec<u8> {
    let leaf = raw
        .rsplit(|&byte| matches!(byte, b'/' | b'\\'))
        .next()
        .unwrap_or_default();
    let mut name = Vec::new();
    for byte in leaf
        .iter()
        .copied()
        .filter(|&byte| byte >= 32 && byte != 127)
    {
        let byte = if b"\"*:<>?|".contains(&byte) {
            b'_'
        } else {
            byte
        };
        if byte != b'.' || name.last() != Some(&b'.') {
            name.push(byte);
        }
        if name.len() == URL_CAPACITY - 1 {
            break;
        }
    }
    if !valid_text(&name) {
        for byte in &mut name {
            if !byte.is_ascii() {
                *byte = b'_';
            }
        }
    }

    let content = |byte: &u8| !matches!(byte, b' ' | b'.');
    let first = name.iter().position(content).unwrap_or(name.len());
    let end = name
        .iter()
        .rposition(content)
        .map_or(first, |last| last + 1);
    let name = &name[first..end];
    let limit = limit.min(FILENAME_LIMIT);
    if name.is_empty() {
        return b"download"[..limit.min(b"download".len())].to_vec();
    }
    if name.len() <= limit {
        return name.to_vec();
    }
    let extension = name
        .iter()
        .rposition(|&byte| byte == b'.')
        .filter(|&dot| dot != 0 && name.len() - dot <= limit.min(16))
        .map_or(&[][..], |dot| &name[dot..]);
    let mut keep = limit - extension.len();
    while keep > 0 && name[keep] & 0xc0 == 0x80 {
        keep -= 1;
    }
    [&name[..keep], extension].concat()
}

fn filename(disposition: &CStr, final_url: &CStr, url: &CStr, limit: usize) -> Vec<u8> {
    if !disposition.is_empty() {
        let mut name = [0; URL_CAPACITY];
        if unsafe { provider_content_filename(disposition.as_ptr(), name.as_mut_ptr(), name.len()) }
        {
            return clean_name(text(&name).to_bytes(), limit);
        }
    }
    let name = path_name(final_url)
        .or_else(|| path_name(url))
        .unwrap_or_default();
    clean_name(&name, limit)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn link_filename(
    disposition: *const c_char,
    final_url: *const c_char,
    url: *const c_char,
    out: *mut c_char,
    cap: usize,
) {
    let name = filename(
        unsafe { optional_str(disposition) },
        unsafe { optional_str(final_url) },
        unsafe { optional_str(url) },
        cap.saturating_sub(1),
    );
    unsafe { copy_text(out, cap, &name) };
}

fn has_extension(name: &[u8], extension: &[u8]) -> bool {
    name.len() > extension.len()
        && name[name.len() - extension.len()..].eq_ignore_ascii_case(extension)
}

fn rar_part(name: &[u8]) -> bool {
    let stem = &name[..name.len() - 4];
    let digits = stem
        .iter()
        .rev()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let end = stem.len() - digits;
    digits != 0
        && end
            .checked_sub(5)
            .is_some_and(|start| stem[start..end].eq_ignore_ascii_case(b".part"))
}

fn classification(name: &[u8]) -> (&'static CStr, &'static CStr) {
    let compression = if has_extension(name, b".rar") && !rar_part(name) {
        c"rar"
    } else if has_extension(name, b".zip") {
        c"zip"
    } else if has_extension(name, b".7z") {
        c"7z"
    } else {
        c""
    };
    let format = if !compression.is_empty() {
        c"Unknown"
    } else if let Some(image) = ImageFormat::from_filename(name) {
        image.name()
    } else if has_extension(name, b".pkg") {
        c"PKG"
    } else if has_extension(name, b".fpkg") {
        c"FPKG"
    } else {
        c"File"
    };
    (compression, format)
}

/// The PS5 installer reads one PKG file in ranges; archives and other files can't be fed to it.
fn stream_installable(release: &Release) -> bool {
    matches!(text(&release.format).to_bytes(), b"PKG" | b"FPKG") && release.compression[0] == 0
}

fn classify_release(release: &mut Release) {
    let (compression, format) = classification(text(&release.filename).to_bytes());
    set(&mut release.compression, compression.to_bytes());
    set(&mut release.format, format.to_bytes());
    release.archive_unverified = !compression.is_empty();
}

pub(super) fn probe_captured(
    release: &mut Release,
    cancel: &AtomicBool,
    etag: &mut [c_char; 256],
    modified: &mut [c_char; 128],
    error: &mut [c_char; 256],
) -> bool {
    if !unsafe { provider_capture_url(release, release.url.as_ptr()) } {
        set(
            error,
            b"This file does not belong to the selected provider page.",
        );
        return false;
    }
    let mut probe = Probe(unsafe { std::mem::zeroed() });
    if unsafe {
        transfer_probe_link(
            release,
            cancel,
            &mut probe.0,
            error.as_mut_ptr(),
            error.len(),
        )
    } != 0
    {
        return false;
    }
    let name = super::providers::link_page_signed_filename(text(&release.url), FILENAME_LIMIT)
        .map(|name| clean_name(&name, FILENAME_LIMIT))
        .unwrap_or_else(|| {
            filename(
                text(&probe.0.disposition),
                text(&probe.0.final_url),
                text(&release.url),
                FILENAME_LIMIT,
            )
        });
    set(&mut release.filename, &name);
    set(&mut release.title, &name);
    release.size = probe.0.size;
    classify_release(release);
    *etag = probe.0.etag;
    *modified = probe.0.modified;
    true
}

pub(super) fn commit_captured(
    release: &Release,
    queued: &CStr,
    etag: &CStr,
    modified: &CStr,
    error: &mut [c_char; 256],
) -> c_int {
    let mut job = if queued.is_empty() {
        ptr::null_mut()
    } else {
        unsafe { job_find(queued.as_ptr()) }
    };
    let code = if queued.is_empty() {
        unsafe {
            job_create_link_locked(
                release,
                orbit_browser_queue_storage_locked(),
                etag.as_ptr(),
                modified.as_ptr(),
                false,
                error.as_mut_ptr(),
                error.len(),
                &mut job,
            )
        }
    } else {
        unsafe {
            job_complete_provider_link_locked(
                job,
                release,
                etag.as_ptr(),
                modified.as_ptr(),
                error.as_mut_ptr(),
                error.len(),
            )
        }
    };
    if matches!(code, 200 | 201) {
        unsafe { orbit_browser_queue_record_locked(job) };
    }
    code
}

#[unsafe(no_mangle)]
unsafe extern "C" fn link_kind(release: *mut Release) {
    classify_release(unsafe { &mut *release });
}

fn valid_release(release: &Release) -> bool {
    let Some(hash) = release.id().to_bytes().strip_prefix(b"link-") else {
        return false;
    };
    let name = text(&release.filename).to_bytes();
    let title = text(&release.title).to_bytes();
    if text(&release.source) != c"link"
        || hash.len() != 16
        || !hash
            .iter()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        || allowed_link(text(&release.url)).is_none()
        || title.is_empty()
        || !valid_text(title)
        || name.is_empty()
        || name.len() > FILENAME_LIMIT
        || (release.size < 1 && release.browser_url[0] == 0)
        || [
            release.title_id[0],
            release.game_id[0],
            release.platform[0],
            release.sha256[0],
            release.addon_id[0],
            release.base_game_id[0],
            release.base_title[0],
            release.addon_type[0],
            release.content_id[0],
            release.requirements[0],
            release.content_format[0],
            release.asset_compression[0],
            release.archive_password[0],
        ]
        .iter()
        .any(|&byte| byte != 0)
        || release.extracted_size != 0
        || clean_name(name, FILENAME_LIMIT) != name
    {
        return false;
    }
    if release.browser_url[0] != 0 {
        let page = text(&release.browser_url);
        if !provider_page(page)
            || allowed_link(page).is_none()
            || (text(&release.url) != page
                && !super::providers::link_page_capture(release, text(&release.url)))
        {
            return false;
        }
    }
    let (compression, format) = classification(name);
    // Earlier queues used the generic File label for these image and package extensions.
    let old_format = text(&release.format);
    let legacy =
        old_format == c"File" && matches!(format.to_bytes(), b"FFPKG" | b"FFPFS" | b"FPKG");
    compression == text(&release.compression)
        && (legacy || format == old_format)
        && release.archive_unverified == !compression.is_empty()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn link_release_valid(release: *const Release) -> bool {
    unsafe { release.as_ref() }.is_some_and(valid_release)
}

fn link_id(url: &CStr) -> Vec<u8> {
    let mut id = b"link-".to_vec();
    hex(&Sha256::digest(url.to_bytes())[..8], &mut id);
    id
}

fn cleanse(bytes: &mut [c_char]) {
    unsafe { OPENSSL_cleanse(bytes.as_mut_ptr().cast(), bytes.len()) };
}

struct Candidate(Release);
impl Drop for Candidate {
    fn drop(&mut self) {
        cleanse(&mut self.0.url);
    }
}

struct Probe(LinkProbe);
impl Drop for Probe {
    fn drop(&mut self) {
        cleanse(&mut self.0.final_url);
    }
}

#[derive(Clone, Copy)]
struct Item {
    host: [c_char; 128],
    filename: [c_char; 160],
    state: &'static CStr,
    message: [c_char; 256],
    job: [c_char; 24],
}

impl Item {
    const EMPTY: Self = Self {
        host: [0; 128],
        filename: [0; 160],
        state: c"waiting",
        message: [0; 256],
        job: [0; 24],
    };

    fn report(&mut self, state: &'static CStr, message: &CStr) {
        self.state = state;
        set(&mut self.message, message.to_bytes());
    }

    fn json(&self) -> *mut Json {
        let item = unsafe { json::cJSON_CreateObject() };
        for (key, value) in [
            (c"host", text(&self.host)),
            (c"filename", text(&self.filename)),
            (c"state", self.state),
            (c"message", text(&self.message)),
            (c"jobId", text(&self.job)),
        ] {
            unsafe { json::add_text(item, key, value) };
        }
        item
    }
}

#[derive(Clone, Copy)]
struct Batch {
    id: [c_char; 33],
    replace: [c_char; 24],
    items: [Item; MAX_LINKS],
    count: usize,
}

impl Batch {
    const EMPTY: Self = Self {
        id: [0; 33],
        replace: [0; 24],
        items: [Item::EMPTY; MAX_LINKS],
        count: 0,
    };
}

enum Target {
    Drive([c_char; 24], DriveIdentity),
    Replace([c_char; 24]),
}

struct Request {
    batch: Batch,
    target: Target,
    urls: Vec<SignedUrl>,
    /// How each file reaches the PS5 installer.
    install: Install,
}

/// `Default` installs single PKG files from their link when ShadowMountPlus
/// can; `Download` always saves the file; `Stream` requires installing from the link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Install {
    Default,
    Download,
    Stream,
}

static WORKER: Worker<Request, Batch> = Worker::new(Batch::EMPTY);

fn add(
    target: &Target,
    release: &Release,
    probe: &LinkProbe,
    torbox: bool,
    install: Install,
    error: &mut [c_char],
) -> *mut c_void {
    match target {
        Target::Replace(id) => {
            let job = unsafe { job_find(id.as_ptr()) };
            if job.is_null() {
                set(error, JOB_MISSING.to_bytes());
                return ptr::null_mut();
            }
            let code = unsafe {
                job_replace_link_locked(
                    job,
                    release,
                    probe.etag.as_ptr(),
                    probe.modified.as_ptr(),
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
            if code == 200 { job } else { ptr::null_mut() }
        }
        Target::Drive(id, previous) => {
            let result = with_drive_locked(text(id), |drive, identity| {
                if *previous != identity {
                    return None;
                }
                let mut job = ptr::null_mut();
                let code = unsafe {
                    create_link_locked(
                        release,
                        drive,
                        probe.etag.as_ptr(),
                        probe.modified.as_ptr(),
                        torbox,
                        InitialInstall {
                            stream: (install != Install::Default)
                                .then_some(install == Install::Stream),
                            after: None,
                        },
                        error.as_mut_ptr(),
                        error.len(),
                        &mut job,
                    )
                };
                Some(if matches!(code, 200 | 201) {
                    job
                } else {
                    ptr::null_mut()
                })
            });
            result.flatten().unwrap_or_else(|| {
                set(error, DRIVE_MISSING.to_bytes());
                ptr::null_mut()
            })
        }
    }
}

fn try_torbox_page(
    item: &mut Item,
    page: &CStr,
    target: &Target,
    install: Install,
    cancel: &AtomicBool,
) -> bool {
    let Target::Drive(_, _) = target else {
        return false;
    };
    let Some(mut release) = page_release(page).map(Candidate) else {
        return false;
    };
    let covered = {
        let _lock = OrbitLock::acquire();
        unsafe { debrid_link_covered_locked(&release.0) }
    };
    if !covered || cancel.load(Ordering::SeqCst) {
        return false;
    }
    let mut metadata = FileMetadata::EMPTY;
    if !unsafe { remote_pspkg_provider_metadata(page.as_ptr(), Some(cancel), &mut metadata) }
        || metadata.filename[0] == 0
        || metadata.status == Status::Unsupported
    {
        return false;
    }
    let name = clean_name(text(&metadata.filename).to_bytes(), FILENAME_LIMIT);
    if name == b"download" || name.is_empty() {
        return false;
    }
    set(&mut release.0.filename, &name);
    set(&mut release.0.title, &name);
    // TorBox supplies an exact size before transfer. Page sizes may be rounded.
    release.0.size = if metadata.exact { metadata.size } else { 0 };
    classify_release(&mut release.0);
    if !valid_release(&release.0) {
        return false;
    }
    let probe = Probe(unsafe { std::mem::zeroed() });
    let mut error = [0; 256];
    let job = {
        let _lock = OrbitLock::acquire();
        if unsafe { orbit_queue_stopping() } || cancel.load(Ordering::SeqCst) {
            ptr::null_mut()
        } else {
            add(target, &release.0, &probe.0, true, install, &mut error)
        }
    };
    if job.is_null() {
        return false;
    }
    let id = unsafe { CStr::from_ptr(orbit_http_download_id(job)) };
    set(&mut item.job, id.to_bytes());
    set(&mut item.filename, &name);
    item.report(c"queued", /* i18n */ c"Added to Downloads via TorBox.");
    true
}

fn browser_page(item: &mut Item, page: &CStr, target: &Target, cancel: &AtomicBool) {
    let Target::Drive(storage, _) = target else {
        item.report(
            c"failed",
            /* i18n */ c"Paste a fresh direct file link for this download.",
        );
        return;
    };
    let request = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::add_text(request, c"action", c"link");
        json::add_text(request, c"url", page);
        json::add_text(request, c"storageId", text(storage));
        json::add_text(request, c"returnTarget", c"browser");
    }
    let mut error = [0; 256];
    let code = unsafe { browser_action(request, error.as_mut_ptr(), error.len()) };
    unsafe { json::cJSON_Delete(request) };
    if code != 202 {
        item.report(c"failed", text(&error));
        return;
    }
    let started = unsafe { browser_status() };
    let session = unsafe { json::text(started, c"id") }.to_owned();
    unsafe { json::cJSON_Delete(started) };
    item.report(
        c"checking",
        /* i18n */ c"Complete provider verification if shown, then wait.",
    );
    for _ in 0..1_800 {
        if cancel.load(Ordering::SeqCst) {
            item.report(c"failed", STOPPING);
            return;
        }
        thread::sleep(Duration::from_millis(100));
        let status = unsafe { browser_status() };
        let same = session == unsafe { json::text(status, c"id") };
        let state = unsafe { json::text(status, c"state") }.to_owned();
        let message = unsafe { json::text(status, c"message") }.to_owned();
        let job = unsafe { json::text(status, c"jobId") }.to_owned();
        unsafe { json::cJSON_Delete(status) };
        if !same {
            item.report(
                c"failed",
                /* i18n */ c"Provider verification changed. Try this link again.",
            );
            return;
        }
        if state == c"queued" {
            set(&mut item.job, job.to_bytes());
            item.report(c"queued", /* i18n */ c"Added to Downloads.");
            return;
        }
        if matches!(state.to_bytes(), b"failed" | b"cancelled") {
            item.report(c"failed", &message);
            return;
        }
    }
    item.report(
        c"failed",
        /* i18n */ c"Provider verification timed out. Try this link again.",
    );
}

fn check(item: &mut Item, url: SignedUrl, target: &Target, install: Install, cancel: &AtomicBool) {
    let stream = install == Install::Stream;
    let mut release = Candidate(Release::empty());
    release.0.url.copy_from_slice(&url.0);
    drop(url);
    if provider_page(text(&release.0.url)) {
        if stream {
            item.report(
                c"failed",
                /* i18n */ c"Paste the direct file link to install from it.",
            );
            return;
        }
        let page = text(&release.0.url).to_owned();
        if !try_torbox_page(item, &page, target, install, cancel) {
            browser_page(item, &page, target, cancel);
        }
        return;
    }
    set(&mut release.0.source, b"link");
    set(&mut release.0.id, b"link-check");
    let mut error = [0; 256];
    let mut output = MaybeUninit::uninit();
    let invalid = unsafe {
        transfer_probe_link(
            &mut release.0,
            cancel,
            output.as_mut_ptr(),
            error.as_mut_ptr(),
            error.len(),
        ) != 0
    };
    // The probe initializes its result before any validation or network step.
    let mut probe = Probe(unsafe { output.assume_init() });
    if !invalid {
        let name = filename(
            text(&probe.0.disposition),
            text(&probe.0.final_url),
            text(&release.0.url),
            FILENAME_LIMIT,
        );
        set(&mut release.0.filename, &name);
        set(&mut release.0.title, &name);
        release.0.size = probe.0.size;
        classify_release(&mut release.0);
        let id = link_id(text(&release.0.url));
        set(&mut release.0.id, &id);
        set(&mut item.filename, &name);
    }
    cleanse(&mut probe.0.final_url);

    let _lock = OrbitLock::acquire();
    let job = if unsafe { orbit_queue_stopping() } || cancel.load(Ordering::SeqCst) {
        set(&mut error, STOPPING.to_bytes());
        ptr::null_mut()
    } else if invalid {
        if error[0] == 0 {
            set(
                &mut error,
                /* i18n */ c"This link didn't give Orbit a file.".to_bytes(),
            );
        }
        ptr::null_mut()
    } else if stream && !stream_installable(&release.0) {
        set(&mut error, STREAM_PKG_ONLY.to_bytes());
        ptr::null_mut()
    } else {
        let job = add(target, &release.0, &probe.0, false, install, &mut error);
        // Replacements update an existing job and retain their separate save.
        if matches!(target, Target::Replace(_)) && !job.is_null() {
            if stream {
                unsafe { orbit_job_set_stream_install_locked(job) };
            } else if install == Install::Download {
                unsafe { orbit_job_clear_stream_install_locked(job) };
            }
        }
        job
    };
    if job.is_null() {
        item.report(c"failed", text(&error));
    } else {
        let id = unsafe { CStr::from_ptr(orbit_http_download_id(job)) };
        set(&mut item.job, id.to_bytes());
        let message = if matches!(target, Target::Replace(_)) {
            /* i18n */
            c"Link replaced. The download continues."
        } else {
            /* i18n */
            c"Added to Downloads."
        };
        item.report(c"queued", message);
    }
}

fn run(request: Request, cancel: &AtomicBool) -> Batch {
    let mut batch = request.batch;
    for (index, url) in request.urls.into_iter().enumerate() {
        let item = &mut batch.items[index];
        if cancel.load(Ordering::SeqCst) {
            item.report(c"failed", STOPPING);
            continue;
        }
        item.report(c"checking", /* i18n */ c"Checking the file…");
        WORKER.update(|status| status.items[index] = *item);
        check(item, url, &request.target, request.install, cancel);
        WORKER.update(|status| status.items[index] = *item);
    }
    batch
}

#[unsafe(no_mangle)]
extern "C" fn links_start() -> c_int {
    WORKER.start(run)
}

#[unsafe(no_mangle)]
extern "C" fn links_stop() {
    WORKER.stop();
}

#[unsafe(no_mangle)]
extern "C" fn links_busy() -> bool {
    WORKER.status().1
}

struct Reply {
    error: *mut c_char,
    cap: usize,
}
impl Reply {
    fn fail(&self, code: c_int, message: &[u8]) -> c_int {
        unsafe { copy_text(self.error, self.cap, message) };
        code
    }

    fn submit(
        &self,
        target: Target,
        links: Vec<(&CStr, [c_char; 128])>,
        install: Install,
    ) -> c_int {
        let submitted = WORKER.submit(|| {
            let mut batch = Batch {
                count: links.len(),
                ..Batch::EMPTY
            };
            unsafe { random_hex(batch.id.as_mut_ptr(), 16) };
            if let Target::Replace(id) = target {
                batch.replace = id;
            }
            let urls = links
                .into_iter()
                .zip(&mut batch.items)
                .map(|((url, host), item)| {
                    item.host = host;
                    let mut signed = SignedUrl([0; URL_CAPACITY]);
                    set(&mut signed.0, url.to_bytes());
                    signed
                })
                .collect();
            (
                Request {
                    batch,
                    target,
                    urls,
                    install,
                },
                batch,
            )
        });
        match submitted {
            Ok(()) => 202,
            Err(SubmitError::Unavailable) => self.fail(
                503,
                /* i18n */
                c"Orbit can't check links right now. Restart Orbit, then try again.".to_bytes(),
            ),
            Err(SubmitError::Busy) => self.fail(
                409,
                /* i18n */
                c"Orbit is still checking your last links. Try again when it finishes.".to_bytes(),
            ),
        }
    }
}

fn host_field(host: &CStr) -> [c_char; 128] {
    let mut field = [0; 128];
    if host.count_bytes() < field.len() {
        set(&mut field, host.to_bytes());
    }
    field
}

#[unsafe(no_mangle)]
unsafe extern "C" fn links_request(input: *const Json, error: *mut c_char, cap: usize) -> c_int {
    let reply = Reply { error, cap };
    let install = match unsafe { json::text(input, c"install") }.to_bytes() {
        b"" => Install::Default,
        b"download" => Install::Download,
        b"stream" => Install::Stream,
        _ => {
            return reply.fail(
                400,
                /* i18n */ c"Choose download or stream installation.".to_bytes(),
            );
        }
    };
    if install == Install::Stream && !unsafe { package_platform_available(true) } {
        return reply.fail(
            409,
            /* i18n */
            c"Enable the local API on a ShadowMountPlus version that supports installing from a link."
                .to_bytes(),
        );
    }
    let urls = unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"urls".as_ptr()) };
    let count = if unsafe { json::cJSON_IsArray(urls) } != 0 {
        (unsafe { json::cJSON_GetArraySize(urls) }) as usize
    } else {
        0
    };
    if count == 0 {
        return reply.fail(400, /* i18n */ c"Paste at least one link.".to_bytes());
    }
    if count > MAX_LINKS {
        return reply.fail(
            400,
            /* i18n */ c"Add up to 20 links at a time.".to_bytes(),
        );
    }
    let mut links = Vec::<(&CStr, [c_char; 128])>::with_capacity(count);
    for (position, entry) in unsafe { json::children(urls) }.enumerate() {
        let value = unsafe { optional_str(json::cJSON_GetStringValue(entry)) };
        let Some(host) = allowed_link(value) else {
            return reply.fail(
                400,
                format!(
                    "Link {} isn't a download link that starts with https://.",
                    position + 1
                )
                .as_bytes(),
            );
        };
        if let Some(previous) = links.iter().position(|(url, _)| *url == value) {
            return reply.fail(
                400,
                format!(
                    "Link {} is the same as link {}.",
                    position + 1,
                    previous + 1
                )
                .as_bytes(),
            );
        }
        links.push((value, host_field(host.as_ref())));
    }
    let drive = unsafe { json::text(input, c"storageId") };
    let identity = {
        let _lock = OrbitLock::acquire();
        with_drive_locked(drive, |_, identity| identity)
    };
    let Some(identity) = identity else {
        return reply.fail(409, DRIVE_MISSING.to_bytes());
    };
    let mut id = [0; 24];
    set(&mut id, drive.to_bytes());
    reply.submit(Target::Drive(id, identity), links, install)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn links_replace_request(
    job_id: *const c_char,
    input: *const Json,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let reply = Reply { error, cap };
    let url = unsafe { json::text(input, c"url") };
    let Some(host) = allowed_link(url) else {
        return reply.fail(400, INVALID_URL.to_bytes());
    };
    let mut id = [0; 24];
    {
        let _lock = OrbitLock::acquire();
        let job = unsafe { job_find(job_id) };
        if job.is_null() {
            return reply.fail(404, JOB_MISSING.to_bytes());
        }
        if !unsafe { job_is_pasted_link(job) } {
            return reply.fail(
                400,
                /* i18n */
                c"Only downloads you added from a link can take a new link.".to_bytes(),
            );
        }
        if !unsafe { job_can_replace_link(job) } {
            return reply.fail(
                409,
                /* i18n */ c"Pause the download first, or wait until it stops.".to_bytes(),
            );
        }
        let job = unsafe { CStr::from_ptr(orbit_http_download_id(job)) };
        set(&mut id, job.to_bytes());
    }
    reply.submit(
        Target::Replace(id),
        vec![(url, host_field(host.as_ref()))],
        Install::Download,
    )
}

#[unsafe(no_mangle)]
extern "C" fn links_status() -> *mut Json {
    let (batch, checking) = WORKER.status();
    let state = if checking {
        c"checking"
    } else if batch.count == 0 {
        c"idle"
    } else {
        c"done"
    };
    let reply = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::add_text(reply, c"id", text(&batch.id));
        json::add_text(reply, c"state", state);
        json::add_text(reply, c"replaceJobId", text(&batch.replace));
    }
    let items = unsafe { json::cJSON_AddArrayToObject(reply, c"items".as_ptr()) };
    for item in &batch.items[..batch.count] {
        let row = item.json();
        if unsafe { json::cJSON_AddItemToArray(items, row) } == 0 {
            unsafe { json::cJSON_Delete(row) };
            break;
        }
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_keep_their_identity_and_clean_exfat_names() {
        // preserves parts images and persisted link ids
        {
            assert_eq!(classification(b"game.PART02.RAR"), (c"", c"File"));
            assert_eq!(classification(b"game.rar"), (c"rar", c"Unknown"));
            assert_eq!(classification(b"game.ffpfs"), (c"", c"FFPFS"));
            assert_eq!(classification(b"game.fpkg"), (c"", c"FPKG"));
            assert_eq!(
                link_id(c"https://example.com/file.pkg"),
                b"link-2cfd9055038bd277"
            );
        }
        // provider pages keep a valid link identity for torbox and direct fallback
        {
            for page in [
                c"https://vik1ngf1le.online/f/kktIQt2AM6",
                c"https://akirabox.to/k0emb954lGVb/file",
            ] {
                let mut release = page_release(page).expect("supported provider page");
                set(&mut release.filename, b"CODENAME-VICE-Compressed.7z");
                set(&mut release.title, b"CODENAME-VICE-Compressed.7z");
                classify_release(&mut release);
                assert!(valid_release(&release));
                assert_eq!(release.size, 0);
            }
            assert!(page_release(c"https://example.com/f/kktIQt2AM6").is_none());
            assert!(page_release(c"https://akirabox.to/k0emb954lGVb/file#bad").is_none());
        }
        // cleans exfat names and shortens at utf8 boundaries
        {
            assert_eq!(
                clean_name(b"foo/bar\\..  exam..ple:*?.ZIP. ", 150),
                b"exam.ple___.ZIP"
            );
            let name = format!("{}.rar", "é".repeat(100));
            let shortened = clean_name(name.as_bytes(), FILENAME_LIMIT);
            assert_eq!(shortened.len(), FILENAME_LIMIT);
            assert!(std::str::from_utf8(&shortened).unwrap().ends_with(".rar"));
            assert_eq!(clean_name(b"game.rar", 2), b"ga");
        }
    }
}
