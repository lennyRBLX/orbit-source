//! Checks a signed link caught by Orbit Zero before adding it to Downloads.
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    extract::copy_text,
    json::{self, Json},
    release::{Release, set, text},
    state_lock::OrbitLock,
    zero_worker::{SubmitError, Worker},
};

const WRONG_LINK: &CStr = /* i18n */ c"This download link doesn't match the selected option.";
const UNSUPPORTED: &CStr = /* i18n */ c"This option has no supported provider browser page.";
const DRIVE_MISSING: &CStr = /* i18n */ c"Reconnect the selected drive first.";
const UNAVAILABLE: &CStr = /* i18n */
    c"Orbit can't check download links right now. Restart Orbit, then try again.";
const BUSY: &CStr = /* i18n */ c"Orbit is already checking a download link. Try again shortly.";
const CHECKING: &CStr = /* i18n */ c"Checking the file before adding it to Downloads…";
const STOPPING: &CStr = /* i18n */ c"Orbit is stopping. Nothing was added to Downloads.";
const CHANGED: &CStr = /* i18n */
    c"The source or catalogue option changed. Open the download page again.";
const UNEXPECTED: &CStr = /* i18n */
    c"The provider did not return the expected file. Nothing was added to Downloads.";
const ADDED: &CStr = /* i18n */ c"Added to Downloads.";

type DriveVisitor = unsafe extern "C" fn(*mut c_void, *const c_void, u64, u64);

