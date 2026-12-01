use std::ffi::{CStr, CString, c_char, c_int, c_uint};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use super::{
    extract::{copy_text, leaf_ok},
    files_view::{absolute, progress},
    fs,
    text::lower_hex,
};

const DEPTH_LIMIT: usize = 64;
const TREE_LIMIT: c_uint = 200_000;
const COPY_STAGING: &[u8] = b".orbit-copy-";
const DRIVE_MISSING: &CStr =
    c"A drive or folder isn't there anymore. Check the drives and try again.";
const SOURCE_MISSING: &CStr = /* i18n */
    c"This isn't there anymore. Open the folder again and retry.";
const DESTINATION_EXISTS: &CStr = c"A file or folder with that name already exists here.";
const MOVE_FAILED: &CStr = /* i18n */ c"Couldn't move it. Check the drive and try again.";
const NOT_ENOUGH_SPACE: &CStr = /* i18n */
    c"There isn't enough free space on the destination drive.";
const DESTINATION_BUSY: &CStr = /* i18n */ c"A download or transfer is using this.";
const SOURCE_CHANGED: &CStr = /* i18n */
    c"The source changed while it was being copied. The originals have been kept. Try again.";
const REMOVE_ORIGINALS_FAILED: &CStr = /* i18n */
    c"The copy is in place, but some originals couldn't be deleted. Delete them in Files.";
const CHUNK: usize = 4 * 1024 * 1024;
pub(super) const COUNTED: c_int = 1;
pub(super) const CANCELLABLE: c_int = 2;
pub(super) const HISTORY: c_int = 4;
const READ_ERROR: &CStr = /* i18n */
    c"Some files couldn't be read. Check the drive and try again.";
const TREE_LIMIT_ERROR: &CStr = /* i18n */
    c"This folder has too many files or levels for Orbit to handle at once.";
const SPECIAL_ERROR: &CStr = /* i18n */
    c"This contains links or special files Orbit can't copy.";
const CHANGED_ERROR: &CStr = /* i18n */ c"The source file changed while it was being copied. The original has been kept. Try again.";
const DELETE_ERROR: &CStr = /* i18n */
    c"Some files couldn't be deleted. Check the drive and try again.";
const FULL_ERROR: &CStr = /* i18n */ c"The destination drive is full.";
const COPY_ERROR: &CStr = /* i18n */
    c"Some files couldn't be copied. Check the drives and try again.";

unsafe extern "C" {
    fn orbit_files_copy_reserve(dir: RawFd, bytes: i64) -> bool;
    fn orbit_files_copy_destination(name: *const c_char, path: *const c_char) -> bool;
    fn orbit_files_copy_removing_originals();
    fn history_stopping() -> bool;
}

