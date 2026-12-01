use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{self, Read},
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

use super::{extract::copy_text, fs};

const STORAGE_LIMIT: usize = 17;
const PARENT_CAP: usize = 768;
const LEAF_CAP: usize = 256;
const CHUNK: usize = 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 200_000;

const SOURCE_CHANGED: &[u8] = b"This game's source changed. Select it again.";

#[repr(C)]
#[derive(Clone, Copy)]
struct Drive {
    id: [c_char; 24],
    root: [c_char; 512],
    device: u64,
    inode: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Identity {
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) size: i64,
    pub(super) modified_seconds: i64,
    pub(super) modified_nanoseconds: i64,
    change_seconds: i64,
    change_nanoseconds: i64,
    pub(super) mode: u32,
    pub(super) links: u32,
}

impl Identity {
    pub(super) fn same_removal_source(&self, candidate: &super::fs::Metadata) -> bool {
        self.device == candidate.device
            && self.inode == candidate.inode
            && self.mode == candidate.mode
            && self.change_seconds == candidate.changed.seconds
            && self.change_nanoseconds == candidate.changed.nanos
    }

    pub(super) fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32
    }

    pub(super) fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
    }
}

unsafe extern "C" {
    fn orbit_library_verify_drives(drives: *mut Drive, capacity: usize) -> usize;
    fn orbit_library_verify_open(drive: *const Drive, parent: *const c_char) -> c_int;
    fn orbit_library_verify_stat(
        fd: c_int,
        name: *const c_char,
        native: *mut c_void,
        result: *mut Identity,
    ) -> c_int;
    fn orbit_library_verify_identity(native: *const c_void, result: *mut Identity);
    fn orbit_library_verify_cancelled(cancel: *const c_void) -> bool;

}

/// The pointer is to a live native SDK or host struct stat owned by the caller.
pub(super) unsafe fn native_identity(native: *const c_void) -> Identity {
    let mut result = Identity::default();
    unsafe { orbit_library_verify_identity(native, &mut result) };
    result
}

/// The caller retains the native atomic for the duration of this check.
pub(super) unsafe fn cancelled(cancel: *const c_void) -> bool {
    !cancel.is_null() && unsafe { orbit_library_verify_cancelled(cancel) }
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
pub(super) fn stat(fd: RawFd, name: Option<&CStr>) -> io::Result<Identity> {
    let mut identity = Identity::default();
    let name = name.map_or(std::ptr::null(), CStr::as_ptr);
    if unsafe { orbit_library_verify_stat(fd, name, std::ptr::null_mut(), &mut identity) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(identity)
}

#[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
pub(super) fn stat(fd: RawFd, name: Option<&CStr>) -> io::Result<Identity> {
    let mut info = MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        match name {
            Some(name) => libc::fstatat(
                fd,
                name.as_ptr(),
                info.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ),
            None => libc::fstat(fd, info.as_mut_ptr()),
        }
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok(Identity {
        device: info.st_dev as u64,
        inode: info.st_ino,
        size: info.st_size,
        modified_seconds: info.st_mtime,
        modified_nanoseconds: info.st_mtime_nsec,
        change_seconds: info.st_ctime,
        change_nanoseconds: info.st_ctime_nsec,
        mode: u32::from(info.st_mode),
        #[cfg(target_os = "macos")]
        links: u32::from(info.st_nlink),
        #[cfg(not(target_os = "macos"))]
        links: u32::try_from(info.st_nlink).unwrap_or(u32::MAX),
    })
}

struct PinnedPath {
    parent: OwnedFd,
    name: CString,
    device: u64,
}

impl PinnedPath {
    fn open(path: &CStr) -> Option<Self> {
        let mut drives = [MaybeUninit::<Drive>::uninit(); STORAGE_LIMIT];
        let count =
            unsafe { orbit_library_verify_drives(drives.as_mut_ptr().cast(), drives.len()) };
        for drive in &drives[..count] {
            let drive = unsafe { drive.assume_init_ref() };
            let root = unsafe { CStr::from_ptr(drive.root.as_ptr()) };
            let Some(relative) = path
                .to_bytes()
                .strip_prefix(root.to_bytes())
                .and_then(|path| path.strip_prefix(b"/"))
            else {
                continue;
            };
            let (parent, name) = match relative.iter().rposition(|&byte| byte == b'/') {
                Some(split) => (&relative[..split], &relative[split + 1..]),
                None => (&[][..], relative),
            };
            if parent.len() >= PARENT_CAP
                || name.len() >= LEAF_CAP
                || matches!(name, b"" | b"." | b"..")
            {
                return None;
            }
            let parent = CString::new(parent).ok()?;
            let name = CString::new(name).ok()?;
            let fd = unsafe { orbit_library_verify_open(drive, parent.as_ptr()) };
            if fd < 0 {
                return None;
            }
            return Some(Self {
                parent: unsafe { OwnedFd::from_raw_fd(fd) },
                name,
                device: drive.device,
            });
        }
        None
    }

    fn entry(&self) -> Result<Entry<'_>, VerifyError> {
        Entry::read(self.parent.as_raw_fd(), &self.name, self.device)
    }
}

struct Entry<'a> {
    parent: RawFd,
    name: &'a CStr,
    identity: Identity,
}

