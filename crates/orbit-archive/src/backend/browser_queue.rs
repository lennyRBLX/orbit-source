use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr,
};

use super::super::super::{extract::copy_text, http_response::Message, release::Release};
use super::super::lifecycle;
use super::{
    QUEUED, Work, job_find, orbit_browser_worker_job_id, orbit_browser_worker_job_locked,
    source_enabled_locked, state,
};

pub(super) const VERIFY_STOPPED: &CStr =
    /* i18n */
    c"Verification stopped. Return to Orbit to try again.";

#[repr(C)]
struct Admission {
    busy: bool,
    ready: bool,
    stopped: bool,
    available: bool,
}

unsafe extern "C" {
    fn orbit_browser_queue_admission_locked() -> Admission;
    fn orbit_browser_start_worker_locked() -> c_int;
    fn orbit_browser_job_release(job: *const c_void) -> *const Release;
    fn orbit_browser_queue_id_locked(id: *const c_char);
    fn orbit_browser_queue_mirror_locked(job: *const c_void) -> *const c_char;
    fn orbit_browser_queue_storage_locked() -> *const c_void;
    fn orbit_browser_queue_record_locked(job: *const c_void);
    fn orbit_browser_queue_clear_phase_locked(job: *mut c_void);
    fn orbit_browser_queue_verified_locked(
        job: *mut c_void,
        accepted: bool,
        etag: *const c_char,
        modified: *const c_char,
    );
    fn orbit_browser_cancel_locked();
    fn job_assign_remote_file_locked(
        job: *mut c_void,
        release: *const Release,
        error: *mut c_char,
        cap: usize,
    ) -> bool;
    fn job_advance_mirror_locked(job: *mut c_void) -> bool;
    fn job_refresh_link_locked(
        job: *mut c_void,
        release: *const Release,
        storage: *const c_void,
        etag: *const c_char,
        modified: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn job_create_captured_locked(
        release: *const Release,
        storage: *const c_void,
        etag: *const c_char,
        modified: *const c_char,
        error: *mut c_char,
        cap: usize,
        job: *mut *mut c_void,
    ) -> c_int;
    fn job_create_torbox_recovery_locked(
        selected: *const Release,
        route: *const Release,
        storage: *const c_void,
        error: *mut c_char,
        cap: usize,
        job: *mut *mut c_void,
    ) -> c_int;
    fn debrid_resume_after_missing_locked(job: *mut c_void, route: *const Release) -> bool;
    fn orbit_transfer_set_status_locked(
        job: *mut c_void,
        status: *const c_char,
        error: *const c_char,
    );
    fn orbit_state_wake_workers_locked();
    fn state_save_locked() -> c_int;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn browser_start_queued_locked(
    job: *mut c_void,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let admission = unsafe { orbit_browser_queue_admission_locked() };
    if admission.busy {
        return 0;
    }
    if !admission.ready
        || admission.stopped
        || !admission.available
        || unsafe { orbit_browser_start_worker_locked() } != 0
    {
        unsafe { copy_text(error, cap, super::super::PROVIDER_START.to_bytes()) };
        return -1;
    }
    unsafe {
        orbit_browser_queue_id_locked(orbit_browser_worker_job_id(job));
        lifecycle::download_locked(
            &*orbit_browser_job_release(job),
            ptr::null(),
            ptr::null(),
            false,
            c"",
            true,
        );
    }
    1
}

#[derive(Debug, Eq, PartialEq)]
enum Completion {
    Paused,
    Cancelled,
    Verified,
    TryMirror,
}

fn completion(paused: bool, cancelled: bool, verified: bool) -> Completion {
    if paused {
        Completion::Paused
    } else if cancelled {
        Completion::Cancelled
    } else if verified {
        Completion::Verified
    } else {
        Completion::TryMirror
    }
}

fn set_status(job: *mut c_void, status: &CStr, error: Option<&CStr>) {
    unsafe {
        orbit_transfer_set_status_locked(
            job,
            status.as_ptr(),
            error.map_or(ptr::null(), CStr::as_ptr),
        )
    };
}

// The worker holds the state mutex across the read, queue assignment and session update.
pub(super) fn finish_locked(
    work: &Work,
    release: &Release,
    etag: &CStr,
    modified: &CStr,
    error: &mut Message,
    ok: bool,
) {
    let job = unsafe { job_find(work.queued().as_ptr()) };
    if job.is_null() {
        return;
    }
    let row = unsafe { orbit_browser_worker_job_locked(job) };
    if !row.browser_pending || unsafe { CStr::from_ptr(row.status) } != c"verifying" {
        return;
    }
    unsafe { orbit_browser_queue_clear_phase_locked(job) };
    let paused = work.orbit_stopped
        || work.stopped
        || row.paused
        || !unsafe { source_enabled_locked(orbit_browser_job_release(job).cast()) };

    let outcome = completion(paused, row.cancelled || work.cancelled, ok);
    let status = match outcome {
        Completion::Paused => c"paused",
        Completion::Cancelled => c"cancelled",
        Completion::Verified => {
            set_status(job, c"queued", None);
            unsafe {
                orbit_browser_queue_verified_locked(job, true, etag.as_ptr(), modified.as_ptr())
            };
            if unsafe {
                job_assign_remote_file_locked(job, release, error.0.as_mut_ptr(), error.0.len())
            } {
                unsafe { orbit_browser_queue_record_locked(job) };
                state(c"queued", QUEUED);
                unsafe { orbit_state_wake_workers_locked() };
                return;
            }
            unsafe { orbit_browser_queue_verified_locked(job, false, c"".as_ptr(), c"".as_ptr()) };
            c"error"
        }
        Completion::TryMirror => {
            if unsafe { job_advance_mirror_locked(job) } {
                unsafe { orbit_browser_queue_record_locked(job) };
                state(
                    c"queued",
                    /* i18n */ c"Trying another download option.",
                );
                save_and_wake();
                return;
            }
            c"error"
        }
    };
    if status == c"error" {
        let message = if error.text().is_empty() {
            VERIFY_STOPPED
        } else {
            error.text()
        };
        set_status(job, status, Some(message));
        state(c"failed", message);
        if unsafe { super::super::super::queue::drop_unstarted_no_space_locked(job) } {
            // The row was removed and saved; only wake the queue.
            unsafe { orbit_state_wake_workers_locked() };
            return;
        }
    } else {
        set_status(job, status, None);
        state(c"cancelled", /* i18n */ c"Verification cancelled");
    }
    save_and_wake();
}

fn save_and_wake() {
    unsafe {
        state_save_locked();
        orbit_state_wake_workers_locked();
    }
}

pub(super) fn commit_locked(
    work: &Work,
    release: &Release,
    etag: &CStr,
    modified: &CStr,
    error: &mut Message,
) -> c_int {
    let refresh = unsafe { CStr::from_ptr(orbit_browser_worker_job_id(work.refresh)) };
    let storage = unsafe { orbit_browser_queue_storage_locked() };
    let mut job = ptr::null_mut();
    let code = if refresh.is_empty() {
        unsafe {
            job_create_captured_locked(
                release,
                storage,
                etag.as_ptr(),
                modified.as_ptr(),
                error.0.as_mut_ptr(),
                error.0.len(),
                &mut job,
            )
        }
    } else {
        job = unsafe { job_find(refresh.as_ptr()) };
        unsafe {
            job_refresh_link_locked(
                job,
                release,
                storage,
                etag.as_ptr(),
                modified.as_ptr(),
                error.0.as_mut_ptr(),
                error.0.len(),
            )
        }
    };
    if matches!(code, 200 | 201) {
        unsafe { orbit_browser_queue_record_locked(job) };
    }
    code
}

pub(super) fn mirror_locked(work: &Work) -> Option<&CStr> {
    let id = work.queued();
    if id.is_empty() {
        return None;
    }
    let job = unsafe { job_find(id.as_ptr()) };
    if job.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(orbit_browser_queue_mirror_locked(job)) })
}

