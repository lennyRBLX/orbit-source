use std::ffi::{CStr, CString, c_char, c_int};
use std::fs::File;
use std::io::{self, Error, ErrorKind, Read, Write};
use std::ops::RangeInclusive;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

pub const DIRECTORY_FLAGS: c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Timestamp {
    pub seconds: i64,
    pub nanos: i64,
}

#[repr(C)]
#[derive(Default)]
pub struct Metadata {
    pub mode: u32,
    pub links: u32,
    pub device: u64,
    pub inode: u64,
    pub size: i64,
    pub blocks: i64,
    pub accessed: Timestamp,
    pub modified: Timestamp,
    pub changed: Timestamp,
}

impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32
    }

    pub fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
    }
}

// The SDK uses an older FreeBSD stat and dirent layout. Translate at the ABI.
#[cfg(all(feature = "ps5", target_os = "freebsd"))]
unsafe extern "C" {
    fn orbit_fs_stat(fd: c_int, name: *const c_char, result: *mut Metadata) -> c_int;
    fn orbit_fs_read_dir(dir: *mut libc::DIR) -> *const c_char;
    fn orbit_fs_available(fd: c_int, size: *mut u64) -> c_int;
}

fn status(code: c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::last_os_error())
    }
}

pub fn name(text: &str) -> io::Result<CString> {
    CString::new(text).map_err(|_| ErrorKind::InvalidInput.into())
}

pub fn metadata(fd: RawFd, entry: Option<&CStr>) -> io::Result<Metadata> {
    #[cfg(all(feature = "ps5", target_os = "freebsd"))]
    {
        let mut result = Metadata::default();
        let path = entry.map_or(std::ptr::null(), CStr::as_ptr);
        status(unsafe { orbit_fs_stat(fd, path, &mut result) })?;
        Ok(result)
    }
    #[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
    {
        let mut stat = std::mem::MaybeUninit::uninit();
        status(unsafe {
            match entry {
                Some(name) => libc::fstatat(
                    fd,
                    name.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                ),
                None => libc::fstat(fd, stat.as_mut_ptr()),
            }
        })?;
        let stat = unsafe { stat.assume_init() };
        Ok(Metadata {
            mode: u32::from(stat.st_mode),
            #[cfg(target_os = "macos")]
            links: u32::from(stat.st_nlink),
            #[cfg(not(target_os = "macos"))]
            links: u32::try_from(stat.st_nlink).unwrap_or(u32::MAX),
            device: stat.st_dev as u64,
            inode: stat.st_ino,
            size: stat.st_size,
            blocks: stat.st_blocks,
            accessed: Timestamp {
                seconds: stat.st_atime,
                nanos: stat.st_atime_nsec,
            },
            modified: Timestamp {
                seconds: stat.st_mtime,
                nanos: stat.st_mtime_nsec,
            },
            changed: Timestamp {
                seconds: stat.st_ctime,
                nanos: stat.st_ctime_nsec,
            },
        })
    }
}

pub fn available(fd: RawFd) -> io::Result<u64> {
    #[cfg(all(feature = "ps5", target_os = "freebsd"))]
    {
        let mut size = 0;
        status(unsafe { orbit_fs_available(fd, &mut size) })?;
        Ok(size)
    }
    #[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
    {
        let mut stats = std::mem::MaybeUninit::uninit();
        status(unsafe { libc::fstatvfs(fd, stats.as_mut_ptr()) })?;
        let stats = unsafe { stats.assume_init() };
        let block = if stats.f_frsize == 0 {
            stats.f_bsize
        } else {
            stats.f_frsize
        };
        let blocks: u64 = stats.f_bavail.into();
        Ok(blocks.saturating_mul(block))
    }
}

pub fn open_at(dir: RawFd, name: &CStr, flags: c_int, mode: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags, mode as c_int) };
    if fd < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// Open a regular file relative to a pinned directory without following symlinks.
