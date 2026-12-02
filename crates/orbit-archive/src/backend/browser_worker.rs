use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    ptr,
    sync::{Mutex, PoisonError},
    thread::{self, JoinHandle},
    time::Duration,
};

use super::super::{
    archive_account::percent_encode,
    http_response::Message,
    private_state::scrub,
    release::{Release, text},
    links::{commit_captured, page_release},
    state_lock::OrbitLock,
};
use super::{
    job_can_refresh_link, job_find,
    lifecycle::{self, OPENING, QUEUED},
    orbit_browser_job_release, release_find_into_locked, remote_pspkg_discovery_locked,
    source_enabled_locked, state,
};

#[path = "browser_collection.rs"]
pub(in crate::backend) mod collection;

#[path = "browser_handoff.rs"]
mod handoff;

#[path = "browser_queue.rs"]
mod queue;

const REMOVED: &CStr =
    /* i18n */
    c"The source no longer has this file. Choose another download option if there is one.";

#[repr(C)]
struct Work {
    release: *const Release,
    refresh: *const c_void,
    queued: *const c_char,
    game: *const c_char,
    failure: *const c_char,
    phase: *const c_char,
    cancel: *mut c_void,
    stopped: bool,
    orbit_stopped: bool,
    cancelled: bool,
    native: bool,
    opened: bool,
    account: bool,
    check: bool,
    resolving: bool,
    pspkg_fetch: bool,
    pspkg_download: bool,
    to_browser: bool,
    desktop: bool,
}

#[repr(C)]
struct Job {
    status: *const c_char,
    etag: *const c_char,
    modified: *const c_char,
    received: i64,
    device: u64,
    inode: u64,
    attempts: c_uint,
    browser_pending: bool,
    paused: bool,
    cancelled: bool,
}

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
    fn orbit_browser_worker_view_locked() -> Work;
    fn orbit_browser_worker_job_locked(job: *const c_void) -> Job;
    fn orbit_browser_worker_job_id(job: *const c_void) -> *const c_char;
    fn orbit_browser_worker_wait_locked() -> bool;
    fn orbit_browser_worker_stop_locked();
    fn orbit_browser_worker_account_error_locked(message: *const c_char);
    fn orbit_browser_worker_port() -> c_int;
    fn orbit_browser_capture_validate(
        release: *mut Release,
        etag: *mut c_char,
        modified: *mut c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_browser_capture(
        release: *mut Release,
        community: *mut Release,
        etag: *mut c_char,
        modified: *mut c_char,
        validated: *mut bool,
        error: *mut c_char,
        cap: usize,
    ) -> bool;
    fn viking_check_session(native: bool, cancel: *mut c_void) -> c_uint;
    fn viking_resolve_download(
        release: *mut Release,
        native: bool,
        cancel: *mut c_void,
        missing: *mut bool,
    ) -> bool;
    fn viking_download_context(release: *mut Release, native: bool);
    fn remote_mark_missing_locked(release: *const Release);
    fn probe_browser_open(page: *const c_char) -> c_int;
}

impl Work {
    fn locked() -> Self {
        unsafe { orbit_browser_worker_view_locked() }
    }

    fn release(&self) -> &Release {
        unsafe { &*self.release }
    }

    fn cancelled(&self) -> bool {
        self.stopped || self.cancelled
    }

    fn active(&self) -> bool {
        !self.cancelled() && !self.orbit_stopped
    }

    fn queued(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.queued) }
    }

    fn failure(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.failure) }
    }
}

fn browser_return_url(port: c_int, game: &CStr, pspkg: bool) -> CString {
    let mut home = format!("http://127.0.0.1:{port}/").into_bytes();
    if !game.is_empty() {
        home.extend_from_slice(b"?game=");
        let offset = home.len();
        home.resize(offset + game.count_bytes() * 3, 0);
        let mut end = offset;
        percent_encode(&mut home, &mut end, game.to_bytes()).expect("space for encoded game ID");
        home.truncate(end);
        if pspkg {
            home.extend_from_slice(b"#pspkg");
        }
    }
    CString::new(home).expect("local UI URL")
}

