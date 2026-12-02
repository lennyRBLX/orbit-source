use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    fs,
    release::{Release, set, text},
    remote_metadata::{now, remote_mark_missing_locked},
    state_lock::OrbitLock,
    transfer_http::Response,
    transfer_validation::orbit_transfer_retryable,
    transfer_writer::transfer_writer_finish,
};

type Job = c_void;
type Transfer = c_void;
type Time = libc::time_t;

pub(super) const DEBRID_UNTRIED: c_uint = 0;
pub(super) const DEBRID_PROCESSING: c_uint = 1;
pub(super) const DEBRID_READY: c_uint = 2;
pub(super) const DEBRID_MISSING: c_uint = 3;
pub(super) const DEBRID_FAILED: c_uint = 4;
pub(super) const DEBRID_TRANSIENT: c_uint = 5;
const WRITE_ERROR: c_uint = 23;

#[repr(C)]
pub(super) struct Finish {
    pub(super) transfer: *mut Transfer,
    pub(super) job: *mut Job,
    pub(super) effective: *mut Release,
    pub(super) route: *const Release,
    pub(super) response: *mut Response,
    pub(super) writer: *mut *mut c_void,
    pub(super) headers: *mut c_void,
    pub(super) fd: c_int,
    pub(super) dir: c_int,
    pub(super) note: *const c_char,
    pub(super) code: c_uint,
    pub(super) debrid_result: c_uint,
    pub(super) unpacked: c_int,
    pub(super) done: bool,
    pub(super) waiting: bool,
    pub(super) failed_source: bool,
    pub(super) missing: bool,
    pub(super) stalled: bool,
}

#[repr(C)]
struct State {
    cancel_signal: *const AtomicBool,
    status: *const c_char,
    retry_at: *mut Time,
    source_retry_at: *mut Time,
    attempts: *mut c_uint,
    retry_worker: *mut bool,
    verification: *mut c_char,
    verification_cap: usize,
    received: i64,
    retry_limit: c_uint,
    retry_delay: c_uint,
    debrid_fallback: c_uint,
    torbox: bool,
    paused: bool,
    stopped: bool,
    remove: bool,
    keep_resume: bool,
    archive_ready: bool,
    direct_missing: bool,
    segmented: bool,
}

unsafe extern "C" {
    fn curl_slist_free_all(list: *mut c_void);
    fn orbit_transfer_controlled(transfer: *mut Transfer) -> bool;
    fn orbit_transfer_forget_storage(transfer: *mut Transfer);
    fn orbit_transfer_finish_state_locked(job: *mut Job) -> State;
    fn orbit_transfer_set_status_locked(job: *mut Job, status: *const c_char, error: *const c_char);
    fn orbit_transfer_set_received_locked(job: *mut Job, received: i64);
    fn orbit_transfer_reset_debrid_watch_locked(job: *mut Job, reset: bool);
    fn orbit_transfer_complete_locked(job: *mut Job);
    fn orbit_transfer_finish_notice_locked(job: *mut Job, done: bool, out: *mut c_char, cap: usize);
    fn orbit_transfer_fallback_to_provider_locked(
        job: *mut Job,
        release: *const Release,
        result: c_uint,
    ) -> bool;
    fn orbit_transfer_cancel_partial_locked(job: *mut Job);
    fn archive_account_refusal(url: *const c_char, error: *mut c_char, cap: usize);
    fn remote_download_confirm_missing(url: *const c_char, cancel: *const AtomicBool) -> bool;
    fn debrid_link_covered_locked(release: *const Release) -> bool;
    fn debrid_resume_after_missing_locked(job: *mut Job, release: *const Release) -> bool;
    fn job_advance_mirror_locked(job: *mut Job) -> bool;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn state_save_locked() -> c_int;
    fn diagnostics_event_locked(
        stage: *const c_char,
        job: *const Job,
        status: libc::c_long,
        code: c_int,
    );
    fn orbit_state_wake_workers_locked();
    fn notify_download(notice: *const c_char, complete: bool);
    fn OPENSSL_cleanse(out: *mut c_void, size: usize);
}

impl State {
    fn cancelled(&self) -> bool {
        unsafe { (*self.cancel_signal).load(Ordering::SeqCst) }
    }

    fn interrupted(&self) -> bool {
        self.cancelled() || self.paused || self.stopped
    }

    fn delay(&self) -> Time {
        Time::from(self.retry_delay)
    }
}

impl Finish {
    fn state(&self) -> State {
        unsafe { orbit_transfer_finish_state_locked(self.job) }
    }

    fn set_status(&self, status: &CStr, error: &CStr) {
        unsafe { orbit_transfer_set_status_locked(self.job, status.as_ptr(), error.as_ptr()) };
    }

    fn error(&self) -> &CStr {
        unsafe { text(&(*self.response).error) }
    }

