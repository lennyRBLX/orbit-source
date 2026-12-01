//! Reserve destination space against the same queue totals that downloads use.
use std::{
    ffi::{CString, c_void},
    os::fd::RawFd,
    ptr,
};

use super::super::{fs, state_lock::OrbitLock};

const MARGIN: u64 = 16 * 1024 * 1024;

unsafe extern "C" {
    fn orbit_files_reservation_drive(unpack: bool) -> *const c_void;
    fn orbit_files_reservation_commit_locked(drive: *const c_void, bytes: u64);
    fn storage_pending_locked(drive: *const c_void, exclude: *const c_void) -> u64;
    fn orbit_backend_test_mode() -> bool;
}

fn fits(bytes: u64, available: u64, pending: u64) -> bool {
    available
        .checked_sub(pending)
        .and_then(|available| available.checked_sub(MARGIN))
        .is_some_and(|available| bytes <= available)
}

fn reserve(dir: RawFd, bytes: i64, unpack: bool) -> bool {
    let (Ok(mut available), Ok(bytes)) = (fs::available(dir), u64::try_from(bytes)) else {
        return false;
    };
    if unsafe { orbit_backend_test_mode() }
        && let Some(value) = std::env::var_os("ORBIT_TEST_FILES_FREE_BYTES")
        && let Ok(value) = CString::new(value.as_encoded_bytes())
    {
        available = unsafe { libc::strtoull(value.as_ptr(), ptr::null_mut(), 10) };
    }
    // Only the Files worker reaches this entry point. Its drives are pinned for
    // the entire operation, and the queue lock makes accounting and commit atomic.
    let drive = unsafe { orbit_files_reservation_drive(unpack) };
    let _lock = OrbitLock::acquire();
    let pending = unsafe { storage_pending_locked(drive, ptr::null()) };
    if !fits(bytes, available, pending) {
        return false;
    }
    unsafe { orbit_files_reservation_commit_locked(drive, bytes) };
    true
}

#[unsafe(no_mangle)]
extern "C" fn orbit_files_copy_reserve(dir: RawFd, bytes: i64) -> bool {
    reserve(dir, bytes, false)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_files_worker_reserve_unpack(dir: RawFd, bytes: i64) -> bool {
    reserve(dir, bytes, true)
}
