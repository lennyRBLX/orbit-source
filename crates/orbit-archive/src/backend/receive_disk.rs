use std::ffi::CStr;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI64, Ordering};

use sha2::{Digest, Sha256};

use super::{extract::leaf_ok, fs, text::lower_hex};

const INVALID_STAGE: &str = "Invalid receiver staging entry.";
const FILE_CHANGED: &CStr = /* i18n */ c"The published file changed. It was not modified.";
const PARTIAL_CHANGED: &CStr = /* i18n */ c"The partial file changed. It was not modified.";
pub(super) const PUBLISH_NOT_DURABLE: &CStr = /* i18n */
    c"Could not confirm the completed file on disk. Retry after checking storage.";
const LINK_FAILED: &CStr = /* i18n */
    c"Cannot publish: the destination name is already in use or inaccessible.";
const RESERVE_FAILED: &CStr = /* i18n */ c"Destination filename is already in use.";
const RENAME_FAILED: &CStr = /* i18n */ c"Could not publish the completed file.";
const BUFFER_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: i64 = 10_000_000;
static CHECK_TOTAL: AtomicI64 = AtomicI64::new(0);
static CHECK_DONE: AtomicI64 = AtomicI64::new(0);

pub(super) fn hex_digest(digest: [u8; 32]) -> [u8; 65] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = [0; 65];
    for (byte, pair) in digest.into_iter().zip(text[..64].as_chunks_mut::<2>().0) {
        pair[0] = HEX[usize::from(byte >> 4)];
        pair[1] = HEX[usize::from(byte & 15)];
    }
    text
}

pub(super) fn digest_bytes(input: &[u8]) -> [u8; 65] {
    hex_digest(Sha256::digest(input).into())
}

struct Progress;