    fn cleanup(&mut self) {
        unsafe {
            curl_slist_free_all(self.headers);
            if !(*self.writer).is_null() {
                let response = &mut *self.response;
                if transfer_writer_finish(
                    (*self.writer).cast(),
                    response.error.as_mut_ptr(),
                    response.error.len(),
                ) != 0
                {
                    self.code = WRITE_ERROR;
                    response.status = 0;
                    self.failed_source = false;
                }
                self.writer.write(ptr::null_mut());
            }
        }
        if self.fd < 0 {
            return;
        }
        let state = {
            let _lock = OrbitLock::acquire();
            self.state()
        };
        if !state.segmented {
            let _ = fs::sync(self.fd);
            if let Ok(actual) = fs::metadata(self.fd, None) {
                let _lock = OrbitLock::acquire();
                unsafe { orbit_transfer_set_received_locked(self.job, actual.size) };
            }
        }
        unsafe { libc::close(self.fd) };
    }

    fn verify_missing(&mut self) -> bool {
        let release = unsafe { &*self.effective };
        let source = text(&release.source).to_bytes();
        let route = unsafe { &*self.route };
        let state = {
            let _lock = OrbitLock::acquire();
            self.state()
        };
        let status = unsafe { (*self.response).status };
        if !self.done
            && !state.torbox
            && !state.interrupted()
            && matches!(status, 401 | 403)
            && source == b"archive"
        {
            let response = unsafe { &mut *self.response };
            unsafe {
                archive_account_refusal(
                    release.url.as_ptr(),
                    response.error.as_mut_ptr(),
                    response.error.len(),
                )
            };
        }

        // A missing signed file URL does not establish that its provider page was removed.
        let stable = source == b"remote" && !route.remote_page;
        let recoverable = !state.direct_missing
            && !matches!(state.debrid_fallback, DEBRID_MISSING | DEBRID_FAILED);
        let response = unsafe { &*self.response };
        let kind = text(&response.kind).to_bytes();
        let page = status == 200
            && [b"text/".as_slice(), b"json"]
                .iter()
                .any(|word| kind.windows(word.len()).any(|part| part == *word));
        let verify = !self.done
            && !state.torbox
            && !matches!(source, b"link" | b"direct-url")
            && !self.missing
            && !response.challenge
            && (stable || recoverable)
            && (matches!(status, 404 | 410) || page)
            && !unsafe { orbit_transfer_controlled(self.transfer) };
        if verify {
            let covered = {
                let _lock = OrbitLock::acquire();
                unsafe { debrid_link_covered_locked(route) }
            };
            if (stable || (recoverable && covered))
                && unsafe {
                    remote_download_confirm_missing(release.url.as_ptr(), state.cancel_signal)
                }
            {
                self.missing = true;
                set(unsafe { &mut (*self.response).error }, b"The source no longer has this file. Choose another download option if there is one.");
            }
        }
        verify
    }

    fn switch(&self, state: &State, verified_missing: bool) -> bool {
        let route = unsafe { &*self.route };
        if self.missing && (!verified_missing || !route.remote_page) {
            unsafe { remote_mark_missing_locked(route) };
        }
        if self.done
            || state.interrupted()
            || self.waiting
            || state.archive_ready
            || self.unpacked != -1
        {
            return false;
        }
        if state.torbox && self.failed_source && self.debrid_result != DEBRID_UNTRIED {
            let result = if self.debrid_result == DEBRID_READY {
                DEBRID_FAILED
            } else {
                self.debrid_result
            };
            if unsafe { orbit_transfer_fallback_to_provider_locked(self.job, self.route, result) } {
                return true;
            }
        }
        if !state.torbox
            && self.missing
            && unsafe { debrid_resume_after_missing_locked(self.job, self.route) }
        {
            return true;
        }
        let status = unsafe { (*self.response).status };
        // Any source merged from several providers (catalogue mirrors grouped
        // by file, PSPKG mirrors) moves on when its link dies. The job's saved
        // listing decides whether there is another route, not the resolved
        // file, whose source names the provider it came from.
        (self.failed_source || self.missing || matches!(status, 401 | 403 | 404 | 410 | 429 | 503))
            && unsafe { job_advance_mirror_locked(self.job) }
    }

    fn retry(&self, state: &State, at: Time, status: libc::c_long) -> bool {
        let attempts = unsafe { *state.attempts };
        if !should_retry(
            status,
            self.code,
            state.torbox,
            self.failed_source && state.direct_missing,
            self.stalled,
            attempts < state.retry_limit,
            state.received == 0 || state.keep_resume,
        ) {
            return false;
        }
        // A short hiccup keeps its worker. Long provider cooldowns free the slot.
        let retry_at = at
            .saturating_add(state.delay())
            .max(unsafe { (*self.response).retry_at });
        unsafe {
            state.attempts.write(attempts + 1);
            state.retry_at.write(retry_at);
            state
                .retry_worker
                .write(retry_at <= at + 30 && *state.source_retry_at <= at + 30);
        }
        self.set_status(c"retrying", self.error());
        true
    }