fn same_release(selected: &Release, current: &Release) -> bool {
    selected.size == current.size
        && [
            (selected.source.as_slice(), current.source.as_slice()),
            (&selected.game_id, &current.game_id),
            (&selected.title_id, &current.title_id),
            (&selected.filename, &current.filename),
            (&selected.format, &current.format),
            (&selected.sha256, &current.sha256),
            (&selected.url, &current.url),
            (&selected.browser_url, &current.browser_url),
        ]
        .into_iter()
        .all(|(old, new)| text(old) == text(new))
}

fn same_job(
    previous: Job,
    current: Job,
    previous_release: &Release,
    current_release: &Release,
) -> bool {
    previous.received == current.received
        && previous.attempts == current.attempts
        && previous.device == current.device
        && previous.inode == current.inode
        && text(&previous_release.url) == text(&current_release.url)
        && [
            (previous.status, current.status),
            (previous.etag, current.etag),
            (previous.modified, current.modified),
        ]
        .into_iter()
        .all(|(old, new)| unsafe { CStr::from_ptr(old) == CStr::from_ptr(new) })
}

fn selected(work: &Work) -> bool {
    if work.account {
        return true;
    }
    if !work.queued().is_empty() {
        let job = unsafe { job_find(work.queued) };
        if job.is_null() {
            return false;
        }
        let view = unsafe { orbit_browser_worker_job_locked(job) };
        return view.browser_pending
            && !view.cancelled
            && !view.paused
            && unsafe {
                CStr::from_ptr(view.status) == c"verifying"
                    && source_enabled_locked(orbit_browser_job_release(job).cast())
            };
    }
    let refresh = unsafe { orbit_browser_worker_job_id(work.refresh) };
    if unsafe { *refresh } != 0 {
        let job = unsafe { job_find(refresh) };
        return !job.is_null()
            && unsafe {
                job_can_refresh_link(job)
                    && source_enabled_locked(orbit_browser_job_release(job).cast())
                    && same_job(
                        orbit_browser_worker_job_locked(work.refresh),
                        orbit_browser_worker_job_locked(job),
                        &*orbit_browser_job_release(work.refresh),
                        &*orbit_browser_job_release(job),
                    )
            };
    }
    let release = work.release();
    if text(&release.source) == c"link" && release.browser_url[0] != 0 {
        return page_release(text(&release.browser_url)).is_some_and(|page| page.id() == release.id());
    }
    let mut candidate = Release::empty();
    if work.pspkg_fetch || work.pspkg_download {
        return unsafe {
            remote_pspkg_discovery_locked(work.game, release.id().as_ptr(), &mut candidate)
                && source_enabled_locked(ptr::from_ref(&candidate).cast())
                && text(&candidate.browser_url) == text(&release.browser_url)
        };
    }
    let found = unsafe { release_find_into_locked(release.id().as_ptr(), &mut candidate) };
    unsafe { found.as_ref() }.is_some_and(|found| {
        (unsafe { source_enabled_locked(ptr::from_ref(found).cast()) })
            && same_release(release, found)
    })
}

pub(in crate::backend) fn selected_locked() -> bool {
    selected(&Work::locked())
}

pub(in crate::backend) fn queued_locked() -> bool {
    (unsafe { CStr::from_ptr(Work::locked().phase) }) == c"queued"
}

pub(in crate::backend) fn active() -> bool {
    let _lock = OrbitLock::acquire();
    let work = Work::locked();
    work.active() && selected(&work)
}

