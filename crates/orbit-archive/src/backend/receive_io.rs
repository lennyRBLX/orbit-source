//! Disk operations for one receiver worker. The open file and running checksum
//! stay with that worker across durable checkpoints.
use std::{
    ffi::{CStr, CString, c_void},
    io::{self, ErrorKind},
    os::fd::{AsRawFd, OwnedFd},
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use super::{BundleView, FileView, Identity, Pin, actions::stage, cstr};
use crate::backend::{
    fs,
    receive_disk::{
        PUBLISH_NOT_DURABLE, digest_bytes, file_access, hash_reader, hex_digest, open_folder,
        open_partial, publish_file, recover_published, write_at,
    },
    receive_worker::{self, Action},
    storage::{Drive, open_existing_home},
    text::lower_hex,
};

const UNSAFE_PARTIAL: &CStr = /* i18n */ c"Cannot open the original partial file safely.";
const WRONG_CHUNK: &CStr = /* i18n */ c"Chunk checksum did not match. Retry this chunk.";
const WRITE_FAILED: &CStr = /* i18n */
    c"Could not write and flush the chunk. Check storage space.";
const RECONNECT: &CStr = /* i18n */ c"Reconnect the original destination drive.";
const RECONNECT_RESUME: &CStr = /* i18n */
    c"Reconnect the original destination drive, then resume.";
const WRONG_PREFIX: &CStr = /* i18n */
    c"The saved PS5 partial could not be verified against the computer copy. No files were changed.";
const COMPLETED_MISSING: &CStr = /* i18n */
    c"The completed PS5 file is missing or changed. Keep the computer copy and restart the PS5 transfer after checking the destination.";
const COMPLETED_WRONG: &CStr = /* i18n */
    c"The saved PS5 file does not match the computer copy. No files were changed.";
const PARTIAL_CHANGED: &CStr = /* i18n */ c"The partial file changed; it was not deleted.";
const REMOVE_FAILED: &CStr = /* i18n */ c"Could not remove the partial file.";
const DESTINATION_EXISTS: &CStr = c"A destination file already exists.";
const CREATE_FAILED: &CStr = /* i18n */ c"Cannot save the new partial file.";
const WRONG_FILE: &CStr = /* i18n */
    c"Complete-file checksum did not match. The partial file was retained.";
const DIRECTORY_NOT_DURABLE: &CStr = /* i18n */
    c"File published, but directory durability could not be confirmed.";

static PREFIX_READS: AtomicU32 = AtomicU32::new(0);

type Result<T> = std::result::Result<T, &'static CStr>;

unsafe extern "C" {
    fn orbit_receive_apply_work(work: *mut c_void, file: *const FileView);
}

pub(in crate::backend) fn prefix_reads() -> u32 {
    PREFIX_READS.load(Ordering::Relaxed)
}

pub(super) fn permission_failure() -> bool {
    receive_worker::test_enabled()
        && std::env::var_os("ORBIT_TEST_RECEIVE_PERMISSION_FAILURE").is_some()
}

fn record_prefix_read(length: i64) {
    if length > 0 && receive_worker::test_enabled() {
        PREFIX_READS.fetch_add(1, Ordering::Relaxed);
        if let Some(ms) = receive_worker::test_ms("ORBIT_TEST_RECEIVE_PREFIX_DELAY_MS", 2_000) {
            thread::sleep(Duration::from_millis(ms));
        }
    }
}

fn read_prefix(fd: &OwnedFd, length: i64, record: bool) -> io::Result<Sha256> {
    if length == 0 {
        return Ok(Sha256::new());
    }
    hash_reader(
        fd.as_raw_fd(),
        Some(length),
        length,
        || receive_worker::view().stopping,
        || {
            if record {
                record_prefix_read(length);
            }
        },
    )
}

fn checksum(hash: &Sha256) -> [u8; 65] {
    hex_digest(hash.clone().finalize().into())
}

fn snapshot_matches(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    Identity::of(before).matches(after)
        && before.size == after.size
        && before.modified == after.modified
        && before.changed == after.changed
}

fn stable_prefix(
    handle: &OwnedFd,
    before: fs::Metadata,
    length: i64,
) -> io::Result<(Sha256, fs::Metadata)> {
    let hash = read_prefix(handle, length, true)?;
    let after = fs::metadata(handle.as_raw_fd(), None)?;
    if !snapshot_matches(&before, &after) || after.links != 1 {
        return Err(io::Error::from_raw_os_error(libc::ESTALE));
    }
    Ok((hash, after))
}

fn missing(dir: &OwnedFd, name: &CStr) -> bool {
    fs::metadata(dir.as_raw_fd(), Some(name)).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

const READ_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// Snapshot the current bundle identity under the receiver lock, before file I/O.
pub(in crate::backend) struct FolderPin {
    stage: CString,
    identity: Identity,
}

impl FolderPin {
    pub(in crate::backend) fn current_locked() -> Self {
        let bundle = BundleView::from_native();
        let id = cstr(bundle.id);
        Self {
            stage: if id.is_empty() {
                CString::default()
            } else {
                stage(id)
            },
            identity: bundle.identity,
        }
    }

    fn directory(
        &self,
        pin: &Pin,
        folder: &CStr,
        create: bool,
        existing_home: bool,
    ) -> io::Result<OwnedFd> {
        let home = if existing_home {
            open_existing_home(cstr(pin.storage), cstr(pin.root), pin.device, pin.inode)?
        } else {
            pin.open()?
        };
        open_folder(
            home,
            folder,
            create,
            &self.stage,
            self.identity.device,
            self.identity.inode,
        )
    }
}

struct Location<'a> {
    folder: &'a CStr,
    name: &'a CStr,
    stage: CString,
}

impl Location<'_> {
    fn file(file: &FileView) -> Self {
        let stage = [
            b".orbit-zero-".as_slice(),
            cstr(file.id).to_bytes(),
            b".part",
        ]
        .concat();
        Self {
            folder: cstr(file.folder),
            name: cstr(file.filename),
            stage: CString::new(stage).expect("receiver ID contains no NUL"),
        }
    }
}

