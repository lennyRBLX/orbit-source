//! Guard History and kept archive cleanup with the same pinned paths as Files.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::ErrorKind,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    ptr,
};

use super::super::{
    extract::copy_text,
    files_tree::{
        HISTORY, Tally, orbit_files_remove_tree, orbit_files_tally, remove_library_tree, same_node,
    },
    fs,
    http_response::Message,
    json::{self, Json},
    library_verify::{Identity, native_identity},
    queue_storage::{open_directory, partial_name},
    release::set,
    storage::connected_relative_path,
};
use super::{
    Guards, OP_BUSY, absolute, locked_text, new_name_ok, orbit_files_storage_claim,
    orbit_files_storage_release, path_ok,
};

const HOME: &CStr = c"homebrew";
const RECONNECT: &CStr =
    /* i18n */
    c"Reconnect the original drive before deleting downloaded files.";
const CHECK_FAILED: &CStr =
    /* i18n */
    c"The downloaded file could not be checked. Check the drive and try again.";
const CHANGED: &CStr =
    /* i18n */
    c"The downloaded file has changed. Check it in Files before deleting it.";
const SYNC_FAILED: &CStr =
    /* i18n */
    c"Files were removed, but the drive could not confirm the change.";
const ARCHIVE_CHANGED: &CStr =
    /* i18n */
    c"The kept archive changed or is in use. It was kept.";
const ARCHIVE_DELETE_FAILED: &CStr = /* i18n */ c"The kept archive could not be deleted.";
const GAME_CHANGED: &CStr = /* i18n */ c"This game's source changed. Select it again.";
const NO_MEMORY: &CStr = /* i18n */ c"Orbit is short of memory. Try again shortly.";

#[repr(C)]
pub(super) struct Job {
    root: *const c_char,
    filename: *const c_char,
    output: *const c_char,
    status: *const c_char,
    device: u64,
    archive_kept: bool,
}

unsafe extern "C" {
    fn orbit_files_removal_job(job: *const c_void) -> Job;
}

struct Claim;

impl Claim {
    fn take() -> Result<Self, &'static CStr> {
        if unsafe { orbit_files_storage_claim() } {
            Ok(Self)
        } else {
            Err(OP_BUSY)
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        unsafe { orbit_files_storage_release() };
    }
}

fn open_home(job: *const c_void) -> Result<OwnedFd, &'static CStr> {
    unsafe { open_directory(job) }.ok_or(RECONNECT)
}

fn names(
    filename: &CStr,
    output: &CStr,
    cancelled: bool,
    archive_kept: bool,
) -> [Option<CString>; 2] {
    let primary = if cancelled {
        partial_name(filename)
    } else if output.is_empty() {
        filename.to_owned()
    } else {
        output.to_owned()
    };
    let archive = (archive_kept && primary.as_c_str() != filename).then(|| filename.to_owned());
    [Some(primary), archive]
}

impl Job {
    pub(super) unsafe fn from_raw(job: *const c_void) -> Self {
        unsafe { orbit_files_removal_job(job) }
    }

    pub(super) fn status(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.status) }
    }

    pub(super) fn root(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.root) }
    }

    pub(super) fn filename(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.filename) }
    }

    pub(super) fn output(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.output) }
    }

    fn candidates(&self) -> [Option<CString>; 2] {
        names(
            self.filename(),
            self.output(),
            self.status() == c"cancelled",
            self.archive_kept,
        )
    }
}

struct Entry {
    name: CString,
    path: CString,
    size: i64,
    identity: fs::Metadata,
}

