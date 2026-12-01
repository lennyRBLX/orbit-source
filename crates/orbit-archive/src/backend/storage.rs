use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    mem::MaybeUninit,
    os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd},
    ptr,
};

use super::{
    extract::copy_text,
    fs,
    json::{self, Json},
    queue_storage::{partial_name, pending_for_locked},
    state_lock::OrbitLock,
};

const HOME: &CStr = c"homebrew";
const DRIVE_MARK: &CStr = c".orbit-drive";

#[repr(C)]
struct Capacity {
    free: u64,
    total: u64,
    readonly: bool,
}

#[repr(C)]
struct DriveStats {
    free: u64,
    total: u64,
    device: u64,
    inode: u64,
}

#[repr(C)]
struct Facts {
    id: *const c_char,
    label: *const c_char,
    root: *const c_char,
    stats: DriveStats,
    external: bool,
}

#[repr(C)]
struct Identity {
    storage: *const c_char,
    root: *const c_char,
    device: u64,
    inode: u64,
}

#[repr(C)]
struct Job {
    identity: Identity,
    mark: *const c_char,
    filename: *const c_char,
    id: *const c_char,
    status: *const c_char,
    received: i64,
    segmented: bool,
}

unsafe extern "C" {
    fn orbit_storage_capacity(path: *const c_char, result: *mut Capacity) -> bool;
    fn orbit_storage_mount_device(device: *mut u64) -> bool;
    fn orbit_storage_desktop_root() -> *const c_char;
    fn orbit_storage_record_at(out: *mut c_void, index: usize, facts: *const Facts);
    fn orbit_storage_job_locked(job: *const c_void) -> Job;
    fn orbit_storage_identity(job: *const c_void) -> Identity;
    fn orbit_storage_set_identity_locked(job: *mut c_void, device: u64, inode: u64);
    fn orbit_storage_set_mark_locked(job: *mut c_void, mark: *const c_char);
    fn orbit_storage_preferred_locked(cap: *mut usize) -> *mut c_char;
    fn orbit_backend_test_mode() -> bool;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn state_save_locked() -> c_int;
    fn diagnostics_event_locked(
        phase: *const c_char,
        job: *const c_void,
        http: libc::c_long,
        curl: c_int,
    );
    fn random_hex(output: *mut c_char, bytes: usize);
}

fn cstr_from<const N: usize>(array: &[u8; N]) -> &CStr {
    CStr::from_bytes_until_nul(array).expect("terminated native text")
}

fn desktop_root() -> Option<&'static CStr> {
    let root = unsafe { orbit_storage_desktop_root() };
    (!root.is_null()).then(|| unsafe { CStr::from_ptr(root) })
}

fn mount_device() -> Result<u64, &'static CStr> {
    let mut device = 0;
    if unsafe { orbit_storage_mount_device(&mut device) } {
        Ok(device)
    } else {
        Err(c"mount-check-failed")
    }
}

fn open_dir(root: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    fs::open_at(root, name, fs::DIRECTORY_FLAGS, 0)
}

fn same_dir(fd: RawFd, device: u64, inode: u64) -> bool {
    fs::metadata(fd, None)
        .is_ok_and(|stat| stat.is_dir() && stat.device == device && stat.inode == inode)
}

// Use open/stat on the same directory the writers use. Listing never creates files.
fn inspect_destination(root: RawFd, device: u64) -> Result<(), &'static CStr> {
    let expected = match fs::metadata(root, Some(HOME)) {
        Ok(stat) => stat,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(c"destination-stat-failed"),
    };
    if !expected.is_dir() {
        return Err(c"destination-not-directory");
    }
    if expected.device != device {
        return Err(c"destination-on-other-device");
    }
    let home = open_dir(root, HOME).map_err(|_| c"destination-not-accessible")?;
    if same_dir(home.as_raw_fd(), expected.device, expected.inode) {
        Ok(())
    } else {
        Err(c"destination-changed")
    }
}

