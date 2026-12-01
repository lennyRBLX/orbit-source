pub mod platform;
#[cfg(all(feature = "ps5", target_os = "freebsd"))]
mod ps5;

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};

use super::fs::{self, DIRECTORY_FLAGS};

const TITLE: &CStr = c"ORBT00001";
const MANIFEST: &[u8] = include_bytes!("../../../../../build/generated/launcher-manifest.json");
const ICON: &[u8] = include_bytes!("../../../../../launcher/sce_sys/icon0.png");
const OWNER: &[u8] = b"Orbit Store ORBT00001 launcher v1\n";
const FILES_RECORD: &CStr = c"launcher-files-v1";
const OWNED_RECORD: &CStr = c"launcher-owned-v1";
const READY_RECORD: &CStr = c"launcher-ready-v1";

#[derive(Clone, Copy, Debug)]
pub struct Error {
    pub step: &'static str,
    pub system: i32,
    pub platform: i32,
}

impl Error {
    pub fn system(step: &'static str, system: i32) -> Self {
        Self {
            step,
            system,
            platform: 0,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "{}: errno={}, platform=0x{:08x}",
            self.step, self.system, self.platform as u32
        )
    }
}

impl std::error::Error for Error {}

type InstallResult<T> = Result<T, Error>;

pub trait Registration {
    fn missing(&self) -> bool;
    fn prepare(&mut self) -> InstallResult<()>;
    fn register(&mut self) -> InstallResult<()>;
}

trait Step<T> {
    fn step(self, step: &'static str) -> InstallResult<T>;
}

impl<T> Step<T> for io::Result<T> {
    fn step(self, step: &'static str) -> InstallResult<T> {
        self.map_err(|error| Error::system(step, error.raw_os_error().unwrap_or(libc::EIO)))
    }
}

fn matches(dir: RawFd, name: &CStr, bytes: &[u8]) -> io::Result<bool> {
    let fd = match fs::open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(fd) => fd,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let stat = fs::metadata(fd.as_raw_fd(), None)?;
    if !stat.is_file() || stat.size != bytes.len() as i64 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut file = File::from(fd);
    let mut buffer = [0; 512];
    for expected in bytes.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..expected.len()])?;
        if buffer[..expected.len()] != *expected {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
    }
    Ok(true)
}

