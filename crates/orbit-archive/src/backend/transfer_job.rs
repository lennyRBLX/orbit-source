use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    os::fd::RawFd,
    ptr, slice,
};

use super::{
    extract::copy_text,
    queue::range_boundary,
    queue_storage::{Drive as QueueDrive, fits},
    state_lock::OrbitLock,
    storage::Drive,
    transfer_writer::{self, Driver, MAX_RANGES, Stats, TransferWriter},
};

#[repr(C)]
struct WriterJob {
    durable: *mut i64,
    total: i64,
    count: c_uint,
}

#[repr(C)]
struct Destination {
    id: *const c_char,
    device: u64,
    inode: u64,
}

unsafe extern "C" {
    fn orbit_transfer_writer_job(job: *mut c_void) -> WriterJob;
    fn orbit_transfer_job_stopped(job: *const c_void) -> bool;
    fn orbit_backend_test_mode() -> bool;
    fn storage_matches(job: *const c_void) -> bool;
    fn orbit_transfer_writer_progress_locked(job: *mut c_void, received: i64, speed: f64);
    fn orbit_transfer_writer_stats_locked(job: *mut c_void, received: i64, stats: *const Stats);
    fn state_snapshot_locked() -> *mut c_void;
    fn state_snapshot_save(snapshot: *mut c_void) -> c_int;
    fn state_save_locked() -> c_int;
    fn orbit_transfer_destination_locked(job: *const c_void) -> Destination;
    fn orbit_transfer_set_fetch_size_locked(job: *mut c_void, length: i64);
}

impl WriterJob {
    fn count(&self) -> Option<usize> {
        let count = self.count as usize;
        (count <= MAX_RANGES).then_some(count)
    }

    /// The caller pins this slot and prevents overlapping writes to its ranges.
    unsafe fn written(&self, count: usize) -> &[i64] {
        unsafe { slice::from_raw_parts(self.durable, count) }
    }
}

extern "C" fn cancelled(job: *mut c_void) -> bool {
    unsafe { orbit_transfer_job_stopped(job) }
}

extern "C" fn connected(job: *mut c_void) -> bool {
    unsafe { storage_matches(job) }
}

extern "C" fn progress(job: *mut c_void, received: i64, speed: f64) {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_transfer_writer_progress_locked(job, received, speed) };
}

extern "C" fn checkpoint(job: *mut c_void, written: *const i64, count: usize) -> c_int {
    let snapshot = {
        let _lock = OrbitLock::acquire();
        let state = unsafe { orbit_transfer_writer_job(job) };
        if state.count() != Some(count) {
            return -1;
        }
        unsafe {
            ptr::copy_nonoverlapping(written, state.durable, count);
            state_snapshot_locked()
        }
    };
    // The durable file write does not hold the queue mutex.
    unsafe { state_snapshot_save(snapshot) }
}

extern "C" fn finished(job: *mut c_void, stats: *const Stats) {
    let _lock = OrbitLock::acquire();
    let state = unsafe { orbit_transfer_writer_job(job) };
    let received = state.count().map_or(0, |count| {
        unsafe { state.written(count) }
            .iter()
            .copied()
            .fold(0, i64::saturating_add)
    });
    unsafe { orbit_transfer_writer_stats_locked(job, received, stats) };
}

fn starts(total: i64, count: u32, output: &mut [i64]) {
    for (index, start) in output.iter_mut().enumerate() {
        *start = range_boundary(total, count, index as u32);
    }
}

/// The native queue pins the job and the transfer keeps its file open until the
/// writer joins. Startup copies the resume cursors before the worker runs.
#[unsafe(no_mangle)]
unsafe extern "C" fn transfer_writer_start(
    job: *mut c_void,
    fd: RawFd,
    started: f64,
    error: *mut c_char,
    cap: usize,
) -> *mut TransferWriter {
    let state = unsafe { orbit_transfer_writer_job(job) };
    let writer = state.count().filter(|&count| count != 0).and_then(|count| {
        let mut boundaries = [0; MAX_RANGES];
        let boundaries = &mut boundaries[..count];
        starts(state.total, state.count, boundaries);
        let driver = Driver {
            context: job,
            cancelled,
            connected,
            progress,
            checkpoint,
            finished,
        };
        transfer_writer::start_job(
            driver,
            fd,
            started,
            boundaries,
            unsafe { state.written(count) },
            unsafe { orbit_backend_test_mode() },
        )
        .ok()
    });
    if let Some(writer) = writer {
        return Box::into_raw(Box::new(writer));
    }
    unsafe { copy_text(error, cap, b"Could not start the buffered disk writer.") };
    ptr::null_mut()
}

/// The caller holds the Orbit lock across admission and persistence.
#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_job_fetch_size_locked(job: *mut c_void, length: i64) -> c_int {
    let target = unsafe { orbit_transfer_destination_locked(job) };
    let id = unsafe { CStr::from_ptr(target.id) };
    let Some(drive) = Drive::find(id)
        .filter(|drive| drive.device == target.device && drive.inode == target.inode)
    else {
        return 1;
    };
    if !fits(&QueueDrive::selected(&drive), length as u64, ptr::null()) {
        return 2;
    }
    unsafe {
        orbit_transfer_set_fetch_size_locked(job, length);
        if state_save_locked() != 0 {
            orbit_transfer_set_fetch_size_locked(job, 0);
            return 3;
        }
    }
    0
}
