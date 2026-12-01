use std::{
    ffi::{CStr, c_char, c_int},
    ptr,
};

use super::{
    json::{self, Json},
    library_projection::{
        Owned, normalize_inventory, normalize_job, normalize_storage, push, success,
    },
    library_reservation,
    library_view::{LibraryLock, monotonic_seconds},
    release::text,
    shadowmount_transport::request,
};

const ACTIVE_POLL_GAP: i64 = 2;
const UNKNOWN_POLL_GAP: i64 = 5;
const MEASURE_RETRY_GAP: i64 = 300;
const FOLLOW_START_GAP: i64 = 5;
const FOLLOW_DURATION: i64 = 90;

unsafe extern "C" {
    fn orbit_library_refresh_storage_locked(storage: *mut Json, stale: bool, error: *const c_char);
    fn orbit_library_refresh_monitoring_locked() -> bool;
    fn orbit_library_refresh_job_locked(job: *mut Json, active: bool, ended: bool, poll_at: i64);
    fn orbit_library_refresh_unknown_job_locked(poll_at: i64, error: *const c_char);
    fn orbit_library_hold_storage_left(bytes: u64);
    fn orbit_library_refresh_scan_done_locked();
    fn orbit_library_refresh_follow_locked(start: i64, until: i64);
    fn orbit_library_refresh_measure_done_locked(
        games: *mut Json,
        measured: *mut Json,
        retry_at: i64,
    );
    fn library_version_choices(games: *mut Json, request_metadata: bool);
    fn shadowmount_port() -> c_int;
}

pub(super) fn read_storage(port: c_int) {
    const CAPACITY: &CStr = /* i18n */ c"Could not read drive capacity from ShadowMount.";
    let mut error = [0; 256];
    let next = request(port, c"storage", c"{}", Some(&mut error))
        .and_then(|reply| normalize_storage(reply.row()));
    let message = if next.is_some() {
        c""
    } else {
        let error = text(&error);
        if error.is_empty() { CAPACITY } else { error }
    };
    let _lock = LibraryLock::acquire();
    let stale = next.is_none();
    unsafe {
        orbit_library_refresh_storage_locked(
            next.map_or(ptr::null_mut(), Owned::into_raw),
            stale,
            message.as_ptr(),
        );
    }
}

fn remaining_bytes(total: u64, processed: u64) -> u64 {
    total.saturating_sub(processed)
}

pub(super) fn accept_job(job: Owned) {
    let row = job.row();
    let active = row.flag(c"active") == Some(true);
    let remaining = remaining_bytes(
        row.integer(c"totalBytes").unwrap_or_default() as u64,
        row.integer(c"processedBytes").unwrap_or_default() as u64,
    );
    {
        let _lock = LibraryLock::acquire();
        let ended = unsafe { orbit_library_refresh_monitoring_locked() } && !active;
        unsafe {
            orbit_library_refresh_job_locked(
                job.into_raw(),
                active,
                ended,
                monotonic_seconds() + ACTIVE_POLL_GAP,
            );
        }
    }
    // The filesystem reservation uses the Orbit lock. Never hold the Library
    // mutex when updating it.
    unsafe {
        if active {
            orbit_library_hold_storage_left(remaining);
        }
    }
    library_reservation::set_gate(active);
}