fn inspect(root: &CStr, external: bool) -> Result<DriveStats, &'static CStr> {
    let expected = fs::metadata(libc::AT_FDCWD, Some(root)).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            c"not-present"
        } else {
            c"root-stat-failed"
        }
    })?;
    if !expected.is_dir() {
        return Err(c"root-not-directory");
    }
    let mut capacity = MaybeUninit::<Capacity>::uninit();
    if !unsafe { orbit_storage_capacity(root.as_ptr(), capacity.as_mut_ptr()) } {
        return Err(c"capacity-unavailable");
    }
    let mut capacity = unsafe { capacity.assume_init() };
    if capacity.readonly {
        return Err(c"read-only-filesystem");
    }
    if external && expected.device == mount_device()? {
        return Err(c"not-mounted");
    }
    let fd = open_dir(libc::AT_FDCWD, root).map_err(|_| c"root-not-accessible")?;
    if !same_dir(fd.as_raw_fd(), expected.device, expected.inode) {
        return Err(c"root-changed");
    }
    inspect_destination(fd.as_raw_fd(), expected.device)?;
    if unsafe { orbit_backend_test_mode() }
        && let Some(value) = std::env::var_os("ORBIT_TEST_STORAGE_FREE_BYTES")
        && let Ok(value) = CString::new(value.as_encoded_bytes())
    {
        // Preserve the fixture override's native numeric conversion.
        capacity.free = unsafe { libc::strtoull(value.as_ptr(), ptr::null_mut(), 10) } as u64;
    }
    Ok(DriveStats {
        free: capacity.free,
        total: capacity.total,
        device: expected.device,
        inode: expected.inode,
    })
}

fn candidates(mut visit: impl FnMut(&CStr, &CStr, &CStr, bool)) {
    if let Some(root) = desktop_root() {
        if !root.is_empty() {
            visit(c"desktop", c"Desktop test storage", root, false);
        }
        return;
    }
    for (prefix, name) in [("usb", "USB storage"), ("ext", "External storage")] {
        for index in 0..8 {
            let id = CString::new(format!("{prefix}{index}")).expect("storage ID");
            let root = CString::new(format!("/mnt/{prefix}{index}")).expect("storage root");
            let label = if prefix == "ext" && index == 1 {
                c"M.2 SSD".to_owned()
            } else {
                CString::new(format!("{name} {}", index + 1)).expect("storage label")
            };
            visit(&id, &label, &root, true);
        }
    }
    visit(c"internal", c"Internal storage", c"/data", false);
}

