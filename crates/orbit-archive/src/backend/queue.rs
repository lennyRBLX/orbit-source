use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_void};

use super::{
    extract::copy_text,
    json::{self, Json},
    queue_storage::{
        job_delete_partial_locked, job_unstarted_locked, orbit_queue_job_removable, partial_name,
    },
    state_lock::{JobSnapshot, OrbitLock, orbit_job_replace_slot_locked},
    storage::storage_rebind_locked,
};

#[path = "queue_admission.rs"]
mod admission;

fn partial_of(partial: &[u8], filename: &[u8]) -> bool {
    partial.len() == filename.len() + 5
        && partial[..filename.len()].eq_ignore_ascii_case(filename)
        && partial[filename.len()..].eq_ignore_ascii_case(b".part")
}

pub(super) fn filenames_overlap(a: &[u8], b: &[u8]) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && (a.eq_ignore_ascii_case(b) || partial_of(a, b) || partial_of(b, a))
}

pub(super) fn contains_path(parent: &[u8], path: &[u8]) -> bool {
    !parent.is_empty()
        && path
            .get(..parent.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(parent))
        && matches!(path.get(parent.len()), None | Some(b'/'))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_queue_waiting(status: *const c_char, retry: bool) -> bool {
    !retry
        && matches!(
            unsafe { CStr::from_ptr(status) }.to_bytes(),
            b"queued" | b"paused" | b"retrying"
        )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_queue_active(status: *const c_char, retry: bool) -> bool {
    active(unsafe { CStr::from_ptr(status) }.to_bytes(), retry)
}

pub(super) fn active(status: &[u8], retry: bool) -> bool {
    retry
        || matches!(
            status,
            b"downloading" | b"verifying" | b"extracting" | b"inspecting" | b"waiting-extraction"
        )
}

pub(super) fn remaining_bytes(
    total: i64,
    received: i64,
    allocated: u64,
    unpacking: bool,
    inspected: i64,
    expected: i64,
    staged: i64,
) -> u64 {
    let positive = |value: i64| value.max(0) as u64;
    let downloaded = positive(received).max(allocated);
    let download_left = positive(total).saturating_sub(downloaded);
    if !unpacking {
        return download_left;
    }
    let uncompressed = positive(if inspected > 0 { inspected } else { expected });
    download_left.saturating_add(uncompressed.saturating_sub(positive(staged)))
}

pub(super) fn fits_bytes(free: u64, pending: u64, held: u64, size: u64) -> bool {
    const MARGIN: u64 = 16 * 1024 * 1024;
    free.checked_sub(pending.saturating_add(held))
        .and_then(|available| available.checked_sub(size))
        .is_some_and(|available| available >= MARGIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_preserves_an_empty_partial_and_creation_claims_it() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        let fd = std::fs::File::open(directory.path()).unwrap();
        let partial = directory.path().join("game.zip.part");
        std::fs::write(&partial, []).unwrap();
        let available = |dry_run, claimed| {
            destination_available(
                fd.as_raw_fd(),
                c"game.zip",
                c"/storage",
                None,
                dry_run,
                || claimed,
            )
        };
        assert!(!available(true, true));
        assert!(available(true, false));
        assert!(partial.exists());
        assert!(available(false, false));
        assert!(!partial.exists());
    }

    #[test]
    fn reordering_selects_the_nearest_waiting_job_and_preserves_ties() {
        let candidates = [(1, 3), (2, 6), (3, 6), (4, 11), (5, 10)];
        assert_eq!(nearest(candidates.into_iter(), 10, true), Some((2, 6)));
        assert_eq!(nearest(candidates.into_iter(), 10, false), Some((4, 11)));
        assert_eq!(nearest(candidates.into_iter(), 1, true), None);
    }

    #[test]
    fn reserves_only_remaining_unpacked_and_download_bytes() {
        assert_eq!(remaining_bytes(100, 20, 40, false, 500, 200, 0), 60);
        assert_eq!(remaining_bytes(100, 20, 40, true, 500, 200, 400), 160);
        assert_eq!(remaining_bytes(100, 20, 400, true, 0, 200, 400), 0);
        assert!(!fits_bytes(u64::MAX, u64::MAX - 1, 10, 0));
    }

    #[test]
    fn reserves_partial_names_and_matches_complete_path_components() {
        assert!(filenames_overlap(b"Game.zip", b"game.zip.PART"));
        assert!(!filenames_overlap(b"Game.zip", b"game.zip.part2"));
        assert!(contains_path(b"/data/Game", b"/data/game/file"));
        assert!(!contains_path(b"/data/Game", b"/data/GameTwo/file"));
    }
}

#[repr(C)]
struct ActionJob {
    status: *const c_char,
    order: c_uint,
    replacement: bool,
    awaiting_replacement: bool,
    history_removing: bool,
    retry_worker: bool,
    browser_pending: bool,
}

unsafe extern "C" {
    fn orbit_queue_action_job(job: *mut c_void) -> ActionJob;
    fn orbit_queue_cancel_browser(job: *mut c_void) -> bool;
    fn orbit_queue_stopping() -> bool;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_queue_set_order(job: *mut c_void, order: c_uint);
    fn orbit_queue_write_status(job: *mut c_void, status: *const c_char);
    fn orbit_queue_write_pause(job: *mut c_void, pause: bool);
    fn orbit_queue_write_cancel(job: *mut c_void, cancel: bool, remove: bool);
    fn orbit_queue_write_retry(
        job: *mut c_void,
        attempts: c_uint,
        retry_at: i64,
        watch: i64,
        retries: c_uint,
    );
    fn orbit_queue_write_error(job: *mut c_void, error: *const c_char);
    fn orbit_queue_password_slot_locked(
        job: *mut c_void,
        cap: *mut usize,
        ready: *mut bool,
    ) -> *mut c_char;
    fn orbit_state_wake_workers_locked();
    fn diagnostics_event_locked(
        action: *const c_char,
        job: *const c_void,
        http_status: c_long,
        curl_code: c_int,
    );
    fn orbit_queue_hold_paths_locked(which: c_int, path: *const c_char, source: *const c_char);
    fn orbit_queue_hold_device_locked(which: c_int, device: u64);
    fn orbit_queue_hold_bytes_locked(which: c_int, bytes: u64);
    fn orbit_queue_hold_clear_locked(which: c_int);
    fn state_save_locked() -> c_int;
}

/// Reserve names before checking which jobs are using them. A new queue
/// admission sees these paths, and existing jobs appear in the later check.
#[unsafe(no_mangle)]
extern "C" fn storage_hold_paths(which: c_int, path: *const c_char, source: *const c_char) {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_queue_hold_paths_locked(which, path, source) };
}

#[unsafe(no_mangle)]
extern "C" fn orbit_queue_hold_space(which: c_int, device: u64, bytes: u64) {
    let _lock = OrbitLock::acquire();
    unsafe {
        orbit_queue_hold_device_locked(which, device);
        orbit_queue_hold_bytes_locked(which, bytes);
    }
}

#[unsafe(no_mangle)]
extern "C" fn storage_hold_left(which: c_int, bytes: u64) {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_queue_hold_bytes_locked(which, bytes) };
}

