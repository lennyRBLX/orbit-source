use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::ErrorKind,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use super::{
    extract::{copy_text, extract_discard},
    fs,
    queue::{contains_path, filenames_overlap, fits_bytes, remaining_bytes},
    release::{Release, text},
};

#[repr(C)]
pub(super) struct Drive {
    id: *const c_char,
    root: *const c_char,
    device: u64,
    inode: u64,
    free: u64,
}

#[repr(C)]
pub(super) struct JobPaths {
    pub(super) drive: Drive,
    id: *const c_char,
    status: *const c_char,
    filename: *const c_char,
    output: *const c_char,
    replacement: bool,
    removing: bool,
    compressed: bool,
}

#[repr(C)]
struct Progress {
    received: i64,
    total: i64,
    inspected: i64,
    unpacked: i64,
    staged: i64,
    segmented: bool,
    unpacking: bool,
}

#[repr(C)]
struct Assignment {
    release: *const Release,
    total: i64,
    packed: bool,
    interrupted: bool,
}

#[repr(C)]
struct Hold {
    path: *const c_char,
    source: *const c_char,
    device: u64,
    bytes: u64,
}

unsafe extern "C" {
    pub(super) fn orbit_queue_drive(drive: *const c_void) -> Drive;
    pub(super) fn orbit_queue_job_paths(job: *const c_void) -> JobPaths;
    fn orbit_queue_progress(job: *const c_void) -> Progress;
    fn orbit_queue_hold_at(index: usize) -> Hold;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn storage_open(job: *const c_void) -> c_int;
    fn storage_rebind_locked(job: *mut c_void) -> bool;
    fn orbit_queue_reset_partial_locked(job: *mut c_void);
    fn orbit_queue_assignment(job: *const c_void) -> Assignment;
    fn orbit_queue_selected_drive(job: *const c_void, free: *mut u64) -> bool;
    fn orbit_queue_apply_assignment_locked(
        job: *mut c_void,
        release: *const Release,
        filename: *const c_char,
        total: i64,
        packed: bool,
    );
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn state_save_locked() -> c_int;
}

impl Drive {
    pub(super) fn selected(drive: &super::storage::Drive) -> Self {
        Self {
            id: drive.id.as_ptr(),
            root: drive.root.as_ptr(),
            device: drive.device,
            inode: drive.inode,
            free: drive.free,
        }
    }

    pub(super) fn id(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.id) }
    }

    pub(super) fn same_root(&self, other: &Self) -> bool {
        self.device == other.device
            && self.inode == other.inode
            && unsafe { CStr::from_ptr(self.root) == CStr::from_ptr(other.root) }
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        self.same_root(other) && unsafe { CStr::from_ptr(self.id) == CStr::from_ptr(other.id) }
    }
}

impl JobPaths {
    pub(super) fn filename(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.filename) }
    }

    pub(super) fn status(&self) -> &[u8] {
        unsafe { CStr::from_ptr(self.status) }.to_bytes()
    }

    fn unfinished(&self) -> bool {
        (unsafe { *self.id != 0 }) && !matches!(self.status(), b"complete" | b"cancelled")
    }

    fn written_paths(&self) -> impl Iterator<Item = Vec<u8>> {
        let root = unsafe { CStr::from_ptr(self.drive.root) }.to_bytes();
        let output = unsafe { CStr::from_ptr(self.output) }.to_bytes();
        written_paths(root, self.filename().to_bytes(), output)
    }
}

fn written_paths<'a>(
    root: &'a [u8],
    filename: &'a [u8],
    output: &'a [u8],
) -> impl Iterator<Item = Vec<u8>> + 'a {
    [
        (filename, b"".as_slice()),
        (filename, b".part"),
        (output, b""),
    ]
    .into_iter()
    .filter(move |(name, _)| !filename.is_empty() && !name.is_empty())
    .map(move |(name, suffix)| [root, b"/homebrew/", name, suffix].concat())
}

fn holds() -> impl Iterator<Item = Hold> {
    (0..).map_while(|index| {
        let hold = unsafe { orbit_queue_hold_at(index) };
        (!hold.path.is_null()).then_some(hold)
    })
}

pub(super) fn partial_name(name: &CStr) -> CString {
    CString::new([name.to_bytes(), b".part"].concat()).expect("filename has no interior NUL")
}

fn related(a: &[u8], b: &[u8]) -> bool {
    contains_path(a, b) || contains_path(b, a)
}