enum Failure {
    Stopped,
    Message(&'static CStr),
}

type Result<T> = std::result::Result<T, Failure>;

fn report(result: Result<()>, error: *mut c_char, capacity: usize) -> c_int {
    match result {
        Ok(()) => 0,
        Err(Failure::Stopped) => 1,
        Err(Failure::Message(message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            -1
        }
    }
}

fn copy_error(error: io::Error) -> Failure {
    Failure::Message(if error.raw_os_error() == Some(libc::ENOSPC) {
        FULL_ERROR
    } else {
        COPY_ERROR
    })
}

#[repr(C)]
#[derive(Default, PartialEq, Eq)]
pub struct Tally {
    pub(super) bytes: i64,
    entries: c_uint,
    signature: u64,
}

pub(super) fn same_node(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.device == right.device
        && left.inode == right.inode
        && left.mode & libc::S_IFMT as u32 == right.mode & libc::S_IFMT as u32
}

fn open_checked_dir(parent: RawFd, name: &CStr, expected: &fs::Metadata) -> io::Result<OwnedFd> {
    let opened = fs::open_at(parent, name, fs::DIRECTORY_FLAGS, 0)?;
    let actual = fs::metadata(opened.as_raw_fd(), None)?;
    if !same_node(expected, &actual) {
        return Err(io::Error::from_raw_os_error(libc::ESTALE));
    }
    Ok(opened)
}

fn tally(
    parent: RawFd,
    name: &CStr,
    device: u64,
    depth: usize,
    strict: bool,
    total: &mut Tally,
    stop: &impl Fn() -> bool,
) -> Result<()> {
    let denied = |_| Failure::Message(READ_ERROR);
    let meta = fs::metadata(parent, Some(name)).map_err(denied)?;
    total.entries += 1;
    if total.entries > TREE_LIMIT || depth > DEPTH_LIMIT {
        return Err(Failure::Message(TREE_LIMIT_ERROR));
    }
    // The order-independent fingerprint detects changes before deleting a moved tree.
    let fields = [
        depth as u64,
        meta.device,
        meta.inode,
        u64::from(meta.mode),
        meta.size as u64,
        meta.modified.seconds as u64,
        meta.modified.nanos as u64,
        meta.changed.seconds as u64,
        meta.changed.nanos as u64,
    ];
    total.signature ^= name
        .to_bytes()
        .iter()
        .map(|&byte| u64::from(byte))
        .chain(fields)
        .fold(1_469_598_103_934_665_603, |hash, field| {
            (hash ^ field).wrapping_mul(1_099_511_628_211)
        });
    if meta.is_file() {
        if meta.device != device || meta.size < 0 {
            return Err(Failure::Message(READ_ERROR));
        }
        total.bytes = total
            .bytes
            .checked_add(meta.size)
            .ok_or(Failure::Message(READ_ERROR))?;
        return Ok(());
    }
    if !meta.is_dir() || meta.device != device {
        return if strict {
            Err(Failure::Message(SPECIAL_ERROR))
        } else {
            Ok(())
        };
    }
    let dir = open_checked_dir(parent, name, &meta).map_err(denied)?;
    let fd = dir.as_raw_fd();
    let mut entries = fs::Directory::open(fd).map_err(denied)?;
    while let Some(entry) = entries.next().map_err(denied)? {
        tally(fd, entry, device, depth + 1, strict, total, stop)?;
        if stop() {
            return Err(Failure::Stopped);
        }
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_files_tally(
    parent: RawFd,
    name: *const c_char,
    device: u64,
    strict: bool,
    total: *mut Tally,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let (name, total) = unsafe { (CStr::from_ptr(name), &mut *total) };
    report(
        tally(parent, name, device, 0, strict, total, &progress::stopped),
        error,
        capacity,
    )
}

#[derive(Clone, Copy)]
struct Side<'a> {
    parent: RawFd,
    name: &'a CStr,
}

struct Copy<'a, Checkpoint, Advance> {
    device: u64,
    buffer: &'a mut [u8],
    checkpoint: Checkpoint,
    advance: Advance,
}

impl<Checkpoint: Fn() -> bool, Advance: FnMut(i64)> Copy<'_, Checkpoint, Advance> {
    fn entry(&mut self, from: Side<'_>, to: Side<'_>, depth: usize) -> Result<()> {
        if (self.checkpoint)() {
            return Err(Failure::Stopped);
        }
        if depth > DEPTH_LIMIT {
            return Err(Failure::Message(COPY_ERROR));
        }
        let meta = fs::metadata(from.parent, Some(from.name)).map_err(copy_error)?;
        if meta.device != self.device {
            return Err(Failure::Message(COPY_ERROR));
        }
        let output = if meta.is_dir() {
            let source = open_checked_dir(from.parent, from.name, &meta).map_err(copy_error)?;
            let source_fd = source.as_raw_fd();
            fs::mkdir(to.parent, to.name).map_err(copy_error)?;
            let output =
                fs::open_at(to.parent, to.name, fs::DIRECTORY_FLAGS, 0).map_err(copy_error)?;
            let mut entries = fs::Directory::open(source_fd).map_err(copy_error)?;
            while let Some(name) = entries.next().map_err(copy_error)? {
                self.entry(
                    Side {
                        parent: source_fd,
                        name,
                    },
                    Side {
                        parent: output.as_raw_fd(),
                        name,
                    },
                    depth + 1,
                )?;
            }
            output
        } else if meta.is_file() {
            self.file(from, to, &meta)?
        } else {
            return Err(Failure::Message(SPECIAL_ERROR));
        };
        fs::set_times(output.as_raw_fd(), meta.accessed, meta.modified).map_err(copy_error)?;
        fs::sync(output.as_raw_fd()).map_err(copy_error)?;
        fs::close(output).map_err(copy_error)
    }

    fn file(&mut self, from: Side<'_>, to: Side<'_>, expected: &fs::Metadata) -> Result<OwnedFd> {
        let fd = fs::open_at(
            from.parent,
            from.name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .map_err(copy_error)?;
        let opened = fs::metadata(fd.as_raw_fd(), None).map_err(copy_error)?;
        if !same_node(expected, &opened) {
            return Err(Failure::Message(COPY_ERROR));
        }
        let mut from = File::from(fd);
        let fd = fs::open_at(
            to.parent,
            to.name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o644,
        )
        .map_err(copy_error)?;
        let mut to = File::from(fd);
        loop {
            if (self.checkpoint)() {
                return Err(Failure::Stopped);
            }
            match from.read(self.buffer) {
                Ok(0) => break,
                Ok(count) => {
                    to.write_all(&self.buffer[..count]).map_err(copy_error)?;
                    (self.advance)(count as i64);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(copy_error(error)),
            }
        }
        let after =
            fs::metadata(from.as_raw_fd(), None).map_err(|_| Failure::Message(CHANGED_ERROR))?;
        if after.size != expected.size
            || after.modified != expected.modified
            || after.changed != expected.changed
        {
            return Err(Failure::Message(CHANGED_ERROR));
        }
        Ok(to.into())
    }
}

fn remove_tree(
    parent: RawFd,
    name: &CStr,
    device: u64,
    depth: usize,
    checkpoint: &impl Fn() -> bool,
    removed: &impl Fn(i64),
) -> Result<()> {
    let denied = |_| Failure::Message(DELETE_ERROR);
    if checkpoint() {
        return Err(Failure::Stopped);
    }
    let meta = match fs::metadata(parent, Some(name)) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(denied(error)),
    };
    if meta.device != device {
        return Err(Failure::Message(DELETE_ERROR));
    }
    remove_known_tree(parent, name, device, depth, meta, checkpoint, removed)
}

fn remove_known_tree(
    parent: RawFd,
    name: &CStr,
    device: u64,
    depth: usize,
    meta: fs::Metadata,
    checkpoint: &impl Fn() -> bool,
    removed: &impl Fn(i64),
) -> Result<()> {
    let denied = |_| Failure::Message(DELETE_ERROR);
    if !meta.is_dir() {
        fs::unlink(parent, name, false).map_err(denied)?;
        if meta.is_file() {
            removed(meta.size);
        }
        return if checkpoint() {
            Err(Failure::Stopped)
        } else {
            Ok(())
        };
    }
    if depth > DEPTH_LIMIT {
        return Err(Failure::Message(DELETE_ERROR));
    }
    let dir = open_checked_dir(parent, name, &meta).map_err(denied)?;
    let fd = dir.as_raw_fd();
    // Some filesystems skip entries removed during iteration. Reopen and retry.
    for _ in 0..4 {
        let mut entries = fs::Directory::open(fd).map_err(denied)?;
        while let Some(entry) = entries.next().map_err(denied)? {
            remove_tree(fd, entry, device, depth + 1, checkpoint, removed)?;
        }
        let named = fs::metadata(parent, Some(name)).map_err(denied)?;
        if !same_node(&meta, &named) {
            return Err(Failure::Message(DELETE_ERROR));
        }
        match fs::unlink(parent, name, true) {
            Ok(()) => return Ok(()),
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {}
            Err(error) => return Err(denied(error)),
        }
    }
    Err(Failure::Message(DELETE_ERROR))
}

/// The Library caller holds the drive reservation and supplies a checked source entry.
pub(super) fn remove_library_tree(
    parent: RawFd,
    name: &CStr,
    checked: fs::Metadata,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    report(
        remove_known_tree(parent, name, checked.device, 0, checked, &|| false, &|_| {}),
        error,
        capacity,
    )
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_files_remove_tree(
    parent: RawFd,
    name: *const c_char,
    device: u64,
    mode: c_int,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let checkpoint = || {
        // History can stop before an entry. A file operation can pause or cancel.
        (mode & HISTORY != 0 && unsafe { history_stopping() })
            || (mode & CANCELLABLE != 0 && progress::checkpoint())
    };
    let removed = |bytes| {
        if mode & COUNTED != 0 {
            progress::advance(bytes);
        }
    };
    let name = unsafe { CStr::from_ptr(name) };
    report(
        remove_tree(parent, name, device, 0, &checkpoint, &removed),
        error,
        capacity,
    )
}

fn sweep(dir: RawFd, prefix: &[u8], device: u64) {
    let mut names = Vec::new();
    if let Ok(mut entries) = fs::Directory::open(dir) {
        while names.len() < 8 {
            let Ok(Some(name)) = entries.next() else {
                break;
            };
            let nonce = name
                .to_bytes()
                .strip_prefix(prefix)
                .and_then(|suffix| suffix.strip_prefix(b"files-"));
            if nonce.is_some_and(|nonce| lower_hex(nonce, 16)) {
                names.push(name.to_owned());
            }
        }
    }
    for name in names {
        let _ = remove_tree(dir, &name, device, 0, &|| false, &|_| {});
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_files_sweep(dir: RawFd, prefix: *const c_char, device: u64) {
    sweep(dir, unsafe { CStr::from_ptr(prefix) }.to_bytes(), device);
}

#[repr(C)]
pub struct CopyPlan {
    pub(super) src: RawFd,
    pub(super) dst: RawFd,
    pub(super) move_file: bool,
    pub(super) same_drive: bool,
    pub(super) src_device: u64,
    pub(super) dst_device: u64,
    pub(super) name: *const c_char,
    pub(super) id: *const c_char,
    pub(super) dst_root: *const c_char,
    pub(super) dst_path: *const c_char,
}

fn exists(dir: RawFd, name: &CStr) -> bool {
    !matches!(fs::metadata(dir, Some(name)), Err(error) if error.kind() == ErrorKind::NotFound)
}

fn available_name(dir: RawFd, name: &CStr, folder: bool) -> Option<CString> {
    if !exists(dir, name) {
        return Some(name.to_owned());
    }
    let bytes = name.to_bytes();
    let stem = if folder {
        bytes.len()
    } else {
        bytes
            .iter()
            .rposition(|&b| b == b'.')
            .filter(|&index| index > 0)
            .unwrap_or(bytes.len())
    };
    let (stem, suffix) = bytes.split_at(stem);
    for number in 2..100 {
        let candidate = [stem, format!(" ({number})").as_bytes(), suffix].concat();
        if candidate.len() >= 256 {
            break;
        }
        let candidate = CString::new(candidate).expect("numbered name without NUL");
        if !exists(dir, &candidate) && leaf_ok(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn publish(from: Side<'_>, to: Side<'_>, folder: bool) -> io::Result<()> {
    if folder {
        fs::publish_directory(from.parent, from.name, to.parent, to.name)
    } else {
        fs::publish_file(from.parent, from.name, to.parent, to.name)
    }
}

fn check_source(src: &Side<'_>, expected: &fs::Metadata) -> Result<()> {
    if !fs::metadata(src.parent, Some(src.name)).is_ok_and(|current| {
        same_node(expected, &current)
            && current.size == expected.size
            && current.changed == expected.changed
            && current.modified == expected.modified
    }) {
        return Err(Failure::Message(SOURCE_CHANGED));
    }
    Ok(())
}

fn measure(src: &Side<'_>, device: u64, strict: bool) -> Result<Tally> {
    let mut total = Tally::default();
    tally(
        src.parent,
        src.name,
        device,
        0,
        strict,
        &mut total,
        &progress::stopped,
    )?;
    Ok(total)
}

fn check_running() -> Result<()> {
    if progress::checkpoint() {
        Err(Failure::Stopped)
    } else {
        Ok(())
    }
}

fn copy_plan(plan: &CopyPlan, src: Side<'_>, name: &CStr, staging: &CStr) -> Result<()> {
    let source =
        fs::metadata(src.parent, Some(src.name)).map_err(|_| Failure::Message(SOURCE_MISSING))?;
    if source.device != plan.src_device || !(source.is_dir() || source.is_file()) {
        return Err(Failure::Message(SOURCE_MISSING));
    }
    check_running()?;
    if plan.move_file && plan.same_drive {
        if exists(plan.dst, src.name) {
            return Err(Failure::Message(DESTINATION_EXISTS));
        }
        let total = match measure(&src, plan.src_device, false) {
            Ok(total) => {
                progress::total(total.bytes);
                total.bytes
            }
            Err(Failure::Stopped) => return Err(Failure::Stopped),
            Err(Failure::Message(_)) => 0,
        };
        check_running()?;
        check_source(&src, &source)?;
        publish(
            src,
            Side {
                parent: plan.dst,
                name,
            },
            source.is_dir(),
        )
        .and_then(|()| fs::sync(plan.dst))
        .map_err(|_| Failure::Message(MOVE_FAILED))?;
        progress::processed(total);
        return Ok(());
    }
    let total = measure(&src, plan.src_device, true)?;
    progress::total(total.bytes);
    if !unsafe { orbit_files_copy_reserve(plan.dst, total.bytes) } {
        return Err(Failure::Message(NOT_ENOUGH_SPACE));
    }
    let destination_name = if plan.move_file {
        (!exists(plan.dst, name)).then(|| name.to_owned())
    } else {
        available_name(plan.dst, name, source.is_dir())
    }
    .ok_or(Failure::Message(DESTINATION_EXISTS))?;
    let (root, path) = unsafe { (CStr::from_ptr(plan.dst_root), CStr::from_ptr(plan.dst_path)) };
    let destination = absolute(root, path, &destination_name);
    if !unsafe { orbit_files_copy_destination(destination_name.as_ptr(), destination.as_ptr()) } {
        return Err(Failure::Message(DESTINATION_BUSY));
    }
    sweep(plan.dst, COPY_STAGING, plan.dst_device);
    fs::mkdir_mode(plan.dst, staging, 0o700).map_err(copy_error)?;
    let copied = (|| {
        let stage = fs::open_at(plan.dst, staging, fs::DIRECTORY_FLAGS, 0).map_err(copy_error)?;
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(CHUNK)
            .map_err(|_| Failure::Message(COPY_ERROR))?;
        buffer.resize(CHUNK, 0);
        let mut copy = Copy {
            device: plan.src_device,
            buffer: &mut buffer,
            checkpoint: progress::checkpoint,
            advance: progress::advance,
        };
        copy.entry(
            src,
            Side {
                parent: stage.as_raw_fd(),
                name: &destination_name,
            },
            0,
        )?;
        check_running()?;
        match measure(&src, plan.src_device, true) {
            Err(Failure::Stopped) => return Err(Failure::Stopped),
            Ok(after) if total == after => {}
            _ => return Err(Failure::Message(SOURCE_CHANGED)),
        }
        if exists(plan.dst, &destination_name) {
            return Err(Failure::Message(DESTINATION_EXISTS));
        }
        publish(
            Side {
                parent: stage.as_raw_fd(),
                name: &destination_name,
            },
            Side {
                parent: plan.dst,
                name: &destination_name,
            },
            source.is_dir(),
        )
        .map_err(copy_error)
    })();
    let _ = remove_tree(plan.dst, staging, plan.dst_device, 0, &|| false, &|_| {});
    copied?;
    fs::sync(plan.dst).map_err(copy_error)?;
    if plan.move_file {
        unsafe { orbit_files_copy_removing_originals() };
        if check_source(&src, &source).is_err() {
            return Err(Failure::Message(REMOVE_ORIGINALS_FAILED));
        }
        let removed = remove_tree(src.parent, src.name, plan.src_device, 0, &|| false, &|_| {});
        progress::processed(total.bytes);
        removed.map_err(|_| Failure::Message(REMOVE_ORIGINALS_FAILED))?;
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_files_run_copy(
    plan: *const CopyPlan,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let plan = unsafe { &*plan };
    // The worker transfers both descriptors, including the one open when its peer failed.
    let from = (plan.src >= 0).then(|| unsafe { OwnedFd::from_raw_fd(plan.src) });
    let to = (plan.dst >= 0).then(|| unsafe { OwnedFd::from_raw_fd(plan.dst) });
    let result = match (&from, &to) {
        (Some(from), Some(_)) => {
            let (id, name) = unsafe { (CStr::from_ptr(plan.id), CStr::from_ptr(plan.name)) };
            let staging =
                CString::new([COPY_STAGING, id.to_bytes()].concat()).expect("copy stage name");
            copy_plan(
                plan,
                Side {
                    parent: from.as_raw_fd(),
                    name,
                },
                name,
                &staging,
            )
        }
        _ => Err(Failure::Message(DRIVE_MISSING)),
    };
    report(result, error, cap)
}