fn plan(job: &Job, dir: RawFd, message: &mut Message) -> Option<Vec<Entry>> {
    let guards = Guards::collect();
    let mut entries = Vec::new();
    for name in job
        .candidates()
        .into_iter()
        .flatten()
        .filter(|name| !name.is_empty())
    {
        if !new_name_ok(&name) {
            set(&mut message.0, CHANGED.to_bytes());
            return None;
        }
        let path = absolute(job.root(), HOME, &name);
        let reason = guards.locked(&path);
        if !reason.is_empty() {
            set(&mut message.0, locked_text(reason).to_bytes());
            return None;
        }
        let identity = match fs::metadata(dir, Some(&name)) {
            Ok(meta) if meta.device == job.device && (meta.is_file() || meta.is_dir()) => meta,
            Ok(_) => {
                set(&mut message.0, CHANGED.to_bytes());
                return None;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                set(&mut message.0, CHECK_FAILED.to_bytes());
                return None;
            }
        };
        let mut tally = Tally::default();
        let code = unsafe {
            orbit_files_tally(
                dir,
                name.as_ptr(),
                job.device,
                false,
                &mut tally,
                message.0.as_mut_ptr(),
                message.0.len(),
            )
        };
        if code != 0 {
            if message.text().is_empty() {
                set(&mut message.0, CHANGED.to_bytes());
            }
            return None;
        }
        entries.push(Entry {
            name,
            path,
            size: tally.bytes,
            identity,
        });
    }
    Some(entries)
}

fn as_json(entries: &[Entry]) -> *mut Json {
    let array = unsafe { json::cJSON_CreateArray() };
    if array.is_null() {
        return array;
    }
    for entry in entries {
        let item = unsafe { json::cJSON_CreateObject() };
        if item.is_null() {
            unsafe { json::cJSON_Delete(array) };
            return ptr::null_mut();
        }
        unsafe {
            json::add_text(item, c"path", &entry.path);
            json::add_text(item, c"name", &entry.name);
            json::cJSON_AddNumberToObject(item, c"sizeBytes".as_ptr(), entry.size as f64);
            json::cJSON_AddItemToArray(array, item);
        }
    }
    array
}

#[unsafe(no_mangle)]
unsafe extern "C" fn files_download_plan(
    job: *const c_void,
    code: *mut c_int,
    error: *mut c_char,
    capacity: usize,
) -> *mut Json {
    unsafe { *code = 409 };
    let dir = match open_home(job) {
        Ok(dir) => dir,
        Err(reason) => {
            unsafe { copy_text(error, capacity, reason.to_bytes()) };
            return ptr::null_mut();
        }
    };
    let job = unsafe { Job::from_raw(job) };
    let mut message = Message::new();
    let Some(entries) = plan(&job, dir.as_raw_fd(), &mut message) else {
        unsafe { copy_text(error, capacity, message.text().to_bytes()) };
        return ptr::null_mut();
    };
    let result = as_json(&entries);
    if result.is_null() {
        unsafe { copy_text(error, capacity, NO_MEMORY.to_bytes()) };
    } else {
        unsafe { *code = 200 };
    }
    result
}

fn delete_download(job: *const c_void, message: &mut Message) -> Result<(), &'static CStr> {
    let _claim = Claim::take()?;
    let dir = open_home(job)?;
    let job = unsafe { Job::from_raw(job) };
    let fd = dir.as_raw_fd();
    let Some(entries) = plan(&job, fd, message) else {
        return Err(c"");
    };
    let mut result = Ok(());
    for entry in entries {
        match fs::metadata(fd, Some(&entry.name)) {
            Ok(actual) if same_node(&actual, &entry.identity) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            _ => {
                result = Err(CHANGED);
                break;
            }
        }
        if unsafe {
            orbit_files_remove_tree(
                fd,
                entry.name.as_ptr(),
                job.device,
                HISTORY,
                message.0.as_mut_ptr(),
                message.0.len(),
            )
        } != 0
        {
            result = Err(c"");
            break;
        }
    }
    let synced = fs::sync(fd);
    result.and_then(|()| synced.map_err(|_| SYNC_FAILED))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn files_delete_download(
    job: *const c_void,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let mut message = Message::new();
    match delete_download(job, &mut message) {
        Ok(()) => 0,
        Err(reason) => {
            let error_text = if reason.is_empty() {
                message.text()
            } else {
                reason
            };
            unsafe { copy_text(error, capacity, error_text.to_bytes()) };
            -1
        }
    }
}