unsafe extern "C" {
    fn release_find_into_locked(id: *const c_char, out: *mut Release) -> *const Release;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn orbit_queue_stopping() -> bool;
    fn orbit_zero_visit_drive_locked(id: *const c_char, context: *mut c_void, visit: DriveVisitor);
    fn job_check_capture_locked(
        release: *const Release,
        drive: *const c_void,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
    fn job_create_captured_locked(
        release: *const Release,
        drive: *const c_void,
        etag: *const c_char,
        modified: *const c_char,
        error: *mut c_char,
        capacity: usize,
        result: *mut *mut c_void,
    ) -> c_int;
    fn orbit_http_download_id(job: *const c_void) -> *const c_char;
    fn random_hex(output: *mut c_char, bytes: usize);
    fn OPENSSL_cleanse(data: *mut c_void, length: usize);
    fn transfer_validate_capture(
        release: *mut Release,
        cancel: *const AtomicBool,
        etag: *mut c_char,
        modified: *mut c_char,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DriveIdentity {
    device: u64,
    inode: u64,
}

pub(super) fn with_drive_locked<F, Result>(id: &CStr, visit: F) -> Option<Result>
where
    F: FnOnce(*const c_void, DriveIdentity) -> Result,
{
    unsafe extern "C" fn receive<F, Result>(
        context: *mut c_void,
        storage: *const c_void,
        device: u64,
        inode: u64,
    ) where
        F: FnOnce(*const c_void, DriveIdentity) -> Result,
    {
        let (visit, result) = unsafe { &mut *context.cast::<(Option<F>, Option<Result>)>() };
        if let Some(visit) = visit.take() {
            *result = Some(visit(storage, DriveIdentity { device, inode }));
        }
    }
    let mut context = (Some(visit), None::<Result>);
    unsafe {
        orbit_zero_visit_drive_locked(
            id.as_ptr(),
            ptr::from_mut(&mut context).cast(),
            receive::<F, Result>,
        )
    };
    context.1
}

fn same_option(left: &Release, right: &Release) -> bool {
    left.size == right.size
        && [
            (left.source.as_slice(), right.source.as_slice()),
            (&left.game_id, &right.game_id),
            (&left.title_id, &right.title_id),
            (&left.filename, &right.filename),
            (&left.format, &right.format),
            (&left.sha256, &right.sha256),
            (&left.url, &right.url),
            (&left.browser_url, &right.browser_url),
        ]
        .into_iter()
        .all(|(left, right)| text(left) == text(right))
}

pub(super) struct SignedUrl(pub(super) [c_char; 2048]);

impl Drop for SignedUrl {
    fn drop(&mut self) {
        unsafe { OPENSSL_cleanse(self.0.as_mut_ptr().cast(), self.0.len()) };
    }
}

struct Candidate(Release);

impl Drop for Candidate {
    fn drop(&mut self) {
        let url = &mut self.0.url;
        unsafe { OPENSSL_cleanse(url.as_mut_ptr().cast(), url.len()) };
    }
}

#[derive(Clone, Copy)]
struct Status {
    id: [c_char; 33],
    release_id: [c_char; 24],
    message: [c_char; 256],
    job_id: [c_char; 24],
    queued: bool,
}

impl Status {
    const EMPTY: Self = Self {
        id: [0; 33],
        release_id: [0; 24],
        message: [0; 256],
        job_id: [0; 24],
        queued: false,
    };

    fn report(&mut self, message: &CStr) {
        set(&mut self.message, message.to_bytes());
    }
}

struct Request {
    status: Status,
    option: Release,
    storage_id: [c_char; 24],
    identity: DriveIdentity,
    url: SignedUrl,
}

static WORKER: Worker<Request, Status> = Worker::new(Status::EMPTY);

fn run(request: Request, cancel: &AtomicBool) -> Status {
    let mut status = request.status;
    if cancel.load(Ordering::SeqCst) {
        status.report(STOPPING);
        return status;
    }
    let mut candidate = Candidate(request.option);
    candidate.0.url.copy_from_slice(&request.url.0);
    // A signed desktop link never carries the PS5 browser's cookies or sign-in.
    candidate.0.viking_context = 0;
    candidate.0.viking_user = 0;
    candidate.0.viking_authenticated = false;

    let mut error = [0; 256];
    let mut etag = [0; 256];
    let mut modified = [0; 128];
    let invalid = unsafe {
        transfer_validate_capture(
            &mut candidate.0,
            cancel,
            etag.as_mut_ptr(),
            modified.as_mut_ptr(),
            error.as_mut_ptr(),
            error.len(),
        ) != 0
    };

    let _lock = OrbitLock::acquire();
    let mut storage = Release::empty();
    let current = unsafe { release_find_into_locked(request.option.id.as_ptr(), &mut storage) };
    if unsafe { orbit_queue_stopping() } || cancel.load(Ordering::SeqCst) {
        status.report(STOPPING);
    } else if current.is_null()
        || !same_option(unsafe { &*current }, &request.option)
        || !unsafe { source_enabled_locked(current.cast()) }
    {
        status.report(CHANGED);
    } else if invalid {
        status.report(if error[0] == 0 {
            UNEXPECTED
        } else {
            text(&error)
        });
    } else {
        let result = with_drive_locked(text(&request.storage_id), |drive, identity| {
            if identity != request.identity {
                return false;
            }
            let mut job = ptr::null_mut();
            let code = unsafe {
                job_create_captured_locked(
                    &candidate.0,
                    drive,
                    etag.as_ptr(),
                    modified.as_ptr(),
                    error.as_mut_ptr(),
                    error.len(),
                    &mut job,
                )
            };
            if matches!(code, 200 | 201) && !job.is_null() {
                let id = unsafe { CStr::from_ptr(orbit_http_download_id(job)) };
                set(&mut status.job_id, id.to_bytes());
                status.queued = true;
            }
            true
        });
        status.report(match (result, status.queued) {
            (_, true) => ADDED,
            (Some(true), _) => text(&error),
            _ => DRIVE_MISSING,
        });
    }
    status
}

#[unsafe(no_mangle)]
extern "C" fn zero_link_start() -> c_int {
    WORKER.start(run)
}

#[unsafe(no_mangle)]
extern "C" fn zero_link_stop() {
    WORKER.stop();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn zero_link_request(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let fail = |code, message: &CStr| {
        unsafe { copy_text(error, capacity, message.to_bytes()) };
        code
    };
    let url = unsafe { json::text(input, c"url") };
    let mut option = Release::empty();
    if url.is_empty() || url.count_bytes() >= option.url.len() {
        return fail(400, WRONG_LINK);
    }
    let storage_id = unsafe { json::text(input, c"storageId") };
    let identity = {
        let _lock = OrbitLock::acquire();
        let id = unsafe { json::text(input, c"releaseId") };
        let found = unsafe { release_find_into_locked(id.as_ptr(), &mut option) };
        if found.is_null() || !unsafe { provider_browser_supported(found.cast()) } {
            return fail(400, UNSUPPORTED);
        }
        let result = with_drive_locked(storage_id, |drive, identity| {
            let code = unsafe { job_check_capture_locked(found, drive, error, capacity) };
            (code, identity)
        });
        match result {
            None => return fail(409, DRIVE_MISSING),
            Some((200, identity)) => {
                option = unsafe { *found };
                identity
            }
            Some((code, _)) => return code,
        }
    };
    if !unsafe { provider_capture_url(&option, url.as_ptr()) } {
        return fail(400, WRONG_LINK);
    }
    let submit = WORKER.submit(|| {
        let mut status = Status {
            release_id: option.id,
            ..Status::EMPTY
        };
        unsafe { random_hex(status.id.as_mut_ptr(), 16) };
        status.report(CHECKING);
        let mut storage = [0; 24];
        set(&mut storage, storage_id.to_bytes());
        let mut signed = SignedUrl([0; 2048]);
        set(&mut signed.0, url.to_bytes());
        (
            Request {
                status,
                option,
                storage_id: storage,
                identity,
                url: signed,
            },
            status,
        )
    });
    match submit {
        Ok(()) => 202,
        Err(SubmitError::Unavailable) => fail(503, UNAVAILABLE),
        Err(SubmitError::Busy) => fail(409, BUSY),
    }
}

#[unsafe(no_mangle)]
extern "C" fn zero_link_busy() -> bool {
    WORKER.status().1
}

#[unsafe(no_mangle)]
extern "C" fn zero_link_status() -> *mut Json {
    let (status, checking) = WORKER.status();
    let id = text(&status.id);
    let job = text(&status.job_id);
    let state = if checking {
        c"checking"
    } else if id.is_empty() {
        c"idle"
    } else if status.queued {
        c"queued"
    } else {
        c"failed"
    };
    let object = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::add_text(object, c"id", id);
        json::add_text(object, c"releaseId", text(&status.release_id));
        json::add_text(object, c"state", state);
        json::add_text(object, c"message", text(&status.message));
        json::add_text(object, c"jobId", job);
    }
    object
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_detects_option_identity_changes() {
        let mut option = Release::empty();
        option.size = 4096;
        set(&mut option.filename, b"example.pkg");
        let mut current = option;
        set(&mut current.title, b"Updated display title");
        assert!(same_option(&current, &option));
        set(&mut current.browser_url, b"https://different.example/file");
        assert!(!same_option(&current, &option));
        current = option;
        current.size += 1;
        assert!(!same_option(&current, &option));
    }
}