#[unsafe(no_mangle)]
extern "C" fn storage_hold_clear(which: c_int) {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_queue_hold_clear_locked(which) };
}

unsafe fn publish_locked(job: *const c_void, action: &CStr) {
    unsafe {
        orbit_state_wake_workers_locked();
        diagnostics_event_locked(action.as_ptr(), job, 0, 0);
    }
}

struct Reply {
    error: *mut c_char,
    capacity: usize,
}
impl Reply {
    fn fail(&self, status: c_int, message: &CStr) -> c_int {
        if self.capacity != 0 {
            let bytes = message.to_bytes();
            let count = bytes.len().min(self.capacity - 1);
            // The caller supplied a writable error buffer for this operation.
            unsafe {
                self.error
                    .cast::<u8>()
                    .copy_from_nonoverlapping(bytes.as_ptr(), count);
                self.error.add(count).write(0);
            }
        }
        status
    }

    fn conflict(&self, message: &CStr) -> c_int {
        self.fail(409, message)
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_password_locked(
    job: *mut c_void,
    password: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let reply = Reply { error, capacity };
    let view = unsafe { orbit_queue_action_job(job) };
    let mut max = 0;
    let mut ready = false;
    let slot = unsafe { orbit_queue_password_slot_locked(job, &mut max, &mut ready) };
    if !ready
        || !matches!(
            unsafe { CStr::from_ptr(view.status) }.to_bytes(),
            b"error" | b"paused"
        )
    {
        return reply
            .conflict(c"Pause extraction or wait for it to finish before entering a password.");
    }
    let password = if password.is_null() {
        b"".as_slice()
    } else {
        unsafe { CStr::from_ptr(password) }.to_bytes()
    };
    if let Some(message) = password_error(password, max) {
        return reply.fail(400, message);
    }
    let Some(previous) = (unsafe { JobSnapshot::copy_locked(job) }) else {
        return reply.fail(503, c"Could not save the archive password.");
    };
    unsafe { copy_text(slot, max, password) };
    let code = unsafe { job_action_locked(job, c"retry".as_ptr(), false, error, capacity) };
    if code != 200 {
        unsafe { orbit_job_replace_slot_locked(job, previous.as_ptr()) };
    }
    code
}

pub(super) fn password_error(password: &[u8], capacity: usize) -> Option<&'static CStr> {
    if password.is_empty() || password.len() >= capacity {
        return Some(c"Enter an archive password of up to 128 bytes.");
    }
    if password.iter().any(|&byte| byte < 32 || byte == 127) {
        return Some(c"The archive password cannot contain control characters.");
    }
    None
}

/// Byte offset of a partition without multiplying the full byte count.
#[unsafe(no_mangle)]
pub(super) extern "C" fn range_boundary(size: i64, count: u32, index: u32) -> i64 {
    let count = i64::from(count);
    let index = i64::from(index);
    (size / count) * index + ((size % count) * index) / count
}

fn nearest<T>(
    available: impl Iterator<Item = (T, c_uint)>,
    order: c_uint,
    up: bool,
) -> Option<(T, c_uint)> {
    available
        .filter(|(_, candidate)| {
            if up {
                *candidate < order
            } else {
                *candidate > order
            }
        })
        .min_by_key(|(_, candidate)| order.abs_diff(*candidate))
}

unsafe fn reorder(job: *mut c_void, view: &ActionJob, up: bool, reply: &Reply) -> c_int {
    if !unsafe { orbit_queue_waiting(view.status, view.retry_worker) } {
        return reply.conflict(c"Only waiting downloads can be reordered.");
    }
    let count = unsafe { orbit_queue_action_count() };
    let candidates = (0..count).filter_map(|index| {
        let other = unsafe { orbit_queue_action_at(index) };
        if job == other {
            return None;
        }
        let view = unsafe { orbit_queue_action_job(other) };
        unsafe { orbit_queue_waiting(view.status, view.retry_worker) }
            .then_some((other, view.order))
    });
    let Some((other, order)) = nearest(candidates, view.order, up) else {
        return 200;
    };
    unsafe {
        orbit_queue_set_order(job, order);
        orbit_queue_set_order(other, view.order);
    }
    if unsafe { state_save_locked() } == 0 {
        return 200;
    }
    unsafe {
        orbit_queue_set_order(job, view.order);
        orbit_queue_set_order(other, order);
    }
    reply.fail(503, c"Could not save queue order.")
}

unsafe fn forget_job(job: *mut c_void) -> bool {
    let Some(snapshot) = (unsafe { JobSnapshot::copy_locked(job) }) else {
        return false;
    };
    unsafe { orbit_job_replace_slot_locked(job, std::ptr::null()) };
    if unsafe { state_save_locked() } == 0 {
        return true;
    }
    unsafe { orbit_job_replace_slot_locked(job, snapshot.as_ptr()) };
    false
}

#[repr(C)]
struct Failure {
    status: *const c_char,
    error: *const c_char,
    received: i64,
}

unsafe extern "C" {
    fn orbit_queue_failure(job: *const c_void) -> Failure;
}

/// Removes a download that failed or was cancelled before it wrote anything:
/// no bytes received and no partial file on its drive. Nothing is lost, and
/// keeping the row would only block its filename, reserve space and clutter
/// Downloads and the history of its source. The caller holds orbit.mutex.
pub(super) unsafe fn drop_unstarted_locked(job: *mut c_void) -> bool {
    if job.is_null() || unsafe { orbit_queue_stopping() } {
        return false;
    }
    let failure = unsafe { orbit_queue_failure(job) };
    let status = unsafe { CStr::from_ptr(failure.status) }.to_bytes();
    let view = unsafe { orbit_queue_action_job(job) };
    matches!(status, b"error" | b"cancelled")
        && failure.received <= 0
        && !view.replacement
        && !view.awaiting_replacement
        && !view.history_removing
        && !view.retry_worker
        && !view.browser_pending
        && unsafe { job_unstarted_locked(job) }
        && unsafe { forget_job(job) }
}

/// Clears every failed or cancelled download that never received a byte.
pub(super) unsafe fn prune_unstarted_locked() {
    let mut index = 0;
    while index < unsafe { orbit_queue_action_count() } {
        let mut order = 0;
        let present = !unsafe { orbit_state_job_row(index, &mut order) }.is_null();
        // A forgotten slot is emptied in place, so the index stays valid.
        if present {
            unsafe { drop_unstarted_locked(orbit_queue_action_at(index)) };
        }
        index += 1;
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn history_clear_locked(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let reply = Reply { error, capacity };
    let filter = unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"status".as_ptr()) };
    let status = unsafe { json::text(input, c"status") };
    if !filter.is_null() && !matches!(status.to_bytes(), b"complete" | b"cancelled") {
        return reply.fail(400, c"History status must be complete or cancelled.");
    }
    if unsafe { orbit_queue_stopping() } {
        return reply.fail(503, c"Orbit is stopping.");
    }
    let mut backups = Vec::new();
    for index in 0..unsafe { orbit_queue_action_count() } {
        let mut order = 0;
        if unsafe { orbit_state_job_row(index, &mut order) }.is_null() {
            continue;
        }
        let slot = unsafe { orbit_queue_action_at(index) };
        let view = unsafe { orbit_queue_action_job(slot) };
        if (!filter.is_null() && unsafe { CStr::from_ptr(view.status) } != status)
            || !unsafe { orbit_queue_job_removable(slot) }
        {
            continue;
        }
        let Some(snapshot) = (unsafe { JobSnapshot::copy_locked(slot) }) else {
            return reply.fail(503, c"Could not clear history.");
        };
        backups.push((slot, snapshot));
    }
    // Only these inactive slots are changed or copied back on save failure.
    for (slot, _) in &backups {
        unsafe { orbit_job_replace_slot_locked(*slot, std::ptr::null()) };
    }
    if unsafe { state_save_locked() } == 0 {
        return 200;
    }
    for (slot, snapshot) in backups {
        unsafe { orbit_job_replace_slot_locked(slot, snapshot.as_ptr()) };
    }
    reply.fail(503, c"Could not save history changes.")
}

/// The native queue mutex serializes every caller of this entry point.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_action_locked(
    job: *mut c_void,
    action: *const c_char,
    remove_files: bool,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let reply = Reply { error, capacity };
    let action = unsafe { CStr::from_ptr(action) };
    let action_text = action.to_bytes();
    let view = unsafe { orbit_queue_action_job(job) };
    let history = matches!(action_text, b"remove" | b"forget" | b"delete");
    if view.awaiting_replacement || (view.replacement && history) {
        return reply.conflict(c"Finish or cancel the replacement in Library.");
    }
    if view.history_removing {
        return reply.conflict(c"Wait for file removal to finish.");
    }
    let browser_owned = unsafe { orbit_queue_cancel_browser(job) };
    if unsafe { orbit_queue_stopping() } {
        return reply.fail(503, c"Orbit is stopping. Reconnect after restarting it.");
    }
    let status = unsafe { CStr::from_ptr(view.status) }.to_bytes();
    // A provider-page verification that no browser session owns any more has
    // no worker left to observe the cancel flag, so it is stopped here.
    let orphaned = status == b"verifying"
        && view.browser_pending
        && !view.retry_worker
        && !browser_owned;
    let active = !orphaned && unsafe { orbit_queue_active(view.status, view.retry_worker) };
    if history {
        if action_text == b"remove" {
            unsafe { storage_rebind_locked(job) };
            if !unsafe { orbit_queue_job_removable(job) } {
                return reply.conflict(c"Only completed or cancelled history can be removed. Reconnect the original drive and delete any kept partial file first.");
            }
        } else {
            if status != b"cancelled" {
                return reply.conflict(c"Only cancelled downloads can be deleted.");
            }
            // Forget only removes history, including when the drive is unavailable.
            if action_text == b"delete"
                && unsafe { job_delete_partial_locked(job, error, capacity) } != 0
            {
                return 409;
            }
        }
        return if unsafe { forget_job(job) } {
            200
        } else {
            reply.fail(503, c"Could not save history changes.")
        };
    }

