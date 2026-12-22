use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;
use std::time::Duration;

use super::{
    download_policy::download_connections,
    fs,
    package_stream::{self, Outcome},
    queue::range_boundary,
    release::{Release, set, text},
    remote_metadata::now,
    state_lock::OrbitLock,
    transfer_curl::{Easy, Headers, orbit_transfer_head},
    transfer_disk::{orbit_transfer_open_partial, orbit_transfer_verify_and_publish},
    transfer_finish::{
        DEBRID_PROCESSING, DEBRID_READY, DEBRID_TRANSIENT, DEBRID_UNTRIED, Finish,
        orbit_transfer_finish,
    },
    transfer_http::{Response, page_content, strong_etag},
    transfer_mirror::orbit_transfer_prepare_mirror,
    transfer_probe::orbit_transfer_range_support,
    transfer_ranges::orbit_transfer_run_ranges,
    transfer_writer::{transfer_writer_failed, transfer_writer_finish},
};

type Job = c_void;
type Transfer = c_void;

const WRITE_ERROR: c_uint = 23;
const PARALLEL_MIN: i64 = 32 * 1024 * 1024;
const MAX_SIZE: i64 = 9_007_199_254_740_991;
/// Bytes an interrupted link installation must have reached for its retry
/// not to count against the retry limit. Large enough that a provider which
/// always cuts downloads at the same small size still runs out of retries.
const RESTART_PROGRESS: i64 = 4 * 1024 * 1024 * 1024;

#[repr(C)]
pub(super) struct Frame {
    pub(super) release: *mut Release,
    pub(super) response: *mut Response,
    pub(super) writer: *mut *mut c_void,
    pub(super) fd: *const c_int,
    pub(super) offset: *const i64,
    pub(super) connections: *mut c_uint,
    pub(super) stalled: *mut bool,
    pub(super) limit: *mut i64,
    pub(super) debrid_retries: c_uint,
    pub(super) debrid_delay: c_uint,
}

#[repr(C)]
struct JobState {
    original: *const Release,
    etag: *const c_char,
    modified: *const c_char,
    storage_id: *const c_char,
    root: *const c_char,
    attempts: c_uint,
    connections: c_uint,
    ranges: c_uint,
    archive_ready: bool,
    segmented: bool,
    has_mirror: bool,
    first_mirror: bool,
    replacement: bool,
    torbox: bool,
    allow_test: bool,
}

impl JobState {
    fn prepare_mirror(&self) -> bool {
        self.has_mirror
            || self.first_mirror
            || (self.replacement && unsafe { (*self.original).remote_page })
    }

    fn usb(&self) -> bool {
        if self.allow_test
            && std::env::var_os("ORBIT_TEST_USB_STORAGE").is_some_and(|value| value == "1")
        {
            return true;
        }
        let id = unsafe { CStr::from_ptr(self.storage_id) }.to_bytes();
        let root = unsafe { CStr::from_ptr(self.root) }.to_bytes();
        usb_mount(id, root)
    }
}

fn usb_mount(id: &[u8], root: &[u8]) -> bool {
    matches!(id, [b'u', b's', b'b', port @ b'0'..=b'7']
        if root.strip_prefix(b"/mnt/usb") == Some(&[*port]))
}

#[repr(C)]
struct TorboxState {
    retries: *mut c_uint,
    started: bool,
}