pub(super) fn open_regular_at(dir: RawFd, name: &CStr) -> io::Result<(OwnedFd, Metadata)> {
    let fd = open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?;
    let info = metadata(fd.as_raw_fd(), None)?;
    if !info.is_file() {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok((fd, info))
}

/// Read exactly the observed file size. JSON callers include the added NUL in
/// the length they pass to cJSON.
pub(super) fn read_snapshot(
    dir: RawFd,
    name: &CStr,
    lengths: RangeInclusive<usize>,
    nul_terminated: bool,
) -> io::Result<Option<Vec<u8>>> {
    let (fd, info) = match open_regular_at(dir, name) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let length = usize::try_from(info.size)
        .ok()
        .filter(|length| lengths.contains(length))
        .ok_or(ErrorKind::InvalidData)?;
    let total = length
        .checked_add(usize::from(nul_terminated))
        .ok_or(ErrorKind::InvalidData)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(total).map_err(io::Error::other)?;
    bytes.resize(total, 0);
    File::from(fd).read_exact(&mut bytes[..length])?;
    Ok(Some(bytes))
}

pub fn mkdir(dir: RawFd, name: &CStr) -> io::Result<()> {
    mkdir_mode(dir, name, 0o755)
}

pub(super) fn mkdir_mode(dir: RawFd, name: &CStr, mode: libc::mode_t) -> io::Result<()> {
    status(unsafe { libc::mkdirat(dir, name.as_ptr(), mode) })
}

pub fn sync(fd: RawFd) -> io::Result<()> {
    status(unsafe { libc::fsync(fd) })
}

pub fn set_times(fd: RawFd, accessed: Timestamp, modified: Timestamp) -> io::Result<()> {
    let times = [accessed, modified].map(|time| libc::timespec {
        tv_sec: time.seconds as libc::time_t,
        tv_nsec: time.nanos as libc::c_long,
    });
    status(unsafe { libc::futimens(fd, times.as_ptr()) })
}

pub fn unlink(dir: RawFd, name: &CStr, directory: bool) -> io::Result<()> {
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    status(unsafe { libc::unlinkat(dir, name.as_ptr(), flags) })
}

pub fn rename(from: RawFd, source: &CStr, to: RawFd, target: &CStr) -> io::Result<()> {
    status(unsafe { libc::renameat(from, source.as_ptr(), to, target.as_ptr()) })
}

/// Write, sync and close `file`, then rename `temporary` over `target`.
/// `file` must identify `temporary` relative to `dir` and be positioned for
/// the write. The caller handles truncation, staging cleanup and directory sync.
pub(super) fn write_and_rename(
    dir: RawFd,
    temporary: &CStr,
    target: &CStr,
    mut file: File,
    data: &[u8],
) -> io::Result<()> {
    file.write_all(data)?;
    file.sync_all()?;
    close(file.into())?;
    rename(dir, temporary, dir, target)
}

pub(super) enum PublishFileError {
    Link(io::Error),
    Reserve(io::Error),
    Rename(io::Error),
}

pub(super) fn publish_file_with_stage(
    from: RawFd,
    source: &CStr,
    to: RawFd,
    target: &CStr,
) -> Result<(), PublishFileError> {
    let linked = status(unsafe { libc::linkat(from, source.as_ptr(), to, target.as_ptr(), 0) });
    match linked {
        Ok(()) => {
            let _ = unlink(from, source, false);
            return Ok(());
        }
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS)
            ) => {}
        Err(error) => return Err(PublishFileError::Link(error)),
    }
    // exFAT cannot link a file. Create the target exclusively before renaming.
    let reserved = open_at(
        to,
        target,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )
    .map_err(PublishFileError::Reserve)?;
    let result = rename(from, source, to, target);
    drop(reserved);
    if result.is_err() {
        let _ = unlink(to, target, false);
    }
    result.map_err(PublishFileError::Rename)
}

pub fn publish_file(from: RawFd, source: &CStr, to: RawFd, target: &CStr) -> io::Result<()> {
    publish_file_with_stage(from, source, to, target).map_err(|error| match error {
        PublishFileError::Link(error)
        | PublishFileError::Reserve(error)
        | PublishFileError::Rename(error) => error,
    })
}

pub fn publish_directory(from: RawFd, source: &CStr, to: RawFd, target: &CStr) -> io::Result<()> {
    // Reserve the destination exclusively, then verify that its name still
    // identifies our directory before renaming or cleaning it up.
    mkdir_mode(to, target, 0o700)?;
    let reserved = open_at(to, target, DIRECTORY_FLAGS, 0)?;
    let info = metadata(reserved.as_raw_fd(), None)?;
    let same_directory = || {
        metadata(to, Some(target))
            .is_ok_and(|current| current.device == info.device && current.inode == info.inode)
    };
    if !same_directory() {
        return Err(Error::from_raw_os_error(libc::EEXIST));
    }
    let result = rename(from, source, to, target);
    if result.is_err() && same_directory() {
        let _ = unlink(to, target, true);
    }
    result
}

pub struct Directory(*mut libc::DIR);

impl Directory {
    pub fn open(fd: RawFd) -> io::Result<Self> {
        // Reopen "." to get a new directory position for each scan.
        let reader = open_at(fd, c".", DIRECTORY_FLAGS, 0)?;
        let dir = unsafe { libc::fdopendir(reader.as_raw_fd()) };
        if dir.is_null() {
            return Err(Error::last_os_error());
        }
        std::mem::forget(reader);
        Ok(Self(dir))
    }

    pub fn next(&mut self) -> io::Result<Option<&CStr>> {
        loop {
            errno::set_errno(errno::Errno(0));
            #[cfg(all(feature = "ps5", target_os = "freebsd"))]
            let entry = unsafe { orbit_fs_read_dir(self.0) };
            #[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
            let entry = unsafe {
                libc::readdir(self.0)
                    .as_ref()
                    .map_or(std::ptr::null::<c_char>(), |dirent| dirent.d_name.as_ptr())
            };
            if entry.is_null() {
                let code = errno::errno().0;
                return if code == 0 {
                    Ok(None)
                } else {
                    Err(Error::from_raw_os_error(code))
                };
            }
            let name = unsafe { CStr::from_ptr(entry) };
            if name != c"." && name != c".." {
                return Ok(Some(name));
            }
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

pub fn close(fd: OwnedFd) -> io::Result<()> {
    status(unsafe { libc::close(fd.into_raw_fd()) })
}

pub fn status_code(result: io::Result<()>) -> c_int {
    match result {
        Ok(()) => 0,
        Err(error) => {
            errno::set_errno(errno::Errno(error.raw_os_error().unwrap_or(libc::EINVAL)));
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn snapshots_distinguish_missing_invalid_and_valid_files() {
        let root = tempfile::tempdir().unwrap();
        let directory = File::open(root.path()).unwrap();
        let fd = directory.as_raw_fd();

        assert!(read_snapshot(fd, c"file", 1..=4, false).unwrap().is_none());

        let file = root.path().join("file");
        std::fs::write(&file, b"data").unwrap();
        assert_eq!(
            read_snapshot(fd, c"file", 1..=4, false).unwrap().unwrap(),
            b"data"
        );
        assert_eq!(
            read_snapshot(fd, c"file", 1..=4, true).unwrap().unwrap(),
            b"data\0"
        );

        assert_eq!(
            read_snapshot(fd, c"file", 1..=3, false).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_snapshot(fd, c".", 1..=4, false).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        symlink(&file, root.path().join("link")).unwrap();
        assert!(read_snapshot(fd, c"link", 1..=4, false).is_err());
    }
}