    match action_text {
        b"move-up" | b"move-down" => {
            return unsafe { reorder(job, &view, action_text == b"move-up", &reply) };
        }
        b"pause" => {
            if !active && !orphaned && !matches!(status, b"queued" | b"retrying") {
                return reply.conflict(c"This job is not running.");
            }
            unsafe {
                if active {
                    orbit_queue_write_pause(job, true);
                } else {
                    orbit_queue_write_status(job, c"paused".as_ptr());
                }
            }
        }
        b"resume" | b"retry" => {
            if let Err(unavailable) = unsafe { admission::resume_source(job) } {
                return reply.conflict(unavailable);
            }
            if active || matches!(status, b"complete" | b"queued") {
                return reply.conflict(c"This job cannot be resumed in its current state.");
            }
            if let Err(unavailable) = unsafe { admission::resume_storage(job) } {
                return reply.conflict(unavailable);
            }
            unsafe {
                orbit_queue_write_pause(job, false);
                orbit_queue_write_cancel(job, false, false);
                orbit_queue_write_retry(job, 0, 0, 0, 0);
                orbit_queue_write_error(job, c"".as_ptr());
                orbit_queue_write_status(job, c"queued".as_ptr());
            }
        }
        b"cancel" => {
            if status == b"complete" {
                return reply.conflict(c"Completed files cannot be deleted through cancellation.");
            }
            if !active
                && remove_files
                && unsafe { job_delete_partial_locked(job, error, capacity) } != 0
            {
                return 409;
            }
            unsafe {
                if !active {
                    orbit_queue_write_status(job, c"cancelled".as_ptr());
                }
                orbit_queue_write_cancel(job, true, remove_files);
            }
            // Cancelled before any byte arrived: nothing to keep.
            if !active && unsafe { drop_unstarted_locked(job) } {
                unsafe { orbit_state_wake_workers_locked() };
                return 200;
            }
        }
        _ => return reply.fail(404, c"Unknown queue action."),
    }
    if unsafe { state_save_locked() } != 0 {
        return reply.fail(503, c"Could not persist the queue change.");
    }
    unsafe {
        orbit_queue_cancel_browser(job);
        publish_locked(job, action);
    }
    200
}