unsafe extern "C" {
    fn orbit_transfer_frame(transfer: *mut Transfer) -> Frame;
    fn orbit_transfer_attempt_state_locked(job: *mut Job) -> JobState;
    fn orbit_transfer_rebind_locked(job: *mut Job);
    fn orbit_transfer_set_connections_locked(job: *mut Job, connections: c_uint);
    fn orbit_transfer_fetch_size_locked(transfer: *mut Transfer, length: i64) -> c_int;
    fn orbit_transfer_save_identity_locked(
        job: *mut Job,
        offset: i64,
        etag: *const c_char,
        modified: *const c_char,
    ) -> c_int;
    fn orbit_transfer_save_layout_locked(transfer: *mut Transfer, count: c_uint) -> c_int;
    fn orbit_transfer_start_writer(transfer: *mut Transfer) -> bool;
    fn orbit_transfer_controlled(transfer: *mut Transfer) -> bool;
    fn orbit_transfer_torbox_state_locked(job: *mut Job) -> TorboxState;
    fn orbit_transfer_delivery_phase_locked(job: *mut Job, phase: *const c_char);
    fn debrid_resolve(
        job: *mut Job,
        route: *const Release,
        resolved: *mut Release,
        retry_at: *mut libc::time_t,
        error: *mut c_char,
        capacity: usize,
    ) -> c_uint;
    fn storage_matches(job: *const Job) -> bool;
    fn orbit_transfer_stream_install_locked(job: *const Job) -> bool;
    fn orbit_job_clear_stream_install_locked(job: *mut Job);
    fn orbit_transfer_reset_partial_locked(job: *mut Job) -> c_int;
    fn orbit_transfer_set_received_locked(job: *mut Job, bytes: i64);
    fn orbit_transfer_received_locked(job: *const Job) -> i64;
    fn orbit_transfer_reset_attempts_locked(job: *mut Job);
    fn provider_browser_source(source: *const c_char) -> bool;
    fn curl_easy_strerror(result: c_uint) -> *const c_char;
}

// A fallback is local to one call to run(). The partial-file checks still
// happen before any use of this result and may clear saved validators.
struct Fallback {
    resolved: bool,
    checked: Option<CheckedSource>,
}

struct CheckedSource {
    url: Vec<u8>,
    source: CString,
    size: i64,
    etag: CString,
    modified: CString,
    gated: bool,
    ranges: c_int,
}

impl Drop for CheckedSource {
    fn drop(&mut self) {
        super::private_state::scrub(&mut self.url);
    }
}

impl CheckedSource {
    fn matches(&self, attempt: &Attempt, state: &JobState, gated: bool) -> bool {
        let release = unsafe { &*attempt.frame.release };
        let response = unsafe { &*attempt.frame.response };
        let etag = unsafe { CStr::from_ptr(state.etag) };
        let modified = unsafe { CStr::from_ptr(state.modified) };
        !state.segmented
            && state.ranges == 0
            && unsafe { *attempt.frame.offset } == 0
            && !super::transfer_curl::has_storage_redirect(attempt.transfer)
            && self.gated == gated
            && self.size == release.size
            && self.size == response.length
            && self.source.as_c_str() == attempt.source()
            && self.url == text(&release.url).to_bytes()
            && self.etag.as_c_str() == text(&response.etag)
            && self.modified.as_c_str() == text(&response.modified)
            && (etag.is_empty() || etag == self.etag.as_c_str())
            && (modified.is_empty() || modified == self.modified.as_c_str())
    }
}

struct Attempt {
    job: *mut Job,
    transfer: *mut Transfer,
    frame: Frame,
    selected: *const Release,
    mirror: Release,
    use_mirror: bool,
    dir: c_int,
    partial: [c_char; 192],
    note: [c_char; 256],
    headers: Headers,
    code: c_uint,
    debrid_result: c_uint,
    unpacked: c_int,
    done: bool,
    waiting: bool,
    failed_source: bool,
    missing: bool,
}

fn snapshot(job: *mut Job) -> JobState {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_transfer_attempt_state_locked(job) }
}

impl Attempt {
    fn source(&self) -> &CStr {
        unsafe { text(&(*self.frame.release).source) }
    }

    fn verified(&self) -> bool {
        self.source() == c"direct-url"
            || (self.source() == c"remote" && unsafe { (*self.frame.release).remote_page })
    }

    fn route(&mut self) -> *const Release {
        if self.use_mirror {
            &self.mirror
        } else {
            self.selected
        }
    }

    fn stopped(&self) -> bool {
        unsafe { orbit_transfer_controlled(self.transfer) }
    }

    fn error(&mut self, message: &[u8]) -> bool {
        set(unsafe { &mut (*self.frame.response).error }, message);
        false
    }