fn account(work: Work, mut lock: OrbitLock) {
    if work.check {
        drop(lock);
        unsafe { viking_check_session(work.native, work.cancel) };
        let _lock = OrbitLock::acquire();
        state(c"idle", c"Vikingfile");
        lifecycle::finish_account_locked(false);
        return;
    }
    if work.native {
        if !work.opened && !work.cancelled {
            state(c"opening", /* i18n */ c"Opening Vikingfile sign-in…");
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(240);
        let mut next = Work::locked();
        while next.active() && std::time::Instant::now() < deadline {
            drop(lock);
            thread::sleep(Duration::from_millis(100));
            lock = OrbitLock::acquire();
            next = Work::locked();
        }
        if !next.stopped && !next.orbit_stopped && next.failure().is_empty() {
            drop(lock);
            unsafe { viking_check_session(true, ptr::null_mut()) };
            lock = OrbitLock::acquire();
        }
    } else if !work.cancelled && !unsafe { orbit_backend_test_mode() } {
        drop(lock);
        let opened = unsafe { probe_browser_open(c"https://vikingfile.com/login".as_ptr()) };
        lock = OrbitLock::acquire();
        if opened != 0 {
            unsafe {
                orbit_browser_worker_account_error_locked(
                    (/* i18n */ c"The PS5 browser could not open. Close any other browser page, then try again.").as_ptr(),
                )
            };
        }
    }
    let final_view = Work::locked();
    let failure = final_view.failure();
    if failure.is_empty() {
        state(
            c"idle",
            /* i18n */ c"Sign in on Vikingfile, then return to Orbit.",
        );
    } else {
        state(c"failed", failure);
    }
    lifecycle::finish_account_locked(true);
    drop(lock);
}

struct Resolved(Release);

impl Drop for Resolved {
    fn drop(&mut self) {
        // Release consists only of scalar fields and byte arrays and owns no allocations.
        scrub(unsafe {
            std::slice::from_raw_parts_mut(
                ptr::from_mut(&mut self.0).cast(),
                std::mem::size_of::<Release>(),
            )
        });
    }
}

struct Download {
    release: Resolved,
    etag: [c_char; 256],
    modified: [c_char; 128],
    error: Message,
}

impl Download {
    fn new(release: Release) -> Self {
        Self {
            release: Resolved(release),
            etag: [0; 256],
            modified: [0; 128],
            error: Message::new(),
        }
    }

    fn validate(&mut self) -> bool {
        unsafe {
            orbit_browser_capture_validate(
                &mut self.release.0,
                self.etag.as_mut_ptr(),
                self.modified.as_mut_ptr(),
                self.error.0.as_mut_ptr(),
                self.error.0.len(),
            ) == 0
        }
    }

    fn viking(&mut self, native: bool, cancel: *mut c_void, validated: &mut bool) -> bool {
        let mut missing = false;
        let mut ok = active()
            && unsafe {
                viking_resolve_download(&mut self.release.0, native, cancel, &mut missing)
            };
        if ok {
            ok = self.validate();
            *validated = ok;
        }
        {
            let _lock = OrbitLock::acquire();
            let work = Work::locked();
            lifecycle::resolved_locked(ok);
            if missing {
                unsafe { remote_mark_missing_locked(&self.release.0) };
                self.error.0.fill(0);
                for (dst, &src) in self.error.0.iter_mut().zip(REMOVED.to_bytes()) {
                    *dst = src as c_char;
                }
            } else if !ok {
                self.release.0 = *work.release();
                self.error.0[0] = 0;
                self.etag[0] = 0;
                self.modified[0] = 0;
                if !work.cancelled {
                    state(c"opening", OPENING);
                }
            }
        }
        unsafe { viking_download_context(&mut self.release.0, native) };
        if !ok && !missing && active() {
            ok = unsafe {
                orbit_browser_capture(
                    &mut self.release.0,
                    ptr::null_mut(),
                    self.etag.as_mut_ptr(),
                    self.modified.as_mut_ptr(),
                    validated,
                    self.error.0.as_mut_ptr(),
                    self.error.0.len(),
                )
            };
        }
        ok
    }

    fn finish(&mut self, work: &Work, ok: bool, routed: bool) {
        if routed {
            return;
        }
        if !work.queued().is_empty() {
            queue::finish_locked(
                work,
                &self.release.0,
                text(&self.etag),
                text(&self.modified),
                &mut self.error,
                ok,
            );
        } else if work.cancelled() {
            if work.failure().is_empty() {
                state(
                    c"cancelled",
                    /* i18n */ c"Verification cancelled. No download was added.",
                );
            } else {
                state(c"failed", work.failure());
            }
        } else if !selected(work) {
            state(
                c"failed",
                /* i18n */
                c"The source or catalogue option changed. Start verification again.",
            );
        } else if ok {
            let code = queue::commit_locked(
                work,
                &self.release.0,
                text(&self.etag),
                text(&self.modified),
                &mut self.error,
            );
            if matches!(code, 200 | 201) {
                state(c"queued", QUEUED);
            } else {
                state(c"failed", self.error.text());
            }
        } else {
            let failure = self.error.text();
            state(
                c"failed",
                if failure.is_empty() {
                    queue::VERIFY_STOPPED
                } else {
                    failure
                },
            );
        }
    }
}

fn announce(work: &Work) {
    if work.cancelled {
        return;
    }
    let release = work.release();
    if work.resolving {
        state(
            c"validating",
            if release.pending() {
                /* i18n */
                c"Reading the community catalogue download option…"
            } else {
                /* i18n */
                c"Checking sign-in…"
            },
        );
    } else if work.native && !work.opened {
        state(
            c"opening",
            /* i18n */ c"Opening the download page in Orbit…",
        );
    } else if matches!(
        text(&release.source).to_bytes(),
        b"akirabox" | b"vikingfile"
    ) {
        state(c"waiting-link", /* i18n */ c"Complete verification if shown, then wait. Orbit will check the generated download link automatically.");
    } else {
        state(
            c"waiting",
            /* i18n */
            c"Complete the provider’s steps, select Download, then return to Orbit.",
        );
    }
}

fn download(work: Work, mut lock: OrbitLock) {
    announce(&work);
    let mut download = Download::new(*work.release());
    if text(&download.release.0.source) == c"link" && download.release.0.browser_url[0] != 0 {
        drop(lock);
        let mut validated = false;
        let captured = unsafe {
            orbit_browser_capture(
                &mut download.release.0,
                ptr::null_mut(),
                download.etag.as_mut_ptr(),
                download.modified.as_mut_ptr(),
                &mut validated,
                download.error.0.as_mut_ptr(),
                download.error.0.len(),
            )
        };
        lock = OrbitLock::acquire();
        let current = Work::locked();
        let committed = captured && validated && current.active() && selected(&current) && {
            let code = commit_captured(
                &download.release.0,
                current.queued(),
                text(&download.etag),
                text(&download.modified),
                &mut download.error.0,
            );
            matches!(code, 200 | 201)
        };
        if committed {
            state(c"queued", QUEUED);
        } else if !current.queued().is_empty() {
            // A queued provider-page job is still "verifying". Settle it as
            // paused, cancelled or failed so Downloads can act on it again.
            queue::finish_locked(
                &current,
                &download.release.0,
                c"",
                c"",
                &mut download.error,
                false,
            );
        } else if captured && validated && current.active() && selected(&current) {
            state(c"failed", download.error.text());
        } else if current.cancelled() {
            state(c"cancelled", c"Verification cancelled. No download was added.");
        } else {
            state(c"failed", download.error.text());
        }
        let return_to_browser = current.to_browser
            && current.active()
            && returns_home(unsafe { CStr::from_ptr(current.phase) });
        let port = if return_to_browser {
            unsafe { orbit_browser_worker_port() }
        } else {
            0
        };
        lifecycle::finish_download_locked();
        drop(lock);
        if return_to_browser {
            let home = browser_return_url(port, c"", false);
            unsafe { probe_browser_open(home.as_ptr()) };
        }
        return;
    }
    let community = download.release.0.pending()
        || (text(&download.release.0.source) == c"remote" && !work.queued().is_empty());
    drop(lock);
    let mut validated = false;
    let mut routed = false;
    let mut ok = if community {
        let result = handoff::community(&mut download, &work);
        validated = result == handoff::Community::Found;
        routed = result == handoff::Community::Routed;
        validated
    } else {
        download.viking(work.native, work.cancel, &mut validated)
    };
    {
        let _lock = OrbitLock::acquire();
        let work = Work::locked();
        ok = ok && !work.cancelled() && selected(&work);
        if ok {
            state(
                c"validating",
                /* i18n */ c"Checking the selected file before adding it to Downloads…",
            );
        }
    }
    if ok && !validated {
        ok = download.validate();
    }
    lock = OrbitLock::acquire();
    download.finish(&Work::locked(), ok, routed);

    let current = Work::locked();
    let phase = unsafe { CStr::from_ptr(current.phase) };
    if !current.desktop && current.to_browser && current.active() && returns_home(phase) {
        let failed = phase == c"failed";
        let port = unsafe { orbit_browser_worker_port() };
        let game = if current.refresh.is_null() {
            text(&current.release().game_id)
        } else {
            c""
        };
        let home = browser_return_url(port, game, false);
        drop(lock);
        let returned = unsafe { probe_browser_open(home.as_ptr()) };
        lock = OrbitLock::acquire();
        if returned != 0 && !failed {
            state(
                c"queued",
                /* i18n */
                c"Your verified file has been added to Downloads. Return to Orbit to view it.",
            );
        }
    }
    lifecycle::finish_download_locked();
    drop(lock);
}

/// The browser goes back to Orbit once its download has an outcome the person
/// should see: queued, or failed (no space, wrong file, provider refusal). A
/// cancel started in Orbit leaves the browser where it is.
fn returns_home(phase: &CStr) -> bool {
    matches!(phase.to_bytes(), b"queued" | b"failed")
}

/// Where to send the browser once a download handoff ends, if anywhere.
fn home_after_locked(current: &Work, game: &CStr) -> Option<CString> {
    let phase = unsafe { CStr::from_ptr(current.phase) };
    (!current.desktop && current.to_browser && current.active() && returns_home(phase))
        .then(|| browser_return_url(unsafe { orbit_browser_worker_port() }, game, false))
}

fn run() {
    loop {
        let lock = OrbitLock::acquire();
        if !unsafe { orbit_browser_worker_wait_locked() } {
            break;
        }
        let work = Work::locked();
        if work.account {
            account(work, lock);
        } else if work.pspkg_fetch {
            collection::fetch(work, lock);
        } else if work.pspkg_download {
            handoff::pspkg_download(work, lock);
        } else {
            download(work, lock);
        }
    }
}

static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

#[unsafe(no_mangle)]
extern "C" fn orbit_browser_worker_spawn(stack: usize) -> c_int {
    let mut current = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if current.is_some() {
        return 0;
    }
    match thread::Builder::new()
        .name("Orbit browser".into())
        .stack_size(stack)
        .spawn(run)
    {
        Ok(worker) => {
            *current = Some(worker);
            0
        }
        Err(error) => error.raw_os_error().unwrap_or(libc::EAGAIN),
    }
}

#[unsafe(no_mangle)]
extern "C" fn browser_stop() {
    let lock = OrbitLock::acquire();
    unsafe { orbit_browser_worker_stop_locked() };
    let worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(lock);
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::release::set;
    use super::*;

    #[test]
    fn provider_return_opens_the_game_or_orbit_home() {
        assert_eq!(
            browser_return_url(34177, c"catalogue&title#one", false).as_c_str(),
            c"http://127.0.0.1:34177/?game=catalogue%26title%23one",
        );
        assert_eq!(
            browser_return_url(34177, c"game-01", true).as_c_str(),
            c"http://127.0.0.1:34177/?game=game-01#pspkg",
        );
        assert_eq!(
            browser_return_url(34177, c"", false).as_c_str(),
            c"http://127.0.0.1:34177/",
        );
    }

    #[test]
    fn browser_selection_rejects_changed_provider_path_or_file_identity() {
        let mut selected = Release::empty();
        set(
            &mut selected.browser_url,
            b"https://fixture.example/catalogue",
        );
        set(&mut selected.filename, b"original.pkg");
        let mut candidate = selected;
        assert!(same_release(&selected, &candidate));
        set(&mut candidate.filename, b"replacement.pkg");
        assert!(!same_release(&selected, &candidate));
        candidate = selected;
        set(&mut candidate.browser_url, b"https://fixture.example/other");
        assert!(!same_release(&selected, &candidate));
    }
}