/// Return the drive ID and relative path after checking the enumerated root.
pub(super) fn connected_relative_path(path: &CStr) -> Option<(CString, &CStr)> {
    let mut matched = None;
    candidates(|id, _, root, external| {
        if matched.is_some() {
            return;
        }
        let relative = path
            .to_bytes_with_nul()
            .strip_prefix(root.to_bytes())
            .and_then(|suffix| suffix.strip_prefix(b"/"));
        if let Some(relative) = relative
            && inspect(root, external).is_ok()
        {
            matched = Some((
                id.to_owned(),
                CStr::from_bytes_with_nul(relative).expect("relative C path"),
            ));
        }
    });
    matched
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_list(records: *mut c_void) -> usize {
    let mut count = 0;
    candidates(|id, label, root, external| {
        if let Ok(stats) = inspect(root, external) {
            let facts = Facts {
                id: id.as_ptr(),
                label: label.as_ptr(),
                root: root.as_ptr(),
                stats,
                external,
            };
            unsafe { orbit_storage_record_at(records, count, &facts) };
            count += 1;
        }
    });
    count
}

pub(super) fn list_json() -> *mut Json {
    let mut drives = Vec::new();
    candidates(|id, label, root, external| {
        if let Ok(stats) = inspect(root, external) {
            drives.push((
                id.to_owned(),
                label.to_owned(),
                root.to_owned(),
                external,
                stats,
            ));
        }
    });
    let array = unsafe { json::cJSON_CreateArray() };
    let _lock = OrbitLock::acquire();
    for (id, label, root, external, stats) in drives {
        let pending = pending_for_locked(&id, &root, stats.device, stats.inode);
        let pending = pending as f64;
        let free = stats.free as f64;
        let path = CString::new([root.to_bytes(), b"/homebrew"].concat()).expect("path from CStr");
        let object = unsafe { json::cJSON_CreateObject() };
        unsafe {
            json::add_text(object, c"id", &id);
            json::add_text(object, c"label", &label);
            json::add_text(object, c"path", &path);
            json::cJSON_AddNumberToObject(object, c"freeBytes".as_ptr(), free);
            json::cJSON_AddNumberToObject(object, c"totalBytes".as_ptr(), stats.total as f64);
            json::cJSON_AddNumberToObject(object, c"pendingBytes".as_ptr(), pending);
            json::cJSON_AddNumberToObject(object, c"projectedFreeBytes".as_ptr(), free - pending);
            json::cJSON_AddBoolToObject(object, c"external".as_ptr(), external.into());
            if json::cJSON_AddItemToArray(array, object) == 0 {
                json::cJSON_Delete(object);
            }
        }
    }
    array
}

#[unsafe(no_mangle)]
extern "C" fn storage_diagnostics() -> *mut Json {
    let report = unsafe { json::cJSON_CreateArray() };
    candidates(|id, _, root, external| {
        let result = inspect(root, external);
        let item = unsafe { json::cJSON_CreateObject() };
        unsafe {
            json::add_text(item, c"id", id);
            json::cJSON_AddBoolToObject(item, c"available".as_ptr(), result.is_ok().into());
            json::add_text(item, c"reason", result.err().unwrap_or(c"ready"));
            if json::cJSON_AddItemToArray(report, item) == 0 {
                json::cJSON_Delete(item);
            }
        }
    });
    report
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_prefer(id: *const c_char, error: *mut c_char, cap: usize) -> c_int {
    let id = unsafe { CStr::from_ptr(id) };
    if !id.is_empty() {
        let mut found = false;
        candidates(|current, _, root, external| {
            if current == id {
                found = inspect(root, external).is_ok();
            }
        });
        if !found {
            unsafe {
                copy_text(
                    error,
                    cap,
                    b"Selected storage is not connected or writable.",
                )
            };
            return 409;
        }
    }
    let _lock = OrbitLock::acquire();
    let mut capacity = 0;
    let preferred = unsafe { orbit_storage_preferred_locked(&mut capacity) };
    let previous = unsafe { CStr::from_ptr(preferred) }.to_owned();
    unsafe { copy_text(preferred, capacity, id.to_bytes()) };
    if unsafe { state_save_locked() } == 0 {
        200
    } else {
        unsafe {
            copy_text(preferred, capacity, previous.to_bytes());
            copy_text(error, cap, b"Could not save the default drive.");
        }
        503
    }
}

impl Identity {
    fn root(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.root) }
    }

    fn storage(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.storage) }
    }

    fn known_root(&self) -> bool {
        let id = self.storage().to_bytes();
        let root = self.root();
        if let Some(desktop) = desktop_root() {
            return id == b"desktop" && root == desktop;
        }
        if id == b"internal" {
            return root == c"/data";
        }
        matches!(
            id,
            [b'u', b's', b'b', b'0'..=b'7'] | [b'e', b'x', b't', b'0'..=b'7']
        ) && root.to_bytes().strip_prefix(b"/mnt/") == Some(id)
    }

    fn matches(&self) -> bool {
        if !self.known_root() {
            return false;
        }
        let Ok(expected) = fs::metadata(libc::AT_FDCWD, Some(self.root())) else {
            return false;
        };
        if !expected.is_dir() || (expected.device, expected.inode) != (self.device, self.inode) {
            return false;
        }
        let Ok(root) = open_dir(libc::AT_FDCWD, self.root()) else {
            return false;
        };
        same_dir(root.as_raw_fd(), self.device, self.inode)
            && inspect_destination(root.as_raw_fd(), self.device).is_ok()
    }

    fn pinned_root(&self) -> io::Result<OwnedFd> {
        if !self.matches() {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let root = open_dir(libc::AT_FDCWD, self.root())?;
        if !same_dir(root.as_raw_fd(), self.device, self.inode) {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        Ok(root)
    }
}

impl Job {
    fn mark(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.mark) }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_matches(job: *const c_void) -> bool {
    unsafe { orbit_storage_identity(job) }.matches()
}

fn read_mark(root: RawFd) -> Option<[u8; 33]> {
    let fd = fs::open_at(
        root,
        DRIVE_MARK,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    if !fs::metadata(fd.as_raw_fd(), None).ok()?.is_file() {
        return None;
    }
    let mut mark = [0; 33];
    File::from(fd).read_exact(&mut mark[..32]).ok()?;
    mark[..32].iter().all(u8::is_ascii_hexdigit).then_some(mark)
}

fn write_mark(root: RawFd) -> io::Result<[u8; 33]> {
    let mut nonce = [0; 17];
    let mut mark = [0; 33];
    unsafe {
        random_hex(nonce.as_mut_ptr().cast(), 8);
        random_hex(mark.as_mut_ptr().cast(), 16);
    }
    let name = CString::new([b".orbit-drive-".as_slice(), &nonce[..16], b".tmp"].concat())
        .expect("mark filename");
    let fd = fs::open_at(
        root,
        &name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o644,
    )?;
    let mut file = File::from(fd);
    let mut line = mark;
    line[32] = b'\n';
    let result = file
        .write_all(&line)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::close(file.into()))
        .and_then(|()| fs::rename(root, &name, root, DRIVE_MARK));
    if let Err(error) = result {
        let _ = fs::unlink(root, &name, false);
        return Err(error);
    }
    let _ = fs::sync(root);
    Ok(mark)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_mark_locked(job: *mut c_void) -> bool {
    let view = unsafe { orbit_storage_job_locked(job) };
    if !view.mark().is_empty() {
        return false;
    }
    let Ok(root) = view.identity.pinned_root() else {
        return false;
    };
    let fd = root.as_raw_fd();
    let Some(mark) = read_mark(fd).or_else(|| write_mark(fd).ok()) else {
        return false;
    };
    unsafe { orbit_storage_set_mark_locked(job, mark.as_ptr().cast()) };
    true
}

#[unsafe(no_mangle)]
extern "C" fn storage_mark_jobs_locked() {
    let mut changed = false;
    for index in 0..unsafe { orbit_queue_action_count() } {
        let job = unsafe { orbit_queue_action_at(index) };
        let view = unsafe { orbit_storage_job_locked(job) };
        if unsafe { *view.id != 0 }
            && !matches!(
                unsafe { CStr::from_ptr(view.status) }.to_bytes(),
                b"complete" | b"cancelled"
            )
            && unsafe { storage_mark_locked(job) }
        {
            changed = true;
        }
    }
    if changed {
        unsafe { state_save_locked() };
    }
}

fn partial_matches(root: RawFd, job: &Job, device: u64) -> bool {
    let unstarted = job.received == 0 && !job.segmented;
    let name = partial_name(unsafe { CStr::from_ptr(job.filename) });
    match open_dir(root, HOME).and_then(|dir| fs::metadata(dir.as_raw_fd(), Some(&name))) {
        Ok(stat) => {
            stat.is_file()
                && stat.links == 1
                && stat.device == device
                && stat.size > 0
                && stat.size >= job.received
        }
        Err(error) => unstarted && error.kind() == ErrorKind::NotFound,
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn storage_rebind_locked(job: *mut c_void) -> bool {
    let view = unsafe { orbit_storage_job_locked(job) };
    if view.identity.matches() {
        return true;
    }
    if !view.identity.known_root() {
        return false;
    }
    let Ok(expected) = fs::metadata(libc::AT_FDCWD, Some(view.identity.root())) else {
        return false;
    };
    if !expected.is_dir()
        || (desktop_root().is_none()
            && view.identity.storage() != c"internal"
            && !mount_device().is_ok_and(|device| device != expected.device))
    {
        return false;
    }
    let Ok(root) = open_dir(libc::AT_FDCWD, view.identity.root()) else {
        return false;
    };
    let dir = root.as_raw_fd();
    if !same_dir(dir, expected.device, expected.inode)
        || inspect_destination(dir, expected.device).is_err()
    {
        return false;
    }
    let matches = if view.mark().is_empty() {
        partial_matches(dir, &view, expected.device)
    } else {
        read_mark(dir).is_some_and(|mark| cstr_from(&mark) == view.mark())
    };
    drop(root);
    if !matches {
        return false;
    }
    unsafe {
        orbit_storage_set_identity_locked(job, expected.device, expected.inode);
        if !storage_matches(job) || state_save_locked() != 0 {
            orbit_storage_set_identity_locked(job, view.identity.device, view.identity.inode);
            return false;
        }
        diagnostics_event_locked(c"drive-recognised".as_ptr(), job, 0, 0);
        if storage_mark_locked(job) {
            state_save_locked();
        }
    }
    true
}

fn open_home(job: &Identity, create: bool) -> io::Result<OwnedFd> {
    let root = job.pinned_root()?;
    let fd = root.as_raw_fd();
    let home = match open_dir(fd, HOME) {
        Ok(home) => home,
        Err(error) if create && error.kind() == ErrorKind::NotFound => {
            match fs::mkdir(fd, HOME) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            open_dir(fd, HOME)?
        }
        Err(error) => return Err(error),
    };
    if !fs::metadata(home.as_raw_fd(), None).is_ok_and(|stat| stat.device == job.device) {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    Ok(home)
}

fn fd_result(result: io::Result<OwnedFd>) -> RawFd {
    result.map_or_else(|error| fs::status_code(Err(error)), IntoRawFd::into_raw_fd)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_open(job: *const c_void) -> RawFd {
    fd_result(open_home(&unsafe { orbit_storage_identity(job) }, true))
}

fn open_path(job: &Identity, path: &CStr) -> io::Result<OwnedFd> {
    if path == HOME {
        return open_home(job, true);
    }
    let mut root = job.pinned_root()?;
    if path.count_bytes() >= 1024 {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    for part in path
        .to_bytes()
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty())
    {
        if matches!(part, b"." | b"..") {
            return Err(ErrorKind::InvalidInput.into());
        }
        let part = CString::new(part).expect("path from CStr");
        let dir = open_dir(root.as_raw_fd(), &part)?;
        if !fs::metadata(dir.as_raw_fd(), None)
            .is_ok_and(|stat| stat.is_dir() && stat.device == job.device)
        {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        root = dir;
    }
    Ok(root)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn storage_open_path(job: *const c_void, path: *const c_char) -> RawFd {
    fd_result(open_path(&unsafe { orbit_storage_identity(job) }, unsafe {
        CStr::from_ptr(path)
    }))
}

pub(super) struct Drive {
    pub id: CString,
    pub root: CString,
    pub device: u64,
    pub inode: u64,
    pub free: u64,
}

impl Drive {
    pub(super) fn find(id: &CStr) -> Option<Self> {
        let mut drive = None;
        candidates(|candidate, _, root, external| {
            if candidate == id
                && let Ok(stats) = inspect(root, external)
            {
                drive = Some(Self {
                    id: candidate.to_owned(),
                    root: root.to_owned(),
                    device: stats.device,
                    inode: stats.inode,
                    free: stats.free,
                });
            }
        });
        drive
    }

    pub(super) fn open(&self, path: &CStr) -> io::Result<OwnedFd> {
        open_drive_path(&self.id, &self.root, self.device, self.inode, path)
    }
}

pub(super) fn open_drive_path(
    id: &CStr,
    root: &CStr,
    device: u64,
    inode: u64,
    path: &CStr,
) -> io::Result<OwnedFd> {
    open_path(
        &Identity {
            storage: id.as_ptr(),
            root: root.as_ptr(),
            device,
            inode,
        },
        path,
    )
}

pub(super) fn open_existing_home(
    id: &CStr,
    root: &CStr,
    device: u64,
    inode: u64,
) -> io::Result<OwnedFd> {
    open_home(
        &Identity {
            storage: id.as_ptr(),
            root: root.as_ptr(),
            device,
            inode,
        },
        false,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_files_open_place(
    id: *const c_char,
    root: *const c_char,
    device: u64,
    inode: u64,
    path: *const c_char,
) -> RawFd {
    let (id, root, path) = unsafe {
        (
            CStr::from_ptr(id),
            CStr::from_ptr(root),
            CStr::from_ptr(path),
        )
    };
    fd_result(open_drive_path(id, root, device, inode, path))
}

fn check_writable(dir: RawFd) -> io::Result<()> {
    for _ in 0..4 {
        let mut nonce = [0; 33];
        unsafe { random_hex(nonce.as_mut_ptr().cast(), 16) };
        let name = CString::new([b".orbit-write-".as_slice(), &nonce[..32], b".tmp"].concat())
            .expect("probe filename");
        let fd = match fs::open_at(
            dir,
            &name,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        ) {
            Ok(fd) => fd,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        // Unlink before writing so a failed write cannot leave a probe file behind.
        let mut file = File::from(fd);
        fs::unlink(dir, &name, false)?;
        file.write_all(b"\0")?;
        return fs::close(file.into());
    }
    Err(ErrorKind::AlreadyExists.into())
}

#[unsafe(no_mangle)]
extern "C" fn storage_check_writable(dir: RawFd) -> c_int {
    fs::status_code(check_writable(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn destination_inspection_never_creates_or_follows_a_link() {
        let temporary = tempfile::tempdir().unwrap();
        let root = File::open(temporary.path()).unwrap();
        let fd = root.as_raw_fd();
        let device = fs::metadata(fd, None).unwrap().device;
        assert_eq!(inspect_destination(fd, device), Ok(()));
        let home = temporary.path().join("homebrew");
        assert!(!home.exists());
        symlink(temporary.path(), &home).unwrap();
        assert_eq!(
            inspect_destination(fd, device),
            Err(c"destination-not-directory")
        );
    }

    #[test]
    fn remount_mark_requires_a_regular_file_with_a_complete_hex_prefix() {
        let temporary = tempfile::tempdir().unwrap();
        let root = File::open(temporary.path()).unwrap();
        let fd = root.as_raw_fd();
        let path = temporary.path().join(".orbit-drive");
        let valid = b"abcdef0123456789abcdef0123456789";
        std::fs::write(&path, [valid.as_slice(), b"\n"].concat()).unwrap();
        assert_eq!(
            read_mark(fd).as_ref().map(cstr_from).unwrap().to_bytes(),
            valid
        );
        std::fs::write(&path, &valid[..31]).unwrap();
        assert!(read_mark(fd).is_none());
        std::fs::write(&path, b"abcdef0123456789abcdef012345678X").unwrap();
        assert!(read_mark(fd).is_none());
        std::fs::remove_file(&path).unwrap();
        let target = temporary.path().join("mark");
        std::fs::write(&target, valid).unwrap();
        symlink(&target, &path).unwrap();
        assert!(read_mark(fd).is_none());
    }
}