struct OpenPartial {
    file: OwnedFd,
    dir: OwnedFd,
    id: CString,
    hash: Sha256,
    hashed: i64,
    stamp: fs::Metadata,
}

impl OpenPartial {
    fn open(
        file: &FileView,
        location: &Location<'_>,
        folder: &FolderPin,
        verified: Option<(Sha256, fs::Metadata)>,
    ) -> io::Result<Self> {
        let dir = folder.directory(&file.pin, location.folder, false, false)?;
        let mut identity = file.identity;
        let disk = open_partial(
            dir.as_raw_fd(),
            &location.stage,
            false,
            file.offset,
            &mut identity,
        )?;
        let stamp = fs::metadata(disk.as_raw_fd(), None)?;
        let (hash, stamp) = match verified {
            Some((hash, checked)) if snapshot_matches(&stamp, &checked) => (hash, stamp),
            _ => stable_prefix(&disk, stamp, file.offset)?,
        };
        Ok(Self {
            file: disk,
            dir,
            id: cstr(file.id).to_owned(),
            hash,
            hashed: file.offset,
            stamp,
        })
    }

    fn validate(
        &mut self,
        file: &FileView,
        location: &Location<'_>,
        folder: &FolderPin,
    ) -> io::Result<()> {
        let metadata = fs::metadata(self.file.as_raw_fd(), None)?;
        let dir = folder.directory(&file.pin, location.folder, false, true)?;
        let live = fs::metadata(dir.as_raw_fd(), None)?;
        let pinned = fs::metadata(self.dir.as_raw_fd(), None)?;
        let named = fs::metadata(self.dir.as_raw_fd(), Some(&location.stage))?;
        if !Identity::of(&pinned).matches(&live)
            || !named.is_file()
            || named.links != 1
            || metadata.links != 1
            || !file.identity.matches(&metadata)
            || !file.identity.matches(&named)
            || metadata.size < file.offset
        {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        if self.hashed != file.offset || !snapshot_matches(&self.stamp, &metadata) {
            (self.hash, self.stamp) = stable_prefix(&self.file, metadata, file.offset)?;
            self.hashed = file.offset;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::backend) struct Disk(Option<OpenPartial>);

#[derive(Default)]
pub(in crate::backend) struct ChunkCost {
    pub(in crate::backend) hash: f64,
    pub(in crate::backend) write: f64,
}

impl Disk {
    pub(in crate::backend) fn close(&mut self) {
        self.0 = None;
    }

    pub(in crate::backend) fn sync(&self) -> io::Result<()> {
        let partial = self.0.as_ref().ok_or(ErrorKind::NotFound)?;
        fs::sync(partial.file.as_raw_fd())
    }

    fn open(
        &mut self,
        file: &FileView,
        location: &Location<'_>,
        folder: &FolderPin,
    ) -> io::Result<&mut OpenPartial> {
        if self
            .0
            .as_ref()
            .is_none_or(|disk| disk.id.as_c_str() != cstr(file.id))
        {
            self.close();
            self.0 = Some(OpenPartial::open(file, location, folder, None)?);
        }
        let disk = self.0.as_mut().expect("opened receiver disk");
        disk.validate(file, location, folder)?;
        Ok(disk)
    }

    fn chunk(
        &mut self,
        file: &mut FileView,
        folder: &FolderPin,
        data: &[u8],
        proof: &CStr,
        cost: &mut ChunkCost,
    ) -> Result<&'static CStr> {
        let at = Instant::now();
        let disk = self
            .open(file, &Location::file(file), folder)
            .map_err(|_| UNSAFE_PARTIAL)?;
        cost.write = at.elapsed().as_secs_f64();

        let at = Instant::now();
        let matches = digest_bytes(data) == proof.to_bytes_with_nul();
        cost.hash = at.elapsed().as_secs_f64();
        if !matches {
            return Err(WRONG_CHUNK);
        }

        let at = Instant::now();
        let stored = write_at(disk.file.as_raw_fd(), file.offset, data);
        cost.write += at.elapsed().as_secs_f64();

        let at = Instant::now();
        stored.map_err(|_| WRITE_FAILED)?;
        disk.hash.update(data);
        disk.stamp = fs::metadata(disk.file.as_raw_fd(), None).map_err(|_| WRITE_FAILED)?;
        file.offset += data.len() as i64;
        disk.hashed = file.offset;
        cost.hash += at.elapsed().as_secs_f64();
        Ok(c"ready")
    }

    pub(in crate::backend) unsafe fn run(
        &mut self,
        work: *mut c_void,
        folder: &FolderPin,
        action: Action,
        data: &[u8],
        proof: &CStr,
    ) -> ChunkCost {
        let mut file = FileView::from_native(work);
        let mut cost = ChunkCost::default();
        let result = if matches!(action, Action::Chunk) {
            self.chunk(&mut file, folder, data, proof, &mut cost)
        } else {
            self.command(&mut file, folder, action, proof)
        };
        match result {
            Ok(state) => {
                file.state = state.as_ptr();
                file.error = c"".as_ptr();
            }
            Err(error) => {
                file.state = c"error".as_ptr();
                file.error = error.as_ptr();
            }
        }
        unsafe { orbit_receive_apply_work(work, &file) };
        cost
    }
}

impl Disk {
    fn command(
        &mut self,
        file: &mut FileView,
        folder: &FolderPin,
        action: Action,
        proof: &CStr,
    ) -> Result<&'static CStr> {
        if !matches!(action, Action::Finish | Action::Resume) {
            self.close();
        }
        if matches!(action, Action::Abandon) {
            // The owner releases the reservation without accessing or removing any files.
            file.partials_retained = true;
            file.recovery_proof = false;
            return Ok(c"cancelled");
        }
        if matches!(action, Action::Cancel) && file.identity.inode == 0 {
            // No file was created. Cancellation needs no access to the destination.
            file.offset = 0;
            return Ok(c"cancelled");
        }

        let location = Location::file(file);
        if !proof.is_empty() && matches!(action, Action::Resume | Action::Cancel) {
            self.close();
            let checked = rebind(file, folder, &location, proof)?;
            if matches!(action, Action::Resume) {
                self.0 = OpenPartial::open(file, &location, folder, Some(checked)).ok();
            }
        }

        let create = matches!(action, Action::Begin);
        let dir = folder
            .directory(&file.pin, location.folder, create, false)
            .map_err(|_| RECONNECT)?;
        if matches!(action, Action::CheckComplete) {
            check_complete(file, &dir, location.name, proof)?;
            return Ok(c"complete");
        }
        if matches!(action, Action::Resume | Action::Finish | Action::Cancel)
            && file.offset == file.size
            && file.identity.inode != 0
            && lower_hex(cstr(file.hash).to_bytes(), 64)
            && let Some(result) = recover_published(
                dir.as_raw_fd(),
                &location.stage,
                location.name,
                cstr(file.hash),
                file.size,
                file.identity,
                permission_failure(),
            )
        {
            return result.map(|()| c"complete");
        }
        if matches!(action, Action::Cancel) {
            remove_partial(file, &dir, &location.stage)?;
            file.offset = 0;
            file.recovery_proof = false;
            return Ok(c"cancelled");
        }

        if create && !missing(&dir, location.name) {
            return Err(DESTINATION_EXISTS);
        }
        let handle = open_partial(
            dir.as_raw_fd(),
            &location.stage,
            create,
            file.offset,
            &mut file.identity,
        )
        .map_err(|_| UNSAFE_PARTIAL)?;
        match action {
            Action::Begin => {
                fs::sync(handle.as_raw_fd())
                    .and_then(|()| fs::sync(dir.as_raw_fd()))
                    .map_err(|_| CREATE_FAILED)?;
                Ok(c"ready")
            }
            Action::Resume => {
                // Rebuild a cold checksum while the public state is still preparing.
                self.open(file, &location, folder)
                    .map_err(|_| UNSAFE_PARTIAL)?;
                Ok(c"ready")
            }
            Action::Finish => {
                self.finish(file, folder, &location, &dir, &handle)?;
                Ok(c"complete")
            }
            _ => unreachable!("receiver action handled above"),
        }
    }

    fn finish(
        &mut self,
        file: &FileView,
        folder: &FolderPin,
        location: &Location<'_>,
        dir: &OwnedFd,
        handle: &OwnedFd,
    ) -> Result<()> {
        let fd = handle.as_raw_fd();
        let meta = fs::metadata(fd, None).map_err(|_| WRONG_FILE)?;
        let disk = self.open(file, location, folder).map_err(|_| WRONG_FILE)?;
        if meta.size != file.size || checksum(&disk.hash) != cstr(file.hash).to_bytes_with_nul() {
            return Err(WRONG_FILE);
        }
        file_access(fd, location.name, permission_failure()).map_err(|_| PUBLISH_NOT_DURABLE)?;
        publish_file(dir.as_raw_fd(), &location.stage, location.name)?;
        fs::sync(dir.as_raw_fd()).map_err(|_| DIRECTORY_NOT_DURABLE)
    }
}

/// A removable drive can acquire new mount identifiers. Rebind only after the
/// computer proves the full durable prefix and both the mount and name recheck.
fn rebind(
    file: &mut FileView,
    folder: &FolderPin,
    location: &Location<'_>,
    proof: &CStr,
) -> Result<(Sha256, fs::Metadata)> {
    if !lower_hex(proof.to_bytes(), 64) || file.offset <= 0 || file.identity.inode == 0 {
        return Err(WRONG_PREFIX);
    }
    let drive = Drive::find(cstr(file.pin.storage))
        .filter(|drive| drive.root.as_c_str() == cstr(file.pin.root))
        .ok_or(RECONNECT_RESUME)?;
    let new_pin = Pin {
        device: drive.device,
        inode: drive.inode,
        ..file.pin
    };
    let verified = (|| {
        let dir = folder
            .directory(&new_pin, location.folder, false, false)
            .ok()?;
        if !missing(&dir, location.name) {
            return None;
        }
        let handle = fs::open_at(dir.as_raw_fd(), &location.stage, READ_FLAGS, 0).ok()?;
        let fd = handle.as_raw_fd();
        let before = fs::metadata(fd, None).ok()?;
        if !before.is_file()
            || before.links != 1
            || before.device != new_pin.device
            || before.size < file.offset
            || before.size > file.size
        {
            return None;
        }
        let hash = read_prefix(&handle, file.offset, false).ok()?;
        let after = fs::metadata(fd, None).ok()?;
        if checksum(&hash) != proof.to_bytes_with_nul()
            || !snapshot_matches(&before, &after)
            || after.links != 1
        {
            return None;
        }
        let live = folder
            .directory(&new_pin, location.folder, false, true)
            .ok()?;
        let named = fs::metadata(live.as_raw_fd(), Some(&location.stage)).ok()?;
        (named.is_file() && named.links == 1 && Identity::of(&after).matches(&named))
            .then_some((hash, after))
    })()
    .ok_or(WRONG_PREFIX)?;
    file.pin = new_pin;
    file.identity = Identity::of(&verified.1);
    Ok(verified)
}

fn check_complete(file: &FileView, dir: &OwnedFd, name: &CStr, proof: &CStr) -> Result<()> {
    let dir = dir.as_raw_fd();
    let exact = |meta: &fs::Metadata| {
        meta.is_file() && file.identity.matches(meta) && meta.size == file.size
    };
    if !fs::metadata(dir, Some(name)).is_ok_and(|meta| exact(&meta)) {
        return Err(COMPLETED_MISSING);
    }
    if proof.is_empty() {
        return Ok(());
    }
    let verified = (|| -> io::Result<bool> {
        let opened = fs::open_at(dir, name, READ_FLAGS, 0)?;
        let fd = opened.as_raw_fd();
        let before = fs::metadata(fd, None)?;
        if !exact(&before) || before.links != 1 {
            return Ok(false);
        }
        let digest = hash_reader(fd, None, before.size, || false, || {})?;
        let after = fs::metadata(fd, None)?;
        let named = fs::metadata(dir, Some(name))?;
        Ok(
            hex_digest(digest.finalize().into()) == proof.to_bytes_with_nul()
                && snapshot_matches(&before, &after)
                && after.links == 1
                && named.is_file()
                && file.identity.matches(&named),
        )
    })();
    if verified.is_ok_and(|matched| matched) {
        Ok(())
    } else {
        Err(COMPLETED_WRONG)
    }
}

fn remove_partial(file: &mut FileView, dir: &OwnedFd, name: &CStr) -> Result<()> {
    let dir = dir.as_raw_fd();
    match open_partial(dir, name, false, 0, &mut file.identity) {
        Ok(_opened) => {
            let meta = fs::metadata(dir, Some(name)).map_err(|_| PARTIAL_CHANGED)?;
            if !meta.is_file() || meta.links != 1 || !file.identity.matches(&meta) {
                return Err(PARTIAL_CHANGED);
            }
            match fs::unlink(dir, name, false) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err(REMOVE_FAILED),
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(PARTIAL_CHANGED),
    }
    fs::sync(dir).map_err(|_| REMOVE_FAILED)
}