fn chmod(fd: RawFd, mode: u32) -> io::Result<()> {
    if unsafe { libc::fchmod(fd, mode as libc::mode_t) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn ensure_file(dir: RawFd, name: &CStr, bytes: &[u8]) -> io::Result<()> {
    if matches(dir, name, bytes)? {
        return Ok(());
    }
    let mut file = File::from(fs::open_at(
        dir,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o644,
    )?);
    file.write_all(bytes)?;
    chmod(file.as_raw_fd(), 0o644)?;
    file.sync_all()
}

fn replace_file(dir: RawFd, name: &CStr, bytes: &[u8]) -> io::Result<()> {
    match fs::metadata(dir, Some(name)) {
        Ok(info) if !info.is_file() => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let temporary = fs::name(&format!("{}.orbit-new", name.to_string_lossy()))?;
    let _ = fs::unlink(dir, &temporary, false);
    ensure_file(dir, &temporary, bytes)?;
    let result = fs::rename(dir, &temporary, dir, name);
    if result.is_err() {
        let _ = fs::unlink(dir, &temporary, false);
    }
    result
}

fn record(dir: RawFd, name: &CStr, bytes: &[u8]) -> io::Result<()> {
    if matches(dir, name, bytes).unwrap_or(false) {
        Ok(())
    } else {
        replace_file(dir, name, bytes)
    }
}

fn open_dir(parent: RawFd, name: &CStr, create: bool) -> io::Result<OwnedFd> {
    if create {
        match fs::mkdir(parent, name) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
    }
    let fd = fs::open_at(parent, name, DIRECTORY_FLAGS, 0)?;
    let mode = fs::metadata(fd.as_raw_fd(), None)?.mode;
    if mode & 0o055 != 0o055 {
        chmod(fd.as_raw_fd(), (mode & 0o777) | 0o055)?;
    }
    Ok(fd)
}

fn only_entries(dir: RawFd, allowed: &[&CStr]) -> io::Result<bool> {
    let mut entries = fs::Directory::open(dir)?;
    while let Some(entry) = entries.next()? {
        if !allowed.contains(&entry) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn orbit_layout(parent: RawFd) -> io::Result<bool> {
    let user = fs::open_at(parent, TITLE, DIRECTORY_FLAGS, 0)?;
    if !only_entries(user.as_raw_fd(), &[c"sce_sys"])? {
        return Ok(false);
    }
    let sys = fs::open_at(user.as_raw_fd(), c"sce_sys", DIRECTORY_FLAGS, 0)?;
    let sys = sys.as_raw_fd();
    if !only_entries(
        sys,
        &[
            c"param.json",
            c"icon0.png",
            c"param.json.orbit-new",
            c"icon0.png.orbit-new",
        ],
    )? {
        return Ok(false);
    }
    let fd = fs::open_at(
        sys,
        c"param.json",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?;
    let info = fs::metadata(fd.as_raw_fd(), None)?;
    if !info.is_file() || !(1..4096).contains(&info.size) {
        return Ok(false);
    }
    let mut text = vec![0; info.size as usize];
    File::from(fd).read_exact(&mut text)?;
    Ok(std::str::from_utf8(&text).is_ok_and(|text| {
        !text.contains('\0')
            && text.contains(r#""titleId": "ORBT00001""#)
            && text.contains(r#""titleName": "Orbit Store""#)
            && text.contains(r#""deeplinkUri": "http://127.0.0.1:"#)
    }))
}

fn fingerprint() -> String {
    let hash = MANIFEST
        .iter()
        .chain(ICON)
        .fold(1469598103934665603u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(1099511628211)
        });
    format!("{hash:016x}\n")
}

fn lock(state: RawFd) -> io::Result<OwnedFd> {
    let flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let fd = match fs::open_at(
        state,
        c"launcher.lock",
        flags | libc::O_CREAT | libc::O_EXCL,
        0o600,
    ) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            fs::open_at(state, c"launcher.lock", flags, 0)?
        }
        result => result?,
    };
    if !fs::metadata(fd.as_raw_fd(), None)?.is_file() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    loop {
        if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(fd);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Install or repair the launcher while holding the process-shared state lock.
/// Returns true when this invocation registers the title.
pub fn ensure_at(
    state: BorrowedFd<'_>,
    user_parent: &CStr,
    platform: &mut impl Registration,
) -> InstallResult<bool> {
    let state = state.as_raw_fd();
    let _lock = lock(state).step("lock-launcher")?;
    let app =
        fs::open_at(libc::AT_FDCWD, user_parent, DIRECTORY_FLAGS, 0).step("open-app-parent")?;
    let app = app.as_raw_fd();
    let owned = matches(state, OWNED_RECORD, OWNER).step("verify-ownership-record")?;
    let missing = match fs::metadata(app, Some(TITLE)) {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error).step("check-existing-title"),
    };
    let adopted = !owned && !missing;
    if adopted && !orbit_layout(app).unwrap_or(false) {
        return Err(Error::system("check-existing-title", libc::EEXIST));
    }
    let mut ready = matches(state, READY_RECORD, OWNER).step("verify-ready-record")?;
    if ready && !owned && !adopted {
        return Err(Error::system("verify-ready-record", libc::EINVAL));
    }
    if adopted {
        ready = false;
    }
    if ready && missing {
        fs::unlink(state, READY_RECORD, false).step("clear-deleted-launcher-record")?;
        fs::sync(state).step("sync-deleted-launcher-record")?;
        ready = false;
    }
    if !ready {
        platform.prepare()?;
        ensure_file(state, OWNED_RECORD, OWNER).step("write-ownership-record")?;
        fs::sync(state).step("sync-ownership-directory")?;
    }
    let user = open_dir(app, TITLE, !ready).step("open-title-directory")?;
    let sys = open_dir(user.as_raw_fd(), c"sce_sys", true).step("open-sce-sys-directory")?;
    let sys = sys.as_raw_fd();
    let files = [(c"param.json", MANIFEST), (c"icon0.png", ICON)];
    let build = fingerprint();
    let entry_missing = ready && platform.missing();
    let intact = files
        .iter()
        .all(|(name, bytes)| matches(sys, name, bytes).unwrap_or(false));
    if ready
        && matches(state, FILES_RECORD, build.as_bytes()).unwrap_or(false)
        && intact
        && !entry_missing
    {
        return Ok(false);
    }
    let prepared = if ready { platform.prepare() } else { Ok(()) };
    if let Err(error) = prepared.as_ref() {
        let usable = files.iter().all(|(name, _)| {
            fs::metadata(sys, Some(name)).is_ok_and(|info| info.is_file() && info.size > 0)
        });
        if usable {
            if entry_missing {
                return Err(*error);
            }
            return Ok(false);
        }
    }
    for (index, (name, bytes)) in files.into_iter().enumerate() {
        let steps = if ready {
            ["update-manifest", "update-icon"]
        } else {
            ["verify-or-write-manifest", "verify-or-write-icon"]
        };
        if !matches(sys, name, bytes).unwrap_or(false) {
            replace_file(sys, name, bytes).step(steps[index])?;
        }
    }
    if let Err(error) = prepared {
        return if entry_missing { Err(error) } else { Ok(false) };
    }
    fs::sync(sys).step("sync-launcher-files")?;
    platform.register()?;
    if !ready {
        ensure_file(state, READY_RECORD, OWNER).step("write-ready-record")?;
    }
    record(state, FILES_RECORD, build.as_bytes()).step("write-files-record")?;
    fs::sync(state).step(if ready {
        "write-files-record"
    } else {
        "sync-ready-directory"
    })?;
    Ok(true)
}