pub(super) fn recover_locked(selected: &Release, route: &Release) -> bool {
    let work = Work::locked();
    let mut job = if work.queued().is_empty() {
        ptr::null_mut()
    } else {
        unsafe { job_find(work.queued().as_ptr()) }
    };
    if job.is_null() {
        let mut error = Message::new();
        let code = unsafe {
            job_create_torbox_recovery_locked(
                selected,
                route,
                orbit_browser_queue_storage_locked(),
                error.0.as_mut_ptr(),
                error.0.len(),
                &mut job,
            )
        };
        if code != 201 {
            return false;
        }
    } else {
        if !unsafe { debrid_resume_after_missing_locked(job, route) } {
            return false;
        }
        if unsafe { state_save_locked() } != 0 {
            set_status(job, c"error", None);
            state(c"failed", /* i18n */ c"Could not persist the queue.");
            return true;
        }
    }
    unsafe { orbit_browser_queue_record_locked(job) };
    lifecycle::stay_in_orbit_locked();
    state(c"queued", QUEUED);
    unsafe { orbit_state_wake_workers_locked() };
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn browser_job_changed_locked(id: *const c_char) -> bool {
    let work = Work::locked();
    if !unsafe { orbit_browser_queue_admission_locked() }.busy {
        return false;
    }
    let mut owned = false;
    let changed = unsafe { CStr::from_ptr(id) };
    let refresh = unsafe { CStr::from_ptr(orbit_browser_worker_job_id(work.refresh)) };
    if !refresh.is_empty() && refresh == changed {
        owned = true;
        unsafe { orbit_browser_cancel_locked() };
    }
    if !work.queued().is_empty() && work.queued() == changed {
        owned = true;
        let job = unsafe { job_find(id) };
        if !job.is_null() {
            let row = unsafe { orbit_browser_worker_job_locked(job) };
            if row.paused || row.cancelled {
                unsafe { orbit_browser_cancel_locked() };
            }
        }
    }
    owned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_verification_prioritizes_stop_then_cancel_before_handoff() {
        assert_eq!(completion(true, true, true), Completion::Paused);
        assert_eq!(completion(false, true, true), Completion::Cancelled);
        assert_eq!(completion(false, false, true), Completion::Verified);
        assert_eq!(completion(false, false, false), Completion::TryMirror);
    }
}