pub(super) unsafe fn open_directory(job: *const c_void) -> Option<OwnedFd> {
    let fd = unsafe { storage_open(job) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn jobs() -> impl Iterator<Item = *mut c_void> {
    (0..unsafe { orbit_queue_action_count() }).map(|index| unsafe { orbit_queue_action_at(index) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_paths_overlap(a: *const c_void, b: *const c_void) -> bool {
    let (a, b) = unsafe { (orbit_queue_job_paths(a), orbit_queue_job_paths(b)) };
    a.drive.same_root(&b.drive)
        && filenames_overlap(a.filename().to_bytes(), b.filename().to_bytes())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_space_needed(release: *const Release) -> u64 {
    // Archive contents are reserved once unpacking starts.
    unsafe { (*release).size }.max(0) as u64
}

fn remaining(job: *const c_void, paths: &JobPaths) -> u64 {
    let progress = unsafe { orbit_queue_progress(job) };
    let mut allocated = 0;
    if progress.segmented
        && progress.total > 0
        && progress.received < progress.total
        && let Some(dir) = unsafe { open_directory(job) }
        && let Ok(st) = fs::metadata(dir.as_raw_fd(), Some(&partial_name(paths.filename())))
        && st.is_file()
        && st.links == 1
        && st.blocks > 0
    {
        // exFAT may allocate a gap before a tail write without advancing progress.
        allocated = (st.blocks as u64).saturating_mul(512);
    }
    remaining_bytes(
        progress.total,
        progress.received,
        allocated,
        progress.unpacking && matches!(paths.status(), b"extracting" | b"inspecting"),
        progress.inspected,
        progress.unpacked,
        progress.staged,
    )
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_queue_job_remaining(job: *const c_void) -> u64 {
    remaining(job, &unsafe { orbit_queue_job_paths(job) })
}

fn pending(drive: &Drive, exclude: *const c_void) -> u64 {
    jobs()
        .filter(|job| *job != exclude.cast_mut())
        .filter_map(|job| {
            let paths = unsafe { orbit_queue_job_paths(job) };
            (paths.unfinished() && drive.matches(&paths.drive)).then(|| remaining(job, &paths))
        })
        .fold(0, u64::saturating_add)
}

/// The queue mutex pins the jobs while their remaining storage is counted.
pub(super) fn pending_for_locked(id: &CStr, root: &CStr, device: u64, inode: u64) -> u64 {
    pending(
        &Drive {
            id: id.as_ptr(),
            root: root.as_ptr(),
            device,
            inode,
            free: 0,
        },
        std::ptr::null(),
    )
}

fn held(drive: &Drive) -> u64 {
    holds()
        .filter(|hold| hold.device == drive.device)
        .map(|hold| hold.bytes)
        .fold(0, u64::saturating_add)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_pending_locked(drive: *const c_void, exclude: *const c_void) -> u64 {
    pending(&unsafe { orbit_queue_drive(drive) }, exclude)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_held_locked(drive: *const c_void) -> u64 {
    held(&unsafe { orbit_queue_drive(drive) })
}

pub(super) fn fits(drive: &Drive, size: u64, exclude: *const c_void) -> bool {
    fits_bytes(drive.free, pending(drive, exclude), held(drive), size)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_queue_storage_fits(
    drive: *const c_void,
    size: u64,
    exclude: *const c_void,
) -> bool {
    fits(&unsafe { orbit_queue_drive(drive) }, size, exclude)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_space_fits_locked(drive: *const c_void, size: u64) -> bool {
    unsafe { orbit_queue_storage_fits(drive, size, std::ptr::null()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_unpack_fits_locked(job: *const c_void, free: u64, size: u64) -> bool {
    let paths = unsafe { orbit_queue_job_paths(job) };
    fits(
        &Drive {
            free,
            ..paths.drive
        },
        size,
        job,
    )
}

fn path_held(path: &[u8]) -> bool {
    holds().any(|hold| {
        [hold.path, hold.source]
            .into_iter()
            .any(|other| related(path, unsafe { CStr::from_ptr(other) }.to_bytes()))
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_hold_conflict_locked(job: *const c_void) -> bool {
    let paths = unsafe { orbit_queue_job_paths(job) };
    paths.written_paths().any(|path| path_held(&path))
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn storage_path_downloading_locked(path: *const c_char) -> bool {
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    jobs().any(|job| {
        let paths = unsafe { orbit_queue_job_paths(job) };
        paths.unfinished() && paths.written_paths().any(|written| related(path, &written))
    })
}

// When a cancelled job still owns a partial, retaining the record preserves its resume map.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_queue_job_removable(job: *const c_void) -> bool {
    let paths = unsafe { orbit_queue_job_paths(job) };
    if paths.replacement || paths.removing {
        return false;
    }
    match paths.status() {
        b"complete" => true,
        b"cancelled" => unsafe { partial_absent(job, &paths) },
        _ => false,
    }
}

unsafe fn partial_absent(job: *const c_void, paths: &JobPaths) -> bool {
    paths.filename().is_empty()
        || unsafe { open_directory(job) }.is_some_and(|dir| {
            fs::metadata(dir.as_raw_fd(), Some(&partial_name(paths.filename())))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        })
}

/// True when the job has written nothing that removing it would lose.
pub(super) unsafe fn job_unstarted_locked(job: *const c_void) -> bool {
    let paths = unsafe { orbit_queue_job_paths(job) };
    !paths.replacement
        && !paths.removing
        && unsafe { orbit_queue_progress(job) }.received <= 0
        && unsafe { partial_absent(job, &paths) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_delete_partial_locked(
    job: *mut c_void,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    if unsafe { orbit_queue_job_paths(job) }.filename().is_empty() {
        return 0;
    }
    unsafe { storage_rebind_locked(job) };
    let Some(dir) = (unsafe { open_directory(job) }) else {
        unsafe {
            copy_text(
                error,
                cap,
                b"Reconnect the original drive before deleting the partial file.",
            )
        };
        return -1;
    };
    let paths = unsafe { orbit_queue_job_paths(job) };
    let partial = fs::unlink(dir.as_raw_fd(), &partial_name(paths.filename()), false);
    let staged = paths.compressed && unsafe { extract_discard(dir.as_raw_fd(), paths.id) } != 0;
    drop(dir);
    if partial.is_err_and(|error| error.kind() != ErrorKind::NotFound) || staged {
        unsafe { copy_text(error, cap, b"Could not delete the partial file.") };
        return -1;
    }
    unsafe { orbit_queue_reset_partial_locked(job) };
    0
}

/// A community page claims a destination after the provider identifies its file.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_assign_remote_file_locked(
    job: *mut c_void,
    file: *const Release,
    error: *mut c_char,
    cap: usize,
) -> bool {
    let assignment = unsafe { orbit_queue_assignment(job) };
    if assignment.interrupted || !unsafe { source_enabled_locked(assignment.release.cast()) } {
        return false;
    }

    let fail = |message: &CStr| {
        unsafe { copy_text(error, cap, message.to_bytes()) };
        false
    };
    let unavailable = c"Destination is missing or not writable.";
    let mut paths = unsafe { orbit_queue_job_paths(job) };
    if !unsafe { orbit_queue_selected_drive(job, &mut paths.drive.free) } {
        return fail(unavailable);
    }
    let file = unsafe { *file };
    if !fits(&paths.drive, file.size as u64, job) {
        return fail(c"Not enough free space to finish this download.");
    }
    let name = text(&file.filename);
    let root = unsafe { CStr::from_ptr(paths.drive.root) }.to_bytes();
    if written_paths(root, name.to_bytes(), b"").any(|path| path_held(&path))
        || jobs().filter(|other| *other != job).any(|other| {
            let other = unsafe { orbit_queue_job_paths(other) };
            other.unfinished()
                && paths.drive.same_root(&other.drive)
                && filenames_overlap(name.to_bytes(), other.filename().to_bytes())
        })
    {
        return fail(c"Another operation uses this filename on that drive.");
    }
    let Some(dir) = (unsafe { open_directory(job) }) else {
        return fail(unavailable);
    };
    let absent = |error: std::io::Error| error.kind() == ErrorKind::NotFound;
    let fd = dir.as_raw_fd();
    if !fs::metadata(fd, Some(name)).is_err_and(absent)
        || !fs::metadata(fd, Some(&partial_name(name))).is_err_and(absent)
    {
        return fail(c"A destination or partial file already exists. Orbit will not overwrite it.");
    }
    drop(dir);

    let previous_release = unsafe { *assignment.release };
    let previous_name = paths.filename().to_owned();
    unsafe {
        orbit_queue_apply_assignment_locked(
            job,
            &file,
            name.as_ptr(),
            file.size,
            assignment.packed && file.compression[0] != 0,
        );
        if state_save_locked() == 0 {
            return true;
        }
        orbit_queue_apply_assignment_locked(
            job,
            &previous_release,
            previous_name.as_ptr(),
            assignment.total,
            assignment.packed,
        );
    }
    fail(c"Could not persist source identity.")
}

/// The current mount must still match both the job and the drive pinned during link validation.
pub(super) unsafe fn pinned_download_fits(job: *mut c_void, pin: *const c_void) -> bool {
    let mut paths = unsafe { orbit_queue_job_paths(job) };
    let pin = unsafe { orbit_queue_drive(pin) };
    paths.drive.same_root(&pin)
        && unsafe { orbit_queue_selected_drive(job, &mut paths.drive.free) }
        && fits(&paths.drive, remaining(job, &paths), job)
}
