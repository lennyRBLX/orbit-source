// Pasted file links are checked off the HTTP thread and enter the normal queue.
// The batch retains host names and results. URLs are only kept until the worker
// finishes checking them, except for the URL saved with a successfully queued job.
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};

use crate::{image_format::ImageFormat, pspkg::fixture_origin_allowed};

use super::{
    extract::copy_text,
    json::{self, Json},
    provider_network::{Part, Url},
    queue_link::{job_can_replace_link, job_is_pasted_link, job_replace_link_locked},
    release::{Release, set, text},
    remote_release::hex,
    remote_url::percent_decode,
    state_lock::OrbitLock,
    text::valid_text,
    transfer_probe::{LinkProbe, transfer_probe_link},
    zero_link::{DriveIdentity, SignedUrl, with_drive_locked},
    zero_worker::{SubmitError, Worker},
};

const MAX_LINKS: usize = 20;
const URL_CAPACITY: usize = 2048;
const FILENAME_LIMIT: usize = 150;
const DRIVE_MISSING: &CStr = /* i18n */ c"Reconnect the selected drive first.";
const STOPPING: &CStr = /* i18n */ c"Orbit is stopping. Nothing was added to Downloads.";
const JOB_MISSING: &CStr = /* i18n */ c"This download is no longer in Downloads.";
const INVALID_URL: &CStr = /* i18n */ c"Paste a download link that starts with https://.";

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
        error: *mut c_char,
        cap: usize,
        job: *mut *mut c_void,
    ) -> c_int;
    fn random_hex(out: *mut c_char, bytes: usize);
    fn OPENSSL_cleanse(data: *mut c_void, length: usize);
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

fn classify_release(release: &mut Release) {
    let (compression, format) = classification(text(&release.filename).to_bytes());
    set(&mut release.compression, compression.to_bytes());
    set(&mut release.format, format.to_bytes());
    release.archive_unverified = !compression.is_empty();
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
        || release.size < 1
        || [
            release.title_id[0],
            release.game_id[0],
            release.platform[0],
            release.sha256[0],
            release.browser_url[0],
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
}

static WORKER: Worker<Request, Batch> = Worker::new(Batch::EMPTY);

fn add(target: &Target, release: &Release, probe: &LinkProbe, error: &mut [c_char]) -> *mut c_void {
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
                    job_create_link_locked(
                        release,
                        drive,
                        probe.etag.as_ptr(),
                        probe.modified.as_ptr(),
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

fn check(item: &mut Item, url: SignedUrl, target: &Target, cancel: &AtomicBool) {
    let mut release = Candidate(Release::empty());
    release.0.url.copy_from_slice(&url.0);
    drop(url);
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
    } else {
        add(target, &release.0, &probe.0, &mut error)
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
        check(item, url, &request.target, cancel);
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

    fn submit(&self, target: Target, links: Vec<(&CStr, [c_char; 128])>) -> c_int {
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
    reply.submit(Target::Drive(id, identity), links)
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
    reply.submit(Target::Replace(id), vec![(url, host_field(host.as_ref()))])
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
    fn cleans_exfat_names_and_shortens_at_utf8_boundaries() {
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

    #[test]
    fn preserves_parts_images_and_persisted_link_ids() {
        assert_eq!(classification(b"game.PART02.RAR"), (c"", c"File"));
        assert_eq!(classification(b"game.rar"), (c"rar", c"Unknown"));
        assert_eq!(classification(b"game.ffpfs"), (c"", c"FFPFS"));
        assert_eq!(classification(b"game.fpkg"), (c"", c"FPKG"));
        assert_eq!(
            link_id(c"https://example.com/file.pkg"),
            b"link-2cfd9055038bd277"
        );
    }
}