fn destination_available(
    dir: std::os::fd::RawFd,
    name: &CStr,
    root: &CStr,
    replaced: Option<&CStr>,
    dry_run: bool,
    claimed: impl FnOnce() -> bool,
) -> bool {
    use super::fs;
    use std::io::ErrorKind;

    if name.is_empty() {
        return true;
    }
    let absent = |error: std::io::Error| error.kind() == ErrorKind::NotFound;
    if !fs::metadata(dir, Some(name)).is_err_and(absent) {
        let is_replaced = replaced.is_some_and(|replaced| {
            let mut path = root.to_bytes().to_vec();
            path.extend_from_slice(b"/homebrew/");
            path.extend_from_slice(name.to_bytes());
            path.len() < 1024 && path == replaced.to_bytes()
        });
        if !is_replaced {
            return false;
        }
    }
    let partial = partial_name(name);
    match fs::metadata(dir, Some(&partial)) {
        Err(error) => absent(error),
        Ok(metadata) => {
            // An unclaimed empty partial from a failed download can be adopted.
            replaced.is_none()
                && metadata.is_file()
                && metadata.size == 0
                && !claimed()
                && (dry_run || fs::unlink(dir, &partial, false).err().is_none_or(absent))
        }
    }
}

fn check_destination(
    dir: std::os::fd::RawFd,
    name: &CStr,
    root: &CStr,
    replaced: Option<&CStr>,
    destination: *const c_void,
    dry_run: bool,
) -> bool {
    destination_available(dir, name, root, replaced, dry_run, || {
        admission::destination_claimed(destination)
    })
}

unsafe extern "C" {
    fn orbit_state_job_row(index: usize, order: *mut u32) -> *const c_void;
}

/// Orbit's mutex pins each slot while its public fields are serialized.
#[unsafe(no_mangle)]
extern "C" fn jobs_json_locked() -> *mut Json {
    unsafe { prune_unstarted_locked() };
    let mut ordered = Vec::new();
    for index in 0..unsafe { orbit_queue_action_count() } {
        let mut order = 0;
        let job = unsafe { orbit_state_job_row(index, &mut order) };
        if !job.is_null() {
            ordered.push((job, order));
        }
    }
    // Preserve the original slot order when saved jobs have the same order.
    ordered.sort_by_key(|&(_, order)| order);
    let jobs = unsafe { json::cJSON_CreateArray() };
    if jobs.is_null() {
        return jobs;
    }
    for (job, _) in ordered {
        let item = unsafe { super::state_codec::job_json(job) };
        if unsafe { json::cJSON_AddItemToArray(jobs, item) } == 0 {
            unsafe { json::cJSON_Delete(item) };
        }
    }
    jobs
}
