use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};

use super::{
    extract::copy_text,
    fs,
    queue::range_boundary,
    release::{Release, set, text},
    state_lock::OrbitLock,
    transfer_extract::orbit_transfer_extract_job,
    transfer_http::Response,
    transfer_validation::{
        orbit_transfer_checksum, orbit_transfer_file_type, orbit_transfer_publish,
    },
};

type Job = c_void;
type Transfer = c_void;

const FREE_MARGIN: u64 = 16 * 1024 * 1024;

#[repr(C)]
pub(super) struct Disk {
    pub(super) job: *mut Job,
    pub(super) release: *const Release,
    pub(super) response: *mut Response,
    pub(super) filename: *const c_char,
    pub(super) fd: *mut RawFd,
    pub(super) offset: *mut i64,
    pub(super) live: *mut i64,
    pub(super) live_count: usize,
    pub(super) durable: *const i64,
    pub(super) range_count: c_uint,
    pub(super) archive_ready: bool,
    pub(super) segmented: bool,
    pub(super) resume_recorded: bool,
    pub(super) keep_packed: bool,
    pub(super) verify_type: bool,
}

unsafe extern "C" {
    fn orbit_transfer_disk(transfer: *mut Transfer) -> Disk;
    fn orbit_transfer_reset_partial_locked(job: *mut Job) -> c_int;
    fn orbit_transfer_verifying_locked(job: *mut Job);
    fn orbit_transfer_archive_ready_locked(job: *mut Job) -> c_int;
    fn storage_open(job: *const Job) -> RawFd;
    fn storage_check_writable(dir: RawFd) -> c_int;
    fn storage_matches(job: *const Job) -> bool;
    fn orbit_transfer_controlled(transfer: *mut Transfer) -> bool;
}

impl Disk {
    fn error(&self, value: &[u8]) -> c_int {
        set(unsafe { &mut (*self.response).error }, value);
        -1
    }
}

fn saved_extent(size: i64, cursors: &[i64]) -> Option<(i64, i64)> {
    if cursors.is_empty() {
        return Some((0, 0));
    }
    let count = u32::try_from(cursors.len()).ok()?;
    let mut received = 0_i64;
    let mut length = 0;
    for (index, &bytes) in cursors.iter().enumerate() {
        received = received.checked_add(bytes)?;
        if bytes != 0 {
            let end = range_boundary(size, count, index as u32).checked_add(bytes)?;
            length = length.max(end);
        }
    }
    Some((received, length))
}

fn remaining(size: i64, offset: i64, blocks: i64, segmented: bool) -> u64 {
    let unwritten = size.saturating_sub(offset) as u64;
    if segmented && blocks > 0 {
        let unallocated = (size as u64).saturating_sub((blocks as u64).saturating_mul(512));
        return unwritten.min(unallocated);
    }
    unwritten
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_open_partial(
    transfer: *mut Transfer,
    dir: *mut RawFd,
    partial: *mut c_char,
    partial_cap: usize,
    note: *mut c_char,
    note_cap: usize,
    unpacked: *mut c_int,
) -> c_int {
    let disk = unsafe { orbit_transfer_disk(transfer) };
    let release = unsafe { &*disk.release };
    let filename = unsafe { CStr::from_ptr(disk.filename) };
    let path = [filename.to_bytes(), b".part"].concat();
    unsafe { copy_text(partial, partial_cap, &path) };
    let part = unsafe { CStr::from_ptr(partial) };
    let destination = unsafe { storage_open(disk.job) };
    unsafe { dir.write(destination) };
    if destination < 0 || unsafe { storage_check_writable(destination) } != 0 {
        return disk.error(b"Destination is missing or not writable.");
    }
    if disk.archive_ready {
        let intact = fs::open_at(destination, part, libc::O_RDONLY | libc::O_NOFOLLOW, 0)
            .and_then(|fd| fs::metadata(fd.as_raw_fd(), None))
            .is_ok_and(|file| file.is_file() && file.size == release.size);
        if !intact {
            return disk.error(
                b"The downloaded archive is missing or changed. Delete it and download again.",
            );
        }
        let response = unsafe { &mut *disk.response };
        let result = unsafe {
            orbit_transfer_extract_job(
                disk.job,
                destination,
                part.as_ptr(),
                note,
                note_cap,
                response.error.as_mut_ptr(),
                response.error.len(),
            )
        };
        unsafe { unpacked.write(result) };
        return 1;
    }
    if fs::metadata(destination, Some(filename)).is_ok() {
        return disk.error(b"Destination file already exists. It will not be overwritten.");
    }
    let Ok(file) = fs::open_at(
        destination,
        part,
        libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW,
        0o600,
    ) else {
        return disk.error(b"Cannot open a safe partial file.");
    };
    let fd = file.into_raw_fd();
    unsafe { disk.fd.write(fd) };
    let Ok(stat) = fs::metadata(fd, None) else {
        return disk.error(b"Cannot open a safe partial file.");
    };
    if !stat.is_file() || stat.links != 1 {
        return disk.error(b"Cannot open a safe partial file.");
    }

    let mut segmented = disk.segmented;
    let live = unsafe { std::slice::from_raw_parts_mut(disk.live, disk.live_count) };
    if stat.size == 0 && disk.resume_recorded {
        let saved = {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_transfer_reset_partial_locked(disk.job) }
        };
        live.fill(0);
        segmented = false;
        if saved != 0 {
            return disk.error(b"Could not persist the download ranges.");
        }
    }
    let invalid = b"Partial file size is invalid. Delete the partial file before retrying.";
    let (offset, required) = if segmented {
        let Some(extent) = live
            .get(..disk.range_count as usize)
            .and_then(|ranges| saved_extent(release.size, ranges))
        else {
            return disk.error(invalid);
        };
        extent
    } else {
        (stat.size, stat.size)
    };
    if stat.size < required || stat.size > release.size || offset < 0 || offset > release.size {
        return disk.error(invalid);
    }
    unsafe { disk.offset.write(offset) };
    let requested =
        remaining(release.size, offset, stat.blocks, segmented).saturating_add(FREE_MARGIN);
    if !fs::available(fd).is_ok_and(|free| free >= requested) {
        return disk.error(b"Not enough free space to finish this download.");
    }
    0
}