    fn has_error(&self) -> bool {
        unsafe { (*self.frame.response).error[0] != 0 }
    }

    fn code_message(&self) -> &CStr {
        unsafe { CStr::from_ptr(curl_easy_strerror(self.code)) }
    }

    fn prepare_route(&mut self, state: &JobState) -> bool {
        if !state.archive_ready && state.prepare_mirror() {
            let ready = unsafe {
                orbit_transfer_prepare_mirror(
                    self.transfer,
                    &mut self.mirror,
                    &mut self.failed_source,
                    &mut self.missing,
                )
            };
            self.use_mirror = ready || self.missing;
            return ready;
        }
        true
    }

    fn torbox(&mut self) -> bool {
        let route = self.route();
        {
            let _lock = OrbitLock::acquire();
            unsafe {
                orbit_transfer_delivery_phase_locked(self.job, c"Preparing with TorBox".as_ptr())
            };
        }
        let response = unsafe { &mut *self.frame.response };
        let mut result = unsafe {
            debrid_resolve(
                self.job,
                route,
                self.frame.release,
                &mut response.retry_at,
                response.error.as_mut_ptr(),
                response.error.len(),
            )
        };
        let _lock = OrbitLock::acquire();
        let state = unsafe { orbit_transfer_torbox_state_locked(self.job) };
        let retries = unsafe { *state.retries };
        if result == DEBRID_TRANSIENT && state.started && retries < self.frame.debrid_retries {
            unsafe { state.retries.write(retries + 1) };
            response.retry_at = now() + libc::time_t::from(self.frame.debrid_delay.max(5));
            result = DEBRID_PROCESSING;
        } else if result == DEBRID_PROCESSING {
            unsafe { state.retries.write(0) };
        }
        if result == DEBRID_READY {
            unsafe {
                self.frame.limit.write((*self.frame.release).size);
                state.retries.write(0);
                orbit_transfer_delivery_phase_locked(self.job, c"Downloading via TorBox".as_ptr());
            }
        } else if result == DEBRID_PROCESSING {
            let phase = if response.error[0] == 0 && state.started {
                c"Processing on TorBox"
            } else {
                c"Waiting to retry…"
            };
            unsafe { orbit_transfer_delivery_phase_locked(self.job, phase.as_ptr()) };
        }
        self.debrid_result = result;
        if result == DEBRID_READY {
            true
        } else {
            self.waiting = result == DEBRID_PROCESSING;
            self.failed_source = !self.waiting;
            false
        }
    }

    fn head(&mut self) -> bool {
        let Some(easy) = Easy::new(self.transfer) else {
            return self.error(b"Could not initialize HTTPS.");
        };
        self.code = orbit_transfer_head(easy.ptr());
        true
    }

    fn community_file(&mut self) -> bool {
        if !self.head() {
            return false;
        }
        let response = unsafe { &*self.frame.response };
        if self.code != 0
            || response.status != 200
            || !(1..=MAX_SIZE).contains(&response.length)
            || page_content(text(&response.kind).to_bytes())
        {
            self.failed_source = true;
            return self.error(b"Could not verify the community catalogue download.");
        }
        let size = unsafe { (*self.frame.release).size };
        if size != 0 && size != response.length {
            self.failed_source = true;
            return self.error(b"Source size changed. Catalogue needs verification.");
        }
        if size == 0 {
            let result = {
                let _lock = OrbitLock::acquire();
                unsafe { orbit_transfer_fetch_size_locked(self.transfer, response.length) }
            };
            let message: &[u8] = match result {
                1 => b"Destination is missing or not writable.",
                2 => b"Not enough free space to finish this download.",
                3 => b"Could not persist source identity.",
                _ => return !self.stopped(),
            };
            return self.error(message);
        }
        !self.stopped()
    }

    fn range_probe(&mut self, headers: *mut c_void) -> c_int {
        unsafe { orbit_transfer_range_support(self.transfer, headers, &mut self.code) }
    }