impl Progress {
    fn begin(total: i64) -> Self {
        CHECK_DONE.store(0, Ordering::SeqCst);
        CHECK_TOTAL.store(total, Ordering::SeqCst);
        Self
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        CHECK_TOTAL.store(0, Ordering::SeqCst);
        CHECK_DONE.store(0, Ordering::SeqCst);
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_receive_checked_bytes() -> i64 {
    CHECK_DONE.load(Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_receive_check_bytes() -> i64 {
    CHECK_TOTAL.load(Ordering::SeqCst)
}

pub(super) fn hash_reader(
    fd: RawFd,
    length: Option<i64>,
    total: i64,
    stop: impl Fn() -> bool,
    begin: impl FnOnce(),
) -> io::Result<Sha256> {
    let _progress = Progress::begin(total);
    begin();
    let mut buffer = vec![0; BUFFER_BYTES];
    let mut offset = 0;
    let mut hash = Sha256::new();
    loop {
        let size = length.map_or(BUFFER_BYTES, |end| {
            (end - offset).min(BUFFER_BYTES as i64) as usize
        });
        if size == 0 {
            return Ok(hash);
        }
        if stop() {
            return Err(io::Error::from_raw_os_error(libc::ECANCELED));
        }
        let read = unsafe { libc::pread(fd, buffer.as_mut_ptr().cast(), size, offset) };
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if read == 0 {
            return if length.is_none() {
                Ok(hash)
            } else {
                Err(ErrorKind::UnexpectedEof.into())
            };
        }
        hash.update(&buffer[..read as usize]);
        offset += read as i64;
        CHECK_DONE.store(offset, Ordering::SeqCst);
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct FileIdentity {
    pub(super) device: u64,
    pub(super) inode: u64,
}

impl FileIdentity {
    pub(super) fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.device,
            inode: metadata.inode,
        }
    }

    pub(super) fn matches(&self, metadata: &fs::Metadata) -> bool {
        self.device == metadata.device && self.inode == metadata.inode
    }
}

pub(super) fn open_partial(
    dir: RawFd,
    name: &CStr,
    create: bool,
    minimum: i64,
    identity: &mut FileIdentity,
) -> io::Result<OwnedFd> {
    let mut flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    if create {
        flags |= libc::O_CREAT | libc::O_EXCL;
    }
    let fd = fs::open_at(dir, name, flags, 0o600)?;
    let actual = fs::metadata(fd.as_raw_fd(), None).map_err(|_| stale())?;
    if !actual.is_file()
        || actual.links != 1
        || (!create && (!identity.matches(&actual) || actual.size < minimum))
    {
        return Err(stale());
    }
    if create {
        *identity = FileIdentity::of(&actual);
    }
    Ok(fd)
}

pub(super) fn write_at(fd: RawFd, mut offset: i64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let count = unsafe { libc::pwrite(fd, data.as_ptr().cast(), data.len(), offset) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if count == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        offset += count as i64;
        data = &data[count as usize..];
    }
    Ok(())
}

pub(super) fn recover_published(
    dir: RawFd,
    stage: &CStr,
    target: &CStr,
    hash: &CStr,
    size: i64,
    identity: FileIdentity,
    simulate_error: bool,
) -> Option<Result<(), &'static CStr>> {
    let opened = fs::open_at(
        dir,
        target,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    let fd = opened.as_raw_fd();
    let original = fs::metadata(fd, None).ok()?;
    if !original.is_file() || !identity.matches(&original) {
        return None;
    }

    let exact_contents = original.size == size
        && hash_reader(fd, None, size, || false, || {})
            .is_ok_and(|actual| hex_digest(actual.finalize().into()) == hash.to_bytes_with_nul());
    Some(if exact_contents {
        verify_publication(dir, stage, target, fd, &original, simulate_error)
    } else {
        Err(FILE_CHANGED)
    })
}

fn verify_publication(
    dir: RawFd,
    stage: &CStr,
    target: &CStr,
    fd: RawFd,
    original: &fs::Metadata,
    simulate_error: bool,
) -> Result<(), &'static CStr> {
    if !fs::metadata(dir, Some(target)).is_ok_and(|named| same_inode(original, &named)) {
        return Err(FILE_CHANGED);
    }
    let stage_exists = match fs::metadata(dir, Some(stage)) {
        Ok(info) if info.is_file() && same_inode(original, &info) => true,
        Ok(_) => {
            return Err(PARTIAL_CHANGED);
        }
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(_) => return Err(PUBLISH_NOT_DURABLE),
    };
    if original.links != if stage_exists { 2 } else { 1 } {
        return Err(PUBLISH_NOT_DURABLE);
    }
    if stage_exists {
        fs::unlink(dir, stage, false).map_err(|_| PUBLISH_NOT_DURABLE)?;
    }
    set_permissions(fd, published_mode(target), simulate_error).map_err(|_| PUBLISH_NOT_DURABLE)?;
    fs::sync(dir).map_err(|_| PUBLISH_NOT_DURABLE)
}

fn same_inode(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.device == right.device && left.inode == right.inode
}

fn stale() -> io::Error {
    io::Error::from_raw_os_error(libc::ESTALE)
}

pub(super) fn stage_root(name: &CStr) -> bool {
    name.to_bytes()
        .strip_prefix(b".orbit-bundle-")
        .is_some_and(|id| lower_hex(id, 32))
}

pub(super) fn open_folder(
    mut dir: OwnedFd,
    folder: &CStr,
    create: bool,
    bundle_folder: &CStr,
    device: u64,
    inode: u64,
) -> io::Result<OwnedFd> {
    if folder.is_empty() {
        return Ok(dir);
    }
    for (index, part) in folder.to_bytes().split(|byte| *byte == b'/').enumerate() {
        let part = std::ffi::CString::new(part)?;
        if !(if index == 0 {
            stage_root(&part)
        } else {
            leaf_ok(&part)
        }) {
            return Err(ErrorKind::InvalidInput.into());
        }
        if create && index > 0 {
            match fs::mkdir(dir.as_raw_fd(), &part) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        if create {
            fs::sync(dir.as_raw_fd())?;
        }
        let child = fs::open_at(dir.as_raw_fd(), &part, fs::DIRECTORY_FLAGS, 0)?;
        if index == 0 && part.as_c_str() == bundle_folder {
            let actual = fs::metadata(child.as_raw_fd(), None)?;
            if actual.device != device || actual.inode != inode {
                return Err(stale());
            }
        }
        dir = child;
    }
    Ok(dir)
}

fn published_mode(name: &CStr) -> u32 {
    let extension = name.to_bytes().iter().rposition(|byte| *byte == b'.');
    if extension.is_some_and(|dot| {
        let ext = &name.to_bytes()[dot + 1..];
        [b"bin".as_slice(), b"elf", b"self", b"prx", b"sprx"]
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
    }) {
        0o755
    } else {
        0o644
    }
}

fn set_permissions(fd: RawFd, mode: u32, simulate_error: bool) -> io::Result<()> {
    let accessible = |current: u32| current & mode == mode && current & 0o7000 == 0;
    // exFAT may expose fixed permissions that already satisfy this check.
    if accessible(fs::metadata(fd, None)?.mode) {
        return Ok(());
    }
    if simulate_error {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    if unsafe { libc::fchmod(fd, mode as libc::mode_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    fs::sync(fd)?;
    if !accessible(fs::metadata(fd, None)?.mode) {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    Ok(())
}

pub(super) fn file_access(fd: RawFd, name: &CStr, simulate_error: bool) -> io::Result<()> {
    set_permissions(fd, published_mode(name), simulate_error)
}

struct Tree {
    device: u64,
    files_left: i64,
    bytes_left: i64,
    entries_left: i64,
    simulate_error: bool,
}

impl Tree {
    fn entry(&mut self) -> io::Result<()> {
        self.entries_left -= 1;
        if self.entries_left < 0 {
            return Err(io::Error::other(INVALID_STAGE));
        }
        Ok(())
    }

    fn visit(&mut self, fd: RawFd, depth: usize) -> io::Result<()> {
        if depth > 256 {
            return Err(io::Error::other(INVALID_STAGE));
        }
        self.entry()?;
        let mut entries = fs::Directory::open(fd)?;
        while let Some(name) = entries.next()? {
            if !leaf_ok(name) {
                return Err(io::Error::other(INVALID_STAGE));
            }
            let before = fs::metadata(fd, Some(name))?;
            if before.device != self.device
                || !(before.is_dir() || before.is_file() && before.links == 1)
            {
                return Err(io::Error::other(INVALID_STAGE));
            }
            let flags = if before.is_dir() {
                fs::DIRECTORY_FLAGS
            } else {
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK
            };
            let opened_fd = fs::open_at(fd, name, flags, 0)?;
            let child = opened_fd.as_raw_fd();
            let opened = fs::metadata(child, None)?;
            if !same_inode(&before, &opened)
                || before.is_dir() != opened.is_dir()
                || (!opened.is_dir() && (!opened.is_file() || opened.links != 1))
            {
                return Err(stale());
            }
            if opened.is_dir() {
                self.visit(child, depth + 1)?;
            } else {
                self.entry()?;
                if self.files_left <= 0 || !(0..=self.bytes_left).contains(&opened.size) {
                    return Err(io::Error::other(INVALID_STAGE));
                }
                self.files_left -= 1;
                self.bytes_left -= opened.size;
                set_permissions(child, published_mode(name), self.simulate_error)?;
            }
            if !same_inode(&opened, &fs::metadata(fd, Some(name))?) {
                return Err(stale());
            }
        }
        set_permissions(fd, 0o755, self.simulate_error)
    }
}

fn bundle_access(dir: RawFd, name: &CStr, inode: u64, mut tree: Tree) -> io::Result<()> {
    let bundle = fs::open_at(dir, name, fs::DIRECTORY_FLAGS, 0)?;
    let actual = fs::metadata(bundle.as_raw_fd(), None)?;
    if actual.device != tree.device || actual.inode != inode {
        return Err(stale());
    }
    tree.visit(bundle.as_raw_fd(), 0)?;
    if tree.files_left != 0 || tree.bytes_left != 0 {
        return Err(io::Error::other(INVALID_STAGE));
    }
    if !same_inode(&actual, &fs::metadata(dir, Some(name))?) {
        return Err(stale());
    }
    Ok(())
}

pub(super) fn prepare_bundle(
    dir: RawFd,
    name: &CStr,
    identity: FileIdentity,
    files: i64,
    bytes: i64,
    simulate_error: bool,
) -> io::Result<()> {
    bundle_access(
        dir,
        name,
        identity.inode,
        Tree {
            device: identity.device,
            files_left: files,
            bytes_left: bytes,
            entries_left: MAX_ENTRIES,
            simulate_error,
        },
    )
}

pub(super) fn publish_file(dir: RawFd, source: &CStr, target: &CStr) -> Result<(), &'static CStr> {
    fs::publish_file_with_stage(dir, source, dir, target).map_err(|error| match error {
        fs::PublishFileError::Link(_) => LINK_FAILED,
        fs::PublishFileError::Reserve(_) => RESERVE_FAILED,
        fs::PublishFileError::Rename(_) => RENAME_FAILED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, read, write};
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn durable_prefix_hash_can_be_reused_and_rejects_short_or_interrupted_reads() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        write(temp.path(), b"durable tail").unwrap();
        let fd = temp.as_file().as_raw_fd();
        let mut hash = hash_reader(fd, Some(7), 7, || false, || {}).unwrap();
        assert_eq!(
            hex_digest(hash.clone().finalize().into()),
            digest_bytes(b"durable")
        );
        hash.update(b" suffix");
        assert_eq!(
            hex_digest(hash.finalize().into()),
            digest_bytes(b"durable suffix")
        );
        assert!(hash_reader(fd, Some(13), 13, || false, || {}).is_err());
        assert!(hash_reader(fd, Some(7), 7, || true, || {}).is_err());
        assert_eq!(orbit_receive_check_bytes(), 0);
    }

    #[test]
    fn interrupted_publication_preserves_an_unrelated_stage() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("app.ELF");
        let stage = root.path().join(".orbit-zero-file.part");
        write(&target, b"expected contents").unwrap();
        write(&stage, b"another file").unwrap();
        let root_fd = File::open(root.path()).unwrap();
        let file = File::open(&target).unwrap();
        let actual = fs::metadata(file.as_raw_fd(), None).unwrap();
        let recover = |original: &fs::Metadata| {
            verify_publication(
                root_fd.as_raw_fd(),
                c".orbit-zero-file.part",
                c"app.ELF",
                file.as_raw_fd(),
                original,
                false,
            )
        };
        assert_eq!(recover(&actual), Err(PARTIAL_CHANGED),);
        assert_eq!(read(&stage).unwrap(), b"another file");

        std::fs::remove_file(&stage).unwrap();
        std::fs::hard_link(&target, &stage).unwrap();
        recover(&fs::metadata(file.as_raw_fd(), None).unwrap()).unwrap();
        assert!(!stage.exists());
        assert_eq!(read(target).unwrap(), b"expected contents");
    }

    #[test]
    fn folder_requires_original_inode_and_bundle_rejects_extra_links() {
        let root = tempfile::tempdir().unwrap();
        let stage = root
            .path()
            .join(".orbit-bundle-abcdef0123456789abcdef0123456789");
        std::fs::create_dir(&stage).unwrap();
        let meta = stage.metadata().unwrap();
        let dir = File::open(root.path()).unwrap();
        let fd = dir.as_raw_fd();
        let stage_name = c".orbit-bundle-abcdef0123456789abcdef0123456789";
        assert!(
            open_folder(
                dir.try_clone().unwrap().into(),
                c".orbit-bundle-abcdef0123456789abcdef0123456789/nested",
                true,
                stage_name,
                meta.dev(),
                meta.ino() + 1,
            )
            .is_err()
        );
        assert!(!stage.join("nested").exists());
        let nested = open_folder(
            dir.try_clone().unwrap().into(),
            c".orbit-bundle-abcdef0123456789abcdef0123456789/nested",
            true,
            stage_name,
            meta.dev(),
            meta.ino(),
        )
        .unwrap();
        fs::open_at(
            nested.as_raw_fd(),
            c"app.ELF",
            libc::O_WRONLY | libc::O_CREAT,
            0o600,
        )
        .unwrap();
        let tree = || Tree {
            device: meta.dev(),
            files_left: 1,
            bytes_left: 0,
            entries_left: MAX_ENTRIES,
            simulate_error: false,
        };
        let file = stage.join("nested/app.ELF");
        std::fs::hard_link(&file, root.path().join("external")).unwrap();
        assert!(bundle_access(fd, stage_name, meta.ino(), tree()).is_err());
        std::fs::remove_file(root.path().join("external")).unwrap();
        bundle_access(fd, stage_name, meta.ino(), tree()).unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o755);
        assert_eq!(read(file).unwrap(), b"");
    }
}