fn kept_archive(job: &Job, dir: RawFd) -> Option<fs::Metadata> {
    let name = job.filename();
    if !job.archive_kept || job.output().is_empty() || job.output() == name || !new_name_ok(name) {
        return None;
    }
    let path = absolute(job.root(), HOME, name);
    if !Guards::collect().locked(&path).is_empty() {
        return None;
    }
    fs::metadata(dir, Some(name))
        .ok()
        .filter(|info| info.is_file() && info.device == job.device && info.links == 1)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn files_kept_archive_size(job: *const c_void) -> i64 {
    let Ok(dir) = open_home(job) else {
        return -1;
    };
    kept_archive(&unsafe { Job::from_raw(job) }, dir.as_raw_fd()).map_or(-1, |info| info.size)
}

fn delete_archive(job: *const c_void) -> Result<i64, &'static CStr> {
    let _claim = Claim::take()?;
    let dir = open_home(job)?;
    let job = unsafe { Job::from_raw(job) };
    let fd = dir.as_raw_fd();
    let checked = kept_archive(&job, fd).ok_or(ARCHIVE_CHANGED)?;
    fs::unlink(fd, job.filename(), false).map_err(|_| ARCHIVE_DELETE_FAILED)?;
    // The unlink already succeeded. A sync failure cannot restore the archive.
    let _ = fs::sync(fd);
    Ok(checked.size)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn files_delete_kept_archive(
    job: *const c_void,
    freed: *mut i64,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    match delete_archive(job) {
        Ok(size) => {
            unsafe { *freed += size };
            0
        }
        Err(reason) => {
            unsafe { copy_text(error, capacity, reason.to_bytes()) };
            -1
        }
    }
}

fn allowed_relative_source(id: &CStr, relative: &CStr) -> bool {
    let bytes = relative.to_bytes();
    !bytes.is_empty()
        && !bytes.eq_ignore_ascii_case(b"homebrew")
        && !bytes
            .split(|&byte| byte == b'/')
            .next()
            .is_some_and(|top| top.eq_ignore_ascii_case(b"savedata"))
        && path_ok(id, relative)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn files_game_source_allowed(path: *const c_char) -> bool {
    if path.is_null() {
        return false;
    }
    connected_relative_path(unsafe { CStr::from_ptr(path) })
        .is_some_and(|(id, relative)| allowed_relative_source(&id, relative))
}

pub(in crate::backend) fn remove_game_at(
    parent: RawFd,
    name: &CStr,
    expected: &Identity,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    // Never walk a caller-provided path. Library already opened this parent
    // below its pinned drive root under the Library storage reservation.
    let checked = (!name.is_empty()
        && !matches!(name.to_bytes(), b"." | b"..")
        && !name.to_bytes().contains(&b'/'))
    .then(|| fs::metadata(parent, Some(name)).ok())
    .flatten()
    .filter(|meta| (meta.is_file() || meta.is_dir()) && expected.same_removal_source(meta));
    let Some(checked) = checked else {
        unsafe { copy_text(error, capacity, GAME_CHANGED.to_bytes()) };
        return -1;
    };
    if remove_library_tree(parent, name, checked, error, capacity) != 0 || fs::sync(parent).is_err()
    {
        -1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn files_remove_game_at(
    parent: RawFd,
    name: *const c_char,
    expected: *const c_void,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    if name.is_null() || expected.is_null() {
        unsafe { copy_text(error, capacity, GAME_CHANGED.to_bytes()) };
        return -1;
    }
    let expected = unsafe { native_identity(expected) };
    remove_game_at(
        parent,
        unsafe { CStr::from_ptr(name) },
        &expected,
        error,
        capacity,
    )
}