pub(super) fn read_job(port: c_int) {
    let mut error = [0; 256];
    let job = request(port, c"games/storage/status", c"{}", Some(&mut error))
        .and_then(|reply| normalize_job(reply.row()));
    if let Some(job) = job {
        accept_job(job);
        return;
    }
    // Retain the last authoritative job and its hold while the result is unknown.
    const UNKNOWN_STATUS: &CStr = /* i18n */
        c"Cannot confirm storage job status. Reconnect ShadowMount; the job may still be running.";
    let _lock = LibraryLock::acquire();
    let message = if unsafe { orbit_library_refresh_monitoring_locked() } {
        UNKNOWN_STATUS.as_ptr()
    } else {
        ptr::null()
    };
    unsafe {
        orbit_library_refresh_unknown_job_locked(monotonic_seconds() + UNKNOWN_POLL_GAP, message)
    };
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_library_follow_scan() {
    let _lock = LibraryLock::acquire();
    let now = monotonic_seconds();
    unsafe { orbit_library_refresh_follow_locked(now + FOLLOW_START_GAP, now + FOLLOW_DURATION) };
}

pub(super) fn scan() {
    let port = unsafe { shadowmount_port() };
    let reply = request(port, c"scan", c"{\"reset_attempts\":false}", None);
    if reply.is_some_and(|reply| success(reply.row())) {
        orbit_library_follow_scan();
    }
    let _lock = LibraryLock::acquire();
    unsafe { orbit_library_refresh_scan_done_locked() };
}

fn measure_inventory() -> Option<Owned> {
    let port = unsafe { shadowmount_port() };
    let version = request(port, c"version", c"{}", None).filter(|row| success(row.row()))?;
    let mut error = [0; 256];
    let inventory = request(port, c"games", c"{\"include_size\":true}", Some(&mut error))?;
    let games = normalize_inventory(inventory.row(), error.as_mut_ptr(), error.len())?;
    let caps = version.row().member(c"capabilities");
    super::library_installed::add_installed_packages(games.ptr(), caps);
    unsafe { library_version_choices(games.ptr(), false) };
    Some(games)
}

fn measured_keys(games: &Owned) -> Option<Owned> {
    let keys = Owned::array()?;
    for game in games.row().rows() {
        let item =
            Owned::new(unsafe { json::cJSON_CreateString(game.text(c"sourceKey").as_ptr()) });
        if let Some(item) = item {
            push(keys.ptr(), item);
        }
    }
    Some(keys)
}

pub(super) fn measure() {
    let games = measure_inventory();
    let keys = games.as_ref().and_then(measured_keys);
    let _lock = LibraryLock::acquire();
    let retry_at = if games.is_none() {
        monotonic_seconds() + MEASURE_RETRY_GAP
    } else {
        0
    };
    unsafe {
        orbit_library_refresh_measure_done_locked(
            games.map_or(ptr::null_mut(), Owned::into_raw),
            keys.map_or(ptr::null_mut(), Owned::into_raw),
            retry_at,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_storage_hold_never_underflows_after_progress() {
        assert_eq!(remaining_bytes(100, 25), 75);
        assert_eq!(remaining_bytes(100, 100), 0);
        assert_eq!(remaining_bytes(100, 101), 0);
    }
}

type DriveId = [c_char; 24];
static DRIVES: std::sync::Mutex<Option<Vec<DriveId>>> = std::sync::Mutex::new(None);

unsafe extern "C" {
    fn orbit_library_mark_drives_locked(appeared: bool, refresh: bool);
}

fn drive_changes(previous: Option<&[DriveId]>, current: &[DriveId]) -> (bool, bool) {
    let Some(previous) = previous else {
        return (false, false);
    };
    let appeared = current.iter().any(|drive| !previous.contains(drive));
    (appeared, appeared || previous.len() != current.len())
}

pub(super) fn check_drives() {
    let current: Vec<_> = library_reservation::connected_drives()
        .into_iter()
        .map(|drive| drive.id)
        .collect();
    let (appeared, changed) = {
        let mut previous = DRIVES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changes = drive_changes(previous.as_deref(), &current);
        *previous = Some(current);
        changes
    };
    let lock = LibraryLock::acquire();
    unsafe { orbit_library_mark_drives_locked(appeared, changed && lock.ready()) };
}

#[cfg(test)]
mod drive_tests {
    use super::*;

    #[test]
    fn first_snapshot_only_learns_drives_and_only_new_drives_request_scan() {
        let (first, second) = ([1; 24], [2; 24]);
        assert_eq!(drive_changes(None, &[first]), (false, false));
        assert_eq!(
            drive_changes(Some(&[first]), &[first, second]),
            (true, true)
        );
        assert_eq!(
            drive_changes(Some(&[first, second]), &[first]),
            (false, true)
        );
        assert_eq!(
            drive_changes(Some(&[first, second]), &[second, first]),
            (false, false)
        );
    }
}