impl<'a> Entry<'a> {
    fn read(parent: RawFd, name: &'a CStr, device: u64) -> Result<Self, VerifyError> {
        let identity = stat(parent, Some(name))?;
        if identity.device != device || !(identity.is_file() || identity.is_dir()) {
            return Err(VerifyError::Changed);
        }
        Ok(Self {
            parent,
            name,
            identity,
        })
    }

    fn open(&self) -> Result<File, VerifyError> {
        let flags = libc::O_NONBLOCK
            | if self.identity.is_dir() {
                fs::DIRECTORY_FLAGS
            } else {
                libc::O_RDONLY | libc::O_NOFOLLOW
            };
        let file = File::from(fs::open_at(self.parent, self.name, flags, 0)?);
        self.check_open_identity(&file)?;
        Ok(file)
    }

    fn check_open_identity(&self, file: &File) -> Result<(), VerifyError> {
        if stat(file.as_raw_fd(), None)? != self.identity {
            return Err(VerifyError::Changed);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum VerifyError {
    Cancelled,
    Changed,
}

impl From<io::Error> for VerifyError {
    fn from(_: io::Error) -> Self {
        Self::Changed
    }
}

struct Verification<'a> {
    cancelled: &'a dyn Fn() -> bool,
    progress: &'a mut dyn FnMut(i64),
    entries: usize,
    bytes: i64,
    buffer: Vec<u8>,
}

impl Verification<'_> {
    fn checkpoint(&self) -> Result<(), VerifyError> {
        if (self.cancelled)() {
            return Err(VerifyError::Cancelled);
        }
        Ok(())
    }

    fn compare(&mut self, from: Entry<'_>, to: Entry<'_>, depth: usize) -> Result<(), VerifyError> {
        self.checkpoint()?;
        self.entries += 1;
        if depth > MAX_DEPTH || self.entries > MAX_ENTRIES {
            return Err(VerifyError::Changed);
        }
        let directory = from.identity.is_dir();
        if directory != to.identity.is_dir()
            || (!directory && from.identity.size != to.identity.size)
        {
            return Err(VerifyError::Changed);
        }

        let source = from.open()?;
        let destination = to.open()?;
        if directory {
            self.compare_directories(
                source.as_raw_fd(),
                destination.as_raw_fd(),
                from.identity.device,
                to.identity.device,
                depth,
            )?;
        } else {
            self.compare_files(&source, &destination, from.identity.size)?;
        }
        from.check_open_identity(&source)?;
        to.check_open_identity(&destination)
    }

    fn compare_directories(
        &mut self,
        source: RawFd,
        destination: RawFd,
        source_device: u64,
        destination_device: u64,
        depth: usize,
    ) -> Result<(), VerifyError> {
        let mut left = fs::Directory::open(source)?;
        let mut children = 0;
        while let Some(name) = left.next()? {
            self.checkpoint()?;
            let from = Entry::read(source, name, source_device)?;
            let to = Entry::read(destination, name, destination_device)?;
            self.compare(from, to, depth + 1)?;
            children += 1;
        }

        let mut right = fs::Directory::open(destination)?;
        while right.next()?.is_some() {
            self.checkpoint()?;
            if children == 0 {
                return Err(VerifyError::Changed);
            }
            children -= 1;
        }
        if children != 0 {
            return Err(VerifyError::Changed);
        }
        Ok(())
    }

    fn compare_files(
        &mut self,
        mut source: &File,
        mut destination: &File,
        mut remaining: i64,
    ) -> Result<(), VerifyError> {
        while remaining > 0 {
            self.checkpoint()?;
            let count = remaining.min(CHUNK as i64);
            let (left, right) = self.buffer.split_at_mut(CHUNK);
            let left = &mut left[..count as usize];
            let right = &mut right[..count as usize];
            source.read_exact(left)?;
            destination.read_exact(right)?;
            if left != right {
                return Err(VerifyError::Changed);
            }
            remaining -= count;
            self.bytes += count;
            (self.progress)(self.bytes);
        }
        Ok(())
    }
}

fn verify(
    source: &PinnedPath,
    destination: &PinnedPath,
    source_identity: (u64, u64),
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(i64),
) -> Result<(), VerifyError> {
    let from = source.entry()?;
    let to = destination.entry()?;
    if (from.identity.device, from.identity.inode) != source_identity {
        return Err(VerifyError::Changed);
    }
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(2 * CHUNK)
        .map_err(|_| VerifyError::Changed)?;
    buffer.resize(2 * CHUNK, 0);
    Verification {
        cancelled,
        progress,
        entries: 0,
        bytes: 0,
        buffer,
    }
    .compare(from, to, 0)
}

pub(super) fn source_identity(path: &CStr) -> Option<Identity> {
    PinnedPath::open(path)?
        .entry()
        .ok()
        .map(|entry| entry.identity)
}

pub(super) fn verify_copy(
    source: &CStr,
    destination: &CStr,
    original: Identity,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(i64),
) -> Result<(), VerifyError> {
    let source = PinnedPath::open(source).ok_or(VerifyError::Changed)?;
    let destination = PinnedPath::open(destination).ok_or(VerifyError::Changed)?;
    verify(
        &source,
        &destination,
        (original.device, original.inode),
        cancelled,
        progress,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_source_identity(path: *const c_char, native: *mut c_void) -> c_int {
    let Some(path) = PinnedPath::open(unsafe { CStr::from_ptr(path) }) else {
        return -1;
    };
    let mut observed = Identity::default();
    let status = unsafe {
        orbit_library_verify_stat(
            path.parent.as_raw_fd(),
            path.name.as_ptr(),
            native,
            &mut observed,
        )
    };
    if status != 0 || observed.device != path.device || !(observed.is_file() || observed.is_dir()) {
        return -1;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_source_unchanged(
    path: *const c_char,
    expected: *const c_void,
) -> bool {
    let Some(path) = PinnedPath::open(unsafe { CStr::from_ptr(path) }) else {
        return false;
    };
    let expected_identity = unsafe { native_identity(expected) };
    path.entry()
        .is_ok_and(|entry| entry.identity == expected_identity)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_remove_copy(
    path: *const c_char,
    expected: *const c_void,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let Some(path) = PinnedPath::open(unsafe { CStr::from_ptr(path) }) else {
        unsafe { copy_text(error, cap, SOURCE_CHANGED) };
        return -1;
    };
    let identity = unsafe { native_identity(expected) };
    if identity.device != path.device || !(identity.is_file() || identity.is_dir()) {
        unsafe { copy_text(error, cap, SOURCE_CHANGED) };
        return -1;
    }
    super::files_view::remove_game_at(path.parent.as_raw_fd(), &path.name, &identity, error, cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::symlink};

    fn pinned(directory: &tempfile::TempDir, name: &CStr) -> PinnedPath {
        let parent = OwnedFd::from(File::open(directory.path()).unwrap());
        PinnedPath {
            device: stat(parent.as_raw_fd(), None).unwrap().device,
            parent,
            name: name.to_owned(),
        }
    }

    fn check(
        source: &PinnedPath,
        destination: &PinnedPath,
        cancelled: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(i64),
    ) -> Result<(), VerifyError> {
        let identity = source.entry()?.identity;
        verify(
            source,
            destination,
            (identity.device, identity.inode),
            cancelled,
            progress,
        )
    }

    #[test]
    fn compares_nested_copies_and_detects_changed_bytes_and_extra_entries() {
        let storage = tempfile::tempdir().unwrap();
        for name in ["source", "destination"] {
            let tree = storage.path().join(name).join("nested");
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(tree.join("game"), vec![b'a'; CHUNK + 3]).unwrap();
        }
        let source = pinned(&storage, c"source");
        let destination = pinned(&storage, c"destination");
        let mut reported = Vec::new();
        assert_eq!(
            check(&source, &destination, &|| false, &mut |n| reported.push(n)),
            Ok(())
        );
        assert_eq!(reported, [CHUNK as i64, CHUNK as i64 + 3]);

        let target = storage.path().join("destination/nested");
        let mut changed = vec![b'a'; CHUNK + 3];
        changed[CHUNK] = b'b';
        std::fs::write(target.join("game"), changed).unwrap();
        assert_eq!(
            check(&source, &destination, &|| false, &mut |_| {}),
            Err(VerifyError::Changed)
        );

        std::fs::write(target.join("game"), vec![b'a'; CHUNK + 3]).unwrap();
        std::fs::write(target.join("extra"), b"").unwrap();
        assert_eq!(
            check(&source, &destination, &|| false, &mut |_| {}),
            Err(VerifyError::Changed)
        );
    }

    #[test]
    fn rejects_symlinks_and_a_replaced_source_inode() {
        let storage = tempfile::tempdir().unwrap();
        let source = pinned(&storage, c"source");
        let destination = pinned(&storage, c"destination");
        let source_path = storage.path().join("source");
        let destination_path = storage.path().join("destination");
        std::fs::write(&source_path, b"same contents").unwrap();
        symlink(&source_path, &destination_path).unwrap();
        assert_eq!(
            check(&source, &destination, &|| false, &mut |_| {}),
            Err(VerifyError::Changed)
        );

        let original = source.entry().unwrap().identity;
        std::fs::remove_file(&destination_path).unwrap();
        std::fs::rename(&source_path, storage.path().join("original")).unwrap();
        std::fs::write(&source_path, b"same contents").unwrap();
        std::fs::write(&destination_path, b"same contents").unwrap();
        assert_eq!(
            verify(
                &source,
                &destination,
                (original.device, original.inode),
                &|| false,
                &mut |_| {}
            ),
            Err(VerifyError::Changed)
        );
    }

    #[test]
    fn rejects_links_inside_a_tree() {
        let storage = tempfile::tempdir().unwrap();
        for name in ["source", "destination"] {
            std::fs::create_dir(storage.path().join(name)).unwrap();
        }
        std::fs::write(storage.path().join("source/game"), b"same contents").unwrap();
        symlink("../source/game", storage.path().join("destination/game")).unwrap();
        let source = pinned(&storage, c"source");
        let destination = pinned(&storage, c"destination");
        assert_eq!(
            check(&source, &destination, &|| false, &mut |_| {}),
            Err(VerifyError::Changed)
        );
    }

    #[test]
    fn cancellation_takes_precedence_during_destination_scan() {
        let storage = tempfile::tempdir().unwrap();
        for name in ["source", "destination"] {
            let directory = storage.path().join(name);
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(directory.join("game"), b"same contents").unwrap();
        }
        let source = pinned(&storage, c"source");
        let destination = pinned(&storage, c"destination");
        let processed = Cell::new(0);
        assert_eq!(
            check(
                &source,
                &destination,
                &|| processed.get() > 0,
                &mut |bytes| processed.set(bytes),
            ),
            Err(VerifyError::Cancelled)
        );
    }

    #[test]
    fn cancels_after_a_chunk_without_finishing_the_file() {
        let storage = tempfile::tempdir().unwrap();
        for name in ["source", "destination"] {
            std::fs::write(storage.path().join(name), vec![0; CHUNK + 1]).unwrap();
        }
        let source = pinned(&storage, c"source");
        let destination = pinned(&storage, c"destination");
        let processed = Cell::new(0);
        assert_eq!(
            check(&source, &destination, &|| processed.get() > 0, &mut |n| {
                processed.set(n)
            }),
            Err(VerifyError::Cancelled)
        );
        assert_eq!(processed.get(), CHUNK as i64);
    }
}