    fn wait_for_retry(&self) -> bool {
        for _ in 0..30 {
            if self.stopped() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        !self.stopped()
    }

    fn preflight(&mut self, state: &JobState, gated: bool) -> Option<c_int> {
        if gated {
            let mut checked = self.range_probe(ptr::null_mut());
            // Fresh TorBox links can point at a different server.
            for _ in 0..2 {
                if checked != -2 || !state.torbox {
                    break;
                }
                if !self.wait_for_retry() {
                    return None;
                }
                unsafe { (*self.frame.response).error[0] = 0 };
                if !self.torbox() {
                    return None;
                }
                checked = self.range_probe(ptr::null_mut());
            }
            if checked == -2 && state.torbox {
                self.error(b"TorBox's download server could not be reached. Try a different CDN in your TorBox settings, then select Retry download.");
            }
            if checked != 1 {
                self.failed_source = state.torbox;
                if !self.has_error() {
                    self.error(b"Source did not return a valid byte range.");
                }
                return None;
            }
        } else if self.verified() {
            let supported = self.range_probe(ptr::null_mut());
            if supported < 0 {
                self.failed_source = self.source() == c"remote";
                return None;
            }
            return Some(supported);
        } else if self.source() != c"remote" {
            if !self.head() {
                return None;
            }
            let mut status = unsafe { (*self.frame.response).status };
            if self.code == 0 && matches!(status, 400 | 401 | 403 | 405 | 501) {
                // Signed storage URLs reject HEAD; ask for the first byte instead.
                let mut code = 0;
                let checked = super::transfer_probe::range_identity(self.transfer, &mut code);
                if checked >= 0 {
                    unsafe { (*self.frame.response).error[0] = 0 };
                    return Some(checked);
                }
                self.code = code;
                status = unsafe { (*self.frame.response).status };
            }
            if self.code != 0 || status != 200 {
                let message = format!(
                    "Source check failed (HTTP {status}, {}).",
                    self.code_message().to_string_lossy()
                );
                self.error(message.as_bytes());
                return None;
            }
        }
        Some(-1)
    }

    fn source_identity(&mut self, state: &JobState, reuse_headers: bool) -> bool {
        let response = unsafe { &*self.frame.response };
        let size = unsafe { (*self.frame.release).size };
        if response.length != size {
            self.failed_source = state.torbox;
            let message: &[u8] = if self.source() == c"direct-url" {
                b"The file size changed after the download URL was checked."
            } else {
                b"Source size changed. Catalogue needs verification."
            };
            return self.error(message);
        }
        let offset = unsafe { *self.frame.offset };
        let etag = unsafe { CStr::from_ptr(state.etag) };
        let modified = unsafe { CStr::from_ptr(state.modified) };
        if (offset != 0 || state.segmented)
            && if etag.is_empty() {
                modified.is_empty() || modified != text(&response.modified)
            } else {
                etag != text(&response.etag)
            }
        {
            self.failed_source = state.torbox;
            return self.error(b"Source identity cannot be verified for resume. Delete the partial file and retry.");
        }
        let saved = {
            let _lock = OrbitLock::acquire();
            let strong = strong_etag(text(&response.etag).to_bytes());
            let etag = if strong {
                response.etag.as_ptr()
            } else {
                c"".as_ptr()
            };
            unsafe {
                orbit_transfer_save_identity_locked(
                    self.job,
                    offset,
                    etag,
                    response.modified.as_ptr(),
                )
            }
        };
        if saved != 0 {
            return self.error(b"Could not persist source identity.");
        }
        let etag = unsafe { CStr::from_ptr(state.etag) };
        let modified = unsafe { CStr::from_ptr(state.modified) };
        reuse_headers
            || self.headers.replace_validator(etag, modified)
            || self.error(b"Could not prepare source identity check.")
    }

    fn direct_or_probe(&mut self, gated: bool, direct: c_int) -> c_int {
        if gated {
            1
        } else if direct >= 0 {
            direct
        } else {
            self.range_probe(self.headers.0)
        }
    }

    fn configure_ranges(&mut self, state: &JobState, gated: bool, direct: c_int) -> Option<bool> {
        let usb = state.usb();
        let setting = state.connections.max(1);
        unsafe { self.frame.connections.write(setting) };
        let single = self.source() == c"1fichier" && !state.torbox;
        let size = unsafe { (*self.frame.release).size };
        let offset = unsafe { *self.frame.offset };
        let has_etag = unsafe { *state.etag != 0 };
        let mut usb_parallel = false;
        // One range check answers both questions below.
        let mut probed = None;
        let mut supported =
            |this: &mut Self| *probed.get_or_insert_with(|| this.direct_or_probe(gated, direct));
        if !state.segmented {
            let count = if state.allow_test {
                match std::env::var("ORBIT_TEST_CONNECTIONS").ok().as_deref() {
                    Some("2") => 2,
                    Some("4") => 4,
                    _ => setting,
                }
            } else {
                setting
            };
            let mut parallel = false;
            if !single
                && has_etag
                && offset < range_boundary(size, count, 1)
                && size - offset >= PARALLEL_MIN
            {
                let supported = supported(self);
                if supported < 0 {
                    return None;
                }
                parallel = supported == 1;
            }
            if fs::sync(unsafe { *self.frame.fd }).is_err() {
                self.error(b"Could not flush the existing partial file.");
                return None;
            }
            let saved = {
                let _lock = OrbitLock::acquire();
                unsafe {
                    orbit_transfer_save_layout_locked(
                        self.transfer,
                        if parallel && !usb { count } else { 1 },
                    )
                }
            };
            usb_parallel = parallel && usb;
            if saved != 0 {
                self.error(b"Could not persist the download ranges.");
                return None;
            }
        }
        // A saved one-cursor USB transfer may come from a server that ignores ranges.
        if !single && usb && !usb_parallel && has_etag && offset < size {
            let supported = supported(self);
            if supported < 0 {
                return None;
            }
            usb_parallel = supported == 1;
        }
        Some(usb_parallel)
    }

    fn receive(&mut self, state: &JobState, usb_parallel: bool) -> bool {
        let usb = state.usb();
        let size = unsafe { (*self.frame.release).size };
        let offset = unsafe { *self.frame.offset };
        if offset >= size {
            return true;
        }
        let setting = unsafe { *self.frame.connections };
        let wanted = if usb && (usb_parallel || state.ranges > 1) {
            setting
        } else {
            state.ranges.min(setting)
        };
        {
            let _lock = OrbitLock::acquire();
            unsafe {
                orbit_transfer_set_connections_locked(
                    self.job,
                    download_connections(wanted, state.attempts),
                )
            };
        }
        if !unsafe { orbit_transfer_start_writer(self.transfer) } {
            return false;
        }
        if usb_parallel || state.ranges > 1 {
            self.code = unsafe { orbit_transfer_run_ranges(self.transfer, self.headers.0, usb) };
            if self.code != 0 || self.has_error() {
                self.failed_source =
                    state.torbox && !unsafe { transfer_writer_failed((*self.frame.writer).cast()) };
                return false;
            }
        } else {
            let Some(easy) = Easy::new(self.transfer) else {
                return self.error(b"Could not initialize transfer.");
            };
            easy.range(offset, size, self.headers.0);
            self.code = easy.perform();
            drop(easy);
            let response = unsafe { &*self.frame.response };
            if self.code != 0 || !response.accepted {
                self.failed_source =
                    state.torbox && !unsafe { transfer_writer_failed((*self.frame.writer).cast()) };
                if !self.has_error() {
                    let message = format!(
                        "Transfer failed (HTTP {}, {}).",
                        response.status,
                        self.code_message().to_string_lossy()
                    );
                    self.error(message.as_bytes());
                }
                return false;
            }
        }
        true
    }

    fn run(&mut self) {
        if self.stopped() {
            return;
        }
        {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_transfer_rebind_locked(self.job) };
        }
        let state = snapshot(self.job);
        if !self.prepare_route(&state) {
            return;
        }
        let release = unsafe { &*self.frame.release };
        let early_torbox = state.torbox
            && self.source() == c"remote"
            && (release.filename[0] == 0 || release.size == 0);
        if early_torbox {
            if !unsafe { storage_matches(self.job) } {
                self.error(b"Destination is missing or not writable.");
                return;
            }
            if !self.torbox() || self.stopped() {
                return;
            }
        }
        if self.source() == c"remote"
            && !self.verified()
            && !state.torbox
            && !state.archive_ready
            && !self.community_file()
        {
            return;
        }
        let stream = {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_transfer_stream_install_locked(self.job) }
        };
        // A link the PS5 cannot install from downloads as usual instead.
        let fallback = if stream {
            let Some(fallback) = self.stream(early_torbox) else {
                return;
            };
            fallback
        } else {
            Fallback {
                resolved: false,
                checked: None,
            }
        };
        let disk = unsafe {
            orbit_transfer_open_partial(
                self.transfer,
                &mut self.dir,
                self.partial.as_mut_ptr(),
                self.partial.len(),
                self.note.as_mut_ptr(),
                self.note.len(),
                &mut self.unpacked,
            )
        };
        if disk != 0 {
            self.done = disk > 0 && self.unpacked == 0;
            return;
        }
        if state.torbox && !early_torbox && !fallback.resolved && !self.torbox() {
            return;
        }
        let state = snapshot(self.job);
        let gated = state.torbox
            || unsafe { provider_browser_source((*self.frame.release).source.as_ptr()) };
        let checked = fallback
            .checked
            .filter(|proof| proof.matches(self, &state, gated));
        let reused = checked.is_some();
        let direct = match checked {
            Some(proof) => proof.ranges,
            None => {
                let Some(direct) = self.preflight(&state, gated) else {
                    return;
                };
                direct
            }
        };
        if !self.source_identity(&state, reused) {
            return;
        }
        let Some(usb_parallel) = self.configure_ranges(&state, gated, direct) else {
            return;
        };
        let state = snapshot(self.job);
        if !self.receive(&state, usb_parallel) {
            return;
        }
        let writer = unsafe { *self.frame.writer };
        if !writer.is_null() {
            let response = unsafe { &mut *self.frame.response };
            let result = unsafe {
                transfer_writer_finish(
                    writer.cast(),
                    response.error.as_mut_ptr(),
                    response.error.len(),
                )
            };
            unsafe { self.frame.writer.write(ptr::null_mut()) };
            if result != 0 {
                self.code = WRITE_ERROR;
                return;
            }
        }
        self.done = unsafe {
            orbit_transfer_verify_and_publish(
                self.transfer,
                self.dir,
                self.partial.as_ptr(),
                self.note.as_mut_ptr(),
                self.note.len(),
                &mut self.unpacked,
                &mut self.failed_source,
            )
        };
    }

    /// Install from the link: verify the source like a download, then answer the
    /// PS5 installer's range requests from it. Nothing is written to the drive.
    /// Returns `Some(torbox_resolved)` when the job should download normally:
    /// ShadowMountPlus can't stream, or the source isn't one PKG read in parts.
    fn stream(&mut self, early_torbox: bool) -> Option<Fallback> {
        if !package_stream::platform_ready() {
            return self.download_instead(false, None);
        }
        // Every attempt is a new installation from the first byte.
        let reset = {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_transfer_reset_partial_locked(self.job) }
        };
        if reset != 0 {
            self.error(b"Could not persist source identity.");
            return None;
        }
        let state = snapshot(self.job);
        let resolved = state.torbox && !early_torbox;
        if resolved && !self.torbox() {
            return None;
        }
        let state = snapshot(self.job);
        let gated = state.torbox
            || unsafe { provider_browser_source((*self.frame.release).source.as_ptr()) };
        let probing = std::time::Instant::now();
        let Some(direct) = self.preflight(&state, gated) else {
            super::diagnostics::stage_ms(c"stream-probe", false, probing);
            return None;
        };
        if !self.source_identity(&state, false) {
            super::diagnostics::stage_ms(c"stream-probe", false, probing);
            return None;
        }
        let ranges = self.direct_or_probe(gated, direct);
        let probed = ranges >= 0 && !self.has_error();
        super::diagnostics::stage_ms(c"stream-probe", probed, probing);
        if !probed {
            return None;
        }
        let release = unsafe { &*self.frame.release };
        if ranges == 0 || !package_stream::resolved_streamable(text(&release.filename), release.size)
        {
            let response = unsafe { &*self.frame.response };
            let url = text(&release.url);
            let checked = (!self.headers.0.is_null()
                && !url.is_empty()
                && !super::transfer_curl::has_storage_redirect(self.transfer))
            .then(|| CheckedSource {
                url: url.to_bytes().to_vec(),
                source: self.source().to_owned(),
                size: release.size,
                etag: text(&response.etag).to_owned(),
                modified: text(&response.modified).to_owned(),
                gated,
                ranges,
            });
            return self.download_instead(resolved, checked);
        }
        let name = text(&release.filename);
        let name = if name.is_empty() {
            c"package.pkg"
        } else {
            name
        };
        // The scheduler set the provider's recommended connections for this job.
        let connections = snapshot(self.job).connections.max(1) as usize;
        match package_stream::install(
            self.transfer,
            self.job,
            name,
            release.size,
            self.headers.0,
            connections,
        ) {
            Outcome::Installed => {
                set(&mut self.note, package_stream::INSTALLED.to_bytes());
                self.done = true;
            }
            Outcome::Stopped => {}
            Outcome::Source(message) => {
                self.failed_source = true;
                self.error(&message);
            }
            Outcome::Interrupted(message) => {
                // Nothing was saved, so the retry starts from the first byte
                // on the same link, like a stalled download. A run that got
                // somewhere was not a failing link: its retry does not count
                // against the retry limit, so a long installation interrupted
                // several times over many hours keeps retrying.
                {
                    let _lock = OrbitLock::acquire();
                    if unsafe { orbit_transfer_received_locked(self.job) } >= RESTART_PROGRESS {
                        unsafe { orbit_transfer_reset_attempts_locked(self.job) };
                    }
                    unsafe { orbit_transfer_set_received_locked(self.job, 0) };
                }
                unsafe { self.frame.stalled.write(true) };
                self.error(&message);
            }
            Outcome::Failed(message) => {
                self.error(&message);
            }
        }
        None
    }

    fn download_instead(
        &mut self,
        resolved: bool,
        checked: Option<CheckedSource>,
    ) -> Option<Fallback> {
        let _lock = OrbitLock::acquire();
        unsafe { orbit_job_clear_stream_install_locked(self.job) };
        Some(Fallback { resolved, checked })
    }

    fn finish(&mut self) {
        let route = self.route();
        let mut finish = Finish {
            transfer: self.transfer,
            job: self.job,
            effective: self.frame.release,
            route,
            response: self.frame.response,
            writer: self.frame.writer,
            fd: unsafe { *self.frame.fd },
            dir: self.dir,
            note: self.note.as_ptr(),
            code: self.code,
            debrid_result: self.debrid_result,
            unpacked: self.unpacked,
            done: self.done,
            waiting: self.waiting,
            failed_source: self.failed_source,
            missing: self.missing,
            stalled: unsafe { *self.frame.stalled },
        };
        unsafe { orbit_transfer_finish(&mut finish) };
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_attempt(transfer: *mut Transfer, job: *mut Job) {
    let frame = unsafe { orbit_transfer_frame(transfer) };
    let mut attempt = Attempt {
        transfer,
        job,
        selected: snapshot(job).original,
        frame,
        mirror: Release::empty(),
        use_mirror: false,
        dir: -1,
        partial: [0; 192],
        note: [0; 256],
        headers: Headers(ptr::null_mut()),
        code: 0,
        debrid_result: DEBRID_UNTRIED,
        unpacked: -1,
        done: false,
        waiting: false,
        failed_source: false,
        missing: false,
    };
    attempt.run();
    attempt.finish();
}