extern "C" fn checksum_interrupted(transfer: *mut Transfer) -> bool {
    unsafe { orbit_transfer_controlled(transfer) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_verify_and_publish(
    transfer: *mut Transfer,
    dir: RawFd,
    partial: *const c_char,
    note: *mut c_char,
    note_cap: usize,
    unpacked: *mut c_int,
    source_failed: *mut bool,
) -> bool {
    let disk = unsafe { orbit_transfer_disk(transfer) };
    let release = unsafe { &*disk.release };
    let fd = unsafe { *disk.fd };
    let durable = unsafe { std::slice::from_raw_parts(disk.durable, disk.range_count as usize) };
    let complete = durable
        .iter()
        .try_fold(0_i64, |total, &bytes| total.checked_add(bytes));
    if complete != Some(release.size)
        || !fs::metadata(fd, None).is_ok_and(|file| file.size == release.size)
    {
        disk.error(b"Downloaded file size or disk flush failed validation.");
        return false;
    }
    {
        let _lock = OrbitLock::acquire();
        unsafe { orbit_transfer_verifying_locked(disk.job) };
    }
    if !unsafe {
        orbit_transfer_checksum(fd, release.sha256.as_ptr(), checksum_interrupted, transfer)
    } {
        unsafe { source_failed.write(true) };
        disk.error(b"Checksum verification failed. Partial file preserved.");
        return false;
    }
    if disk.verify_type && !unsafe { orbit_transfer_file_type(release, fd) } {
        unsafe { source_failed.write(true) };
        disk.error(b"The downloaded file does not match the verified file type.");
        return false;
    }
    if unsafe { orbit_transfer_controlled(transfer) } {
        return false;
    }
    if !unsafe { storage_matches(disk.job) } {
        disk.error(b"Destination disconnected before finalization.");
        return false;
    }
    let response = unsafe { &mut *disk.response };
    let (error, cap) = (response.error.as_mut_ptr(), response.error.len());
    if !text(&release.compression).is_empty() && !disk.keep_packed {
        unsafe {
            libc::close(fd);
            disk.fd.write(-1);
        }
        let saved = {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_transfer_archive_ready_locked(disk.job) }
        };
        if saved != 0 {
            disk.error(b"Could not persist the verified archive.");
            return false;
        }
        let result = unsafe {
            orbit_transfer_extract_job(disk.job, dir, partial, note, note_cap, error, cap)
        };
        unsafe { unpacked.write(result) };
        return result == 0;
    }
    unsafe { orbit_transfer_publish(dir, partial, disk.filename, error, cap) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_resume_cursors_measure_progress_and_minimum_file_length_separately() {
        assert_eq!(saved_extent(120, &[5, 0, 7]), Some((12, 87)));
        assert_eq!(saved_extent(120, &[5, 0, 0]), Some((5, 5)));
        assert_eq!(remaining(6000, 1024, 8, true), 1904);
        assert_eq!(remaining(6000, 1024, 8, false), 4976);
    }
}
