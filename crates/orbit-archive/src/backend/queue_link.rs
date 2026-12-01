use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

use super::{
    extract::copy_text,
    queue::active,
    queue_storage::{open_directory, pinned_download_fits},
    release::{Release, text},
};

#[repr(C)]
struct LinkState {
    url: *const c_char,
    etag: *const c_char,
    modified: *const c_char,
    status: *const c_char,
    error: *const c_char,
    retry_at: i64,
    attempts: c_uint,
    pause: bool,
    cancel: bool,
}

#[repr(C)]
struct LinkJob {
    state: LinkState,
    release: *const Release,
    release_id: *const c_char,
    filename: *const c_char,
    delivery: *const c_char,
    total: i64,
    received: i64,
    retry_worker: bool,
    archive_ready: bool,
    browser_pending: bool,
    awaits_replacement: bool,
}

unsafe extern "C" {
    fn orbit_queue_link(job: *const c_void) -> LinkJob;
    fn orbit_queue_write_link_locked(job: *mut c_void, update: *const LinkState);
    fn orbit_queue_stopping() -> bool;
    fn orbit_queue_can_save() -> bool;
    fn orbit_state_wake_workers_locked();
    fn state_save_locked() -> c_int;
    fn storage_rebind_locked(job: *mut c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn link_url_allowed(url: *const c_char) -> bool;
    fn job_assign_remote_file_locked(
        job: *mut c_void,
        release: *const Release,
        error: *mut c_char,
        cap: usize,
    ) -> bool;
}

impl LinkJob {
    fn release(&self) -> &Release {
        unsafe { &*self.release }
    }

    fn status(&self) -> &[u8] {
        unsafe { CStr::from_ptr(self.state.status) }.to_bytes()
    }

    fn awaiting_link(&self) -> bool {
        matches!(self.status(), b"paused" | b"error")
            && !self.archive_ready
            && (self.release().compression[0] == 0 || self.received < self.total)
    }

    fn can_replace(&self) -> bool {
        text(&self.release().source) == c"link"
            && self.awaiting_link()
            && !active(self.status(), self.retry_worker)
    }

    fn can_refresh(&self) -> bool {
        !self.awaits_replacement
            && self.awaiting_link()
            && !self.browser_pending
            && unsafe { CStr::from_ptr(self.delivery) } != c"torbox"
            && matches!(
                text(&self.release().source).to_bytes(),
                b"vikingfile" | b"akirabox" | b"datanodes" | b"1fichier"
            )
            && unsafe { provider_browser_supported(self.release.cast()) }
    }

    fn identity(&self) -> (&CStr, &CStr) {
        unsafe {
            (
                CStr::from_ptr(self.state.etag),
                CStr::from_ptr(self.state.modified),
            )
        }
    }

    fn commit(&self, job: *mut c_void, file: &Release, etag: &CStr, modified: &CStr) -> bool {
        // Save only the fields being changed. A failed write leaves the resume map intact.
        let [url, etag_before, modified_before, status, error] = [
            self.state.url,
            self.state.etag,
            self.state.modified,
            self.state.status,
            self.state.error,
        ]
        .map(|field| unsafe { CStr::from_ptr(field) }.to_owned());
        let previous = LinkState {
            url: url.as_ptr(),
            etag: etag_before.as_ptr(),
            modified: modified_before.as_ptr(),
            status: status.as_ptr(),
            error: error.as_ptr(),
            ..self.state
        };
        let next = LinkState {
            url: file.url.as_ptr(),
            etag: etag.as_ptr(),
            modified: modified.as_ptr(),
            status: c"queued".as_ptr(),
            error: c"".as_ptr(),
            retry_at: 0,
            attempts: 0,
            pause: false,
            cancel: false,
        };
        unsafe {
            orbit_queue_write_link_locked(job, &next);
            if state_save_locked() == 0 {
                orbit_state_wake_workers_locked();
                return true;
            }
            orbit_queue_write_link_locked(job, &previous);
        }
        false
    }
}

/// The caller holds orbit.mutex and keeps the queue slot alive.
pub(super) unsafe fn job_is_pasted_link(job: *const c_void) -> bool {
    !job.is_null() && text(&unsafe { orbit_queue_link(job) }.release().source) == c"link"
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_can_replace_link(job: *const c_void) -> bool {
    !job.is_null() && unsafe { orbit_queue_link(job) }.can_replace()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_complete_provider_link_locked(
    job: *mut c_void,
    file: *const Release,
    etag: *const c_char,
    modified: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let fail = |message: &[u8]| {
        unsafe { copy_text(error, cap, message) };
        409
    };
    if !save_allowed() || job.is_null() || file.is_null() {
        return fail(b"This provider download is no longer available.");
    }
    let view = unsafe { orbit_queue_link(job) };
    let file = unsafe { &*file };
    if text(&view.release().source) != c"link"
        || view.release().browser_url[0] == 0
        || view.status() != b"verifying"
        || unsafe { CStr::from_ptr(view.delivery) } != c"direct"
        || view.release().id() != file.id()
        || (view.total > 0 && view.total != file.size)
        || file.size <= 0
        || unsafe { CStr::from_ptr(view.filename) } != text(&file.filename)
        || !unsafe { provider_capture_url(view.release, file.url.as_ptr()) }
    {
        return fail(b"The provider returned a different file. The download was kept for retry.");
    }
    if view.total == 0
        && !unsafe { job_assign_remote_file_locked(job, file, error, cap) }
    {
        return 409;
    }
    let view = unsafe { orbit_queue_link(job) };
    let (etag, modified) = unsafe { (CStr::from_ptr(etag), CStr::from_ptr(modified)) };
    if view.commit(job, file, etag, modified) {
        200
    } else {
        fail(b"Could not persist the queue.")
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_can_refresh_link(job: *const c_void) -> bool {
    !job.is_null() && unsafe { orbit_queue_link(job) }.can_refresh()
}

fn save_allowed() -> bool {
    unsafe { !orbit_queue_stopping() && orbit_queue_can_save() }
}

const UNAVAILABLE: &[u8] = b"Queue state cannot be saved. Try again after restarting Orbit.";

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_replace_link_locked(
    job: *mut c_void,
    file: *const Release,
    etag: *const c_char,
    modified: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let fail = |status, message| {
        unsafe { copy_text(error, cap, message) };
        status
    };
    if !save_allowed() {
        return fail(503, UNAVAILABLE);
    }
    if job.is_null() {
        return fail(409, b"Pause the download first, or wait until it stops.");
    }
    let view = unsafe { orbit_queue_link(job) };
    if !view.can_replace() {
        return fail(409, b"Pause the download first, or wait until it stops.");
    }
    let file = unsafe { *file };
    if !unsafe { link_url_allowed(file.url.as_ptr()) } || file.size != view.total {
        return fail(
            409,
            b"This link is for a different file (its size differs). Your partial file was kept.",
        );
    }
    let (etag, modified) = unsafe { (CStr::from_ptr(etag), CStr::from_ptr(modified)) };
    let (before_etag, before_modified) = view.identity();
    if view.received > 0
        && ((!before_etag.is_empty() && !etag.is_empty() && before_etag != etag)
            || (before_etag.is_empty()
                && etag.is_empty()
                && !before_modified.is_empty()
                && !modified.is_empty()
                && before_modified != modified))
    {
        return fail(
            409,
            b"This link is for a different copy of the file. Your partial file was kept.",
        );
    }
    if view.commit(job, &file, etag, modified) {
        200
    } else {
        fail(503, b"Could not persist the queue.")
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_refresh_link_locked(
    job: *mut c_void,
    file: *const Release,
    pin: *const c_void,
    etag: *const c_char,
    modified: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let fail = |status, message| {
        unsafe { copy_text(error, cap, message) };
        status
    };
    if !save_allowed() {
        return fail(503, UNAVAILABLE);
    }
    let changed: &[u8] = b"This download changed. Open its download page again.";
    if job.is_null() {
        return fail(409, changed);
    }
    let view = unsafe { orbit_queue_link(job) };
    let before = view.release();
    let file = unsafe { *file };
    if !view.can_refresh()
        || !unsafe { source_enabled_locked(view.release.cast()) }
        || unsafe { CStr::from_ptr(view.release_id) } != file.id()
        || text(&before.source) != text(&file.source)
        || unsafe { CStr::from_ptr(view.filename) } != text(&file.filename)
        || text(&before.browser_url) != text(&file.browser_url)
        || view.total != file.size
        || text(&before.compression) != text(&file.compression)
        || before.extracted_size != file.extracted_size
        || before.archive_unverified != file.archive_unverified
        || !unsafe { provider_capture_url(&file, file.url.as_ptr()) }
    {
        return fail(409, changed);
    }
    let (etag, modified) = unsafe { (CStr::from_ptr(etag), CStr::from_ptr(modified)) };
    let (before_etag, before_modified) = view.identity();
    let identity_changed = if !before_etag.is_empty() {
        before_etag != etag
    } else if !before_modified.is_empty() {
        before_modified != modified
    } else {
        view.received > 0
    };
    if (etag.is_empty() && modified.is_empty()) || identity_changed {
        return fail(
            409,
            b"The provider file changed. Your partial file was kept.",
        );
    }
    unsafe { storage_rebind_locked(job) };
    if !unsafe { pinned_download_fits(job, pin) } {
        return fail(
            409,
            b"Reconnect the original drive and check its free space.",
        );
    }
    let Some(dir) = (unsafe { open_directory(job) }) else {
        return fail(409, b"Cannot open the original homebrew folder.");
    };
    drop(dir);
    // The drive can be rebound above, so refresh the borrowed view before saving.
    let view = unsafe { orbit_queue_link(job) };
    if view.commit(job, &file, etag, modified) {
        200
    } else {
        fail(503, b"Could not persist the queue.")
    }
}