    fn finish_locked(&self, verified_missing: bool) {
        let state = self.state();
        unsafe {
            orbit_transfer_reset_debrid_watch_locked(self.job, !self.waiting || state.interrupted())
        };
        let release = unsafe { &*self.effective };
        let switched = self.switch(&state, verified_missing);
        let at = now();
        let status = unsafe { (*self.response).status };
        if !switched && matches!(status, 429 | 503) {
            let pause = at
                .saturating_add(state.delay())
                .max(unsafe { (*self.response).retry_at });
            unsafe { *state.source_retry_at = (*state.source_retry_at).max(pause) };
        }
        if self.done {
            let note = unsafe { CStr::from_ptr(self.note) };
            self.set_status(c"complete", note);
            let verified = if release.sha256[0] != 0 {
                b"sha256".as_slice()
            } else {
                b"size"
            };
            unsafe {
                super::extract::copy_text(state.verification, state.verification_cap, verified)
            };
        } else if state.cancelled() {
            self.set_status(c"cancelled", c"");
            if state.remove {
                unsafe { orbit_transfer_cancel_partial_locked(self.job) };
            }
        } else if state.paused || state.stopped {
            let enabled = unsafe { source_enabled_locked(self.effective.cast()) };
            self.set_status(
                c"paused",
                if enabled {
                    c""
                } else {
                    c"This download option is no longer available."
                },
            );
        } else if self.unpacked == 3 {
            self.set_status(c"paused", self.error());
        } else if self.waiting {
            self.set_status(c"queued", c"");
            unsafe { state.retry_at.write((*self.response).retry_at) };
        } else if !switched && !self.retry(&state, at, status) {
            // Out of retries on this link: a merged source tries its next one,
            // including after a link that stopped sending data.
            let try_mirror = !state.torbox
                && (status >= 400 || orbit_transfer_retryable(status, self.code) || self.stalled);
            if !(try_mirror && unsafe { job_advance_mirror_locked(self.job) }) {
                let error = self.error();
                self.set_status(
                    c"error",
                    if error.is_empty() {
                        c"Transfer interrupted."
                    } else {
                        error
                    },
                );
            }
        }
    }
}

fn should_retry(
    status: libc::c_long,
    code: c_uint,
    torbox: bool,
    lost_direct: bool,
    stalled: bool,
    attempts_left: bool,
    resumable: bool,
) -> bool {
    !(torbox && lost_direct)
        && attempts_left
        && resumable
        && (orbit_transfer_retryable(status, code)
            || (torbox && matches!(status, 401 | 403 | 410))
            || (stalled && code != WRITE_ERROR))
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_finish(finish: *mut Finish) {
    let finish = unsafe { &mut *finish };
    finish.cleanup();
    let verified_missing = finish.verify_missing();
    let mut notice = [0; 512];
    {
        let _lock = OrbitLock::acquire();
        finish.finish_locked(verified_missing);
        unsafe {
            state_save_locked();
            if finish.done {
                orbit_transfer_complete_locked(finish.job);
            }
            diagnostics_event_locked(
                c"transfer-end".as_ptr(),
                finish.job,
                (*finish.response).status,
                finish.code as c_int,
            );
            let state = finish.state();
            if finish.done || CStr::from_ptr(state.status) == c"error" {
                orbit_transfer_finish_notice_locked(
                    finish.job,
                    finish.done,
                    notice.as_mut_ptr(),
                    notice.len(),
                );
            }
            if !finish.done {
                super::queue::drop_unstarted_locked(finish.job.cast());
            }
            orbit_state_wake_workers_locked();
        }
    }
    if notice[0] != 0 {
        unsafe { notify_download(notice.as_ptr(), finish.done) };
    }
    if finish.dir >= 0 {
        unsafe { libc::close(finish.dir) };
    }
    unsafe {
        OPENSSL_cleanse(
            (*finish.effective).url.as_mut_ptr().cast(),
            (*finish.effective).url.len(),
        );
        orbit_transfer_forget_storage(finish.transfer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_requires_identity_and_rejects_a_stalled_disk_failure() {
        assert!(should_retry(503, 0, false, false, false, true, true));
        assert!(!should_retry(503, 0, false, false, false, true, false));
        assert!(!should_retry(
            0,
            WRITE_ERROR,
            false,
            false,
            true,
            true,
            true
        ));
        assert!(should_retry(403, 0, true, false, false, true, true));
        assert!(!should_retry(403, 0, true, true, false, true, true));
    }
}
