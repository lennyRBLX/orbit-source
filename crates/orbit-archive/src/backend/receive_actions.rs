//! File and bundle requests while the receiver mutex pins the current transfer.
use std::ffi::{CStr, CString, c_int};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::ptr;

use super::{
    BundleView, FileView, Identity, NativeLock, Pin, cstr, orbit_receive_install_bundle,
    orbit_receive_install_file, orbit_receive_set_reservation_locked, orbit_receive_touch,
    orbit_receive_update_file_locked, publish_reservation, receive_worker, release,
    reservation_path, reserve_file_locked,
};
use crate::backend::{
    extract::{leaf_ok, remove_tree},
    fs,
    http_response::Request,
    json::{self, integer},
    queue_storage::{pending_for_locked, storage_path_downloading_locked},
    receive_disk::{open_folder, prepare_bundle},
    receive_journal::{MAX_BYTES, MAX_FILES, folder_ok, name_ok},
    receive_worker::Action,
    release::{Release, text},
    state_lock::OrbitLock,
    storage::{Drive, open_drive_path},
    text::lower_hex,
};

type Error = (c_int, &'static CStr);
type Result<T> = std::result::Result<T, Error>;

const NOT_READY: &CStr = /* i18n */
    c"The local receiver could not start. Check console storage.";
const ID_INVALID: &CStr = /* i18n */ c"Invalid transfer ID.";
const BUNDLE_ID_INVALID: &CStr = /* i18n */ c"Invalid folder transfer ID.";
const BUSY: &CStr = /* i18n */ c"Wait for the current disk operation.";
const NAME_INVALID: &CStr = /* i18n */ c"Invalid filename or size.";
const FOLDER_INVALID: &CStr = /* i18n */ c"Invalid folder name or size.";
const INCOMPLETE: &CStr = /* i18n */ c"The file is incomplete or its checksum is missing.";
const FILE_FIRST: &CStr = /* i18n */ c"Finish or cancel the existing local transfer first.";
const FOLDER_FIRST: &CStr = /* i18n */
    c"Finish or cancel the folder transfer in progress first.";
const EXISTING_BUNDLE: &CStr = /* i18n */
    c"Finish or cancel the existing folder transfer first.";
const OPEN_FIRST: &CStr = /* i18n */ c"Open this folder transfer before sending its files.";
const FILE_IDENTITY: &CStr = /* i18n */ c"Transfer identity does not match.";
const BUNDLE_IDENTITY: &CStr = /* i18n */ c"Folder transfer identity does not match.";
const FOREIGN_FILE: &CStr = /* i18n */ c"This is not your active transfer.";
const FOREIGN_BUNDLE: &CStr = /* i18n */ c"This is not your folder transfer.";
const VERIFY_FIRST: &CStr = /* i18n */
    c"Verify the saved PS5 partial before continuing this transfer.";
const READ_OFFSET: &CStr = /* i18n */
    c"Read the current durable offset before verifying the partial file.";
const FILE_CANCELLED: &CStr = /* i18n */ c"This transfer has been cancelled.";
const BUNDLE_CANCELLED: &CStr = /* i18n */ c"This folder transfer has been cancelled.";
const CONFIRM: &CStr = /* i18n */
    c"Confirm stopping this transfer and keeping its remaining files.";
const UNKNOWN: &CStr = /* i18n */ c"Unknown receiver operation.";
const UNKNOWN_BUNDLE: &CStr = /* i18n */ c"Unknown folder operation.";
const OCCUPIED: &CStr = /* i18n */
    c"Another file operation is running. Wait for it to finish, or cancel it.";
const DOWNLOADING: &CStr = /* i18n */ c"A download or transfer is using this.";
const DRIVE_MISSING: &CStr = /* i18n */ c"Selected storage is unavailable.";
const NO_SPACE: &CStr = /* i18n */ c"Not enough free space after queued downloads.";
const COMPLETED_MISSING: &CStr = /* i18n */ c"The completed PS5 folder is missing or changed. Keep the computer copy and restart the PS5 transfer after checking the destination.";
const TARGET_EXISTS: &CStr =
    c"A file or folder with this name already exists on the drive. Orbit will not overwrite it.";
const CREATE_FAILED: &CStr = /* i18n */ c"Could not create the folder on the drive.";
const SAVE_FAILED: &CStr = /* i18n */
    c"Could not save the folder transfer. Check console storage.";
const SAVE_PUBLISHED: &CStr = /* i18n */
    c"The folder is in place, but its status could not be saved. Commit again.";
const FINISH_FILE: &CStr = /* i18n */ c"Finish sending the current file first.";
const EXPECT_TOTAL: &CStr = /* i18n */ c"Expected the folder's file count and size.";
const MISSING_FILES: &CStr = /* i18n */
    c"The PS5 has not received every file in this folder. Resume to send the rest.";
const RECONNECT: &CStr = /* i18n */ c"Reconnect the original destination drive.";
const RECONNECT_CANCEL: &CStr = /* i18n */
    c"Reconnect the original destination drive before removing the partial folder.";
const PARTIAL_CHANGED: &CStr = /* i18n */
    c"The partial folder changed. It was kept for you to check.";
const PUBLISH_FAILED: &CStr = /* i18n */ c"Could not move the folder into place.";
const ALREADY_COMPLETE: &CStr = /* i18n */ c"This folder is already on the PS5.";
const CANCEL_FILE: &CStr = /* i18n */ c"Cancel the file being sent first.";
const REMOVE_FAILED: &CStr = /* i18n */ c"Could not remove the partial folder.";

const FREE_MARGIN: u64 = 16 * 1024 * 1024;

unsafe extern "C" {
    fn orbit_receive_storage_occupied_locked() -> bool;
    fn orbit_receive_bundle_finished_locked();
}

fn admission(id: &CStr, invalid: &'static CStr) -> Result<()> {
    let runtime = receive_worker::view();
    if !runtime.started || runtime.stopping {
        return Err((503, NOT_READY));
    }
    if !lower_hex(id.to_bytes(), 32) {
        return Err((400, invalid));
    }
    if runtime.working {
        return Err((409, BUSY));
    }
    Ok(())
}

fn joined(segments: &[&[u8]]) -> CString {
    CString::new(segments.concat()).expect("receiver path from C strings")
}

pub(super) fn stage(id: &CStr) -> CString {
    joined(&[b".orbit-bundle-", id.to_bytes()])
}

fn folder_path(id: &CStr, suffix: &CStr) -> Option<CString> {
    if id.is_empty() {
        return suffix.is_empty().then(CString::default);
    }
    if !lower_hex(id.to_bytes(), 32) || suffix.count_bytes() >= 512 {
        return None;
    }
    let folder = if suffix.is_empty() {
        stage(id)
    } else {
        joined(&[stage(id).as_bytes(), b"/", suffix.to_bytes()])
    };
    folder_ok(&folder).then_some(folder)
}

fn occupied() -> bool {
    unsafe { orbit_receive_storage_occupied_locked() }
}

fn conflicting(path: &CStr) -> bool {
    unsafe { storage_path_downloading_locked(path.as_ptr()) }
}

fn space(drive: &Drive, bytes: i64) -> Result<()> {
    let pending = pending_for_locked(&drive.id, &drive.root, drive.device, drive.inode);
    if pending > drive.free || bytes as u64 + FREE_MARGIN > drive.free - pending {
        return Err((409, NO_SPACE));
    }
    Ok(())
}

impl Pin {
    fn selected(drive: &Drive, content: &Release) -> Self {
        Self {
            storage: drive.id.as_ptr(),
            root: drive.root.as_ptr(),
            content,
            device: drive.device,
            inode: drive.inode,
        }
    }

    fn same_drive(&self, drive: &Drive) -> bool {
        cstr(self.root) == drive.root.as_c_str()
            && self.device == drive.device
            && self.inode == drive.inode
    }

    pub(super) fn open(&self) -> std::io::Result<OwnedFd> {
        open_drive_path(
            cstr(self.storage),
            cstr(self.root),
            self.device,
            self.inode,
            c"homebrew",
        )
    }
}

fn begin(request: &Request, owner: &CStr, id: &CStr, file: &FileView) -> Result<Option<Action>> {
    let (name, sid, group, directory) = (
        request.text(c"filename"),
        request.text(c"storageId"),
        request.text(c"bundle"),
        request.text(c"directory"),
    );
    let in_bundle = !group.is_empty();
    let invalid = (400, NAME_INVALID);
    let content = release(request).map_err(|()| invalid)?;
    let folder = folder_path(group, directory).ok_or(invalid)?;
    if !(if in_bundle {
        leaf_ok(name)
    } else {
        name_ok(name)
    }) {
        return Err(invalid);
    }
    let size = integer(request.field(c"size"), i64::from(!in_bundle), MAX_BYTES).ok_or(invalid)?;
    let bundle = BundleView::from_native();
    if in_bundle {
        if !bundle.open
            || cstr(bundle.id) != group
            || cstr(bundle.owner) != owner
            || cstr(bundle.pin.storage) != sid
        {
            return Err((409, OPEN_FIRST));
        }
    } else if bundle.open {
        return Err((409, FOLDER_FIRST));
    }
    if cstr(file.id) == id {
        let current = unsafe { &*file.pin.content };
        if cstr(file.owner) != owner
            || cstr(file.filename) != name
            || cstr(file.pin.storage) != sid
            || file.size != size
            || cstr(file.folder) != folder.as_c_str()
            || text(&current.addon_id) != text(&content.addon_id)
            || text(&current.content_id) != text(&content.content_id)
        {
            return Err((409, FILE_IDENTITY));
        }
        if cstr(file.state) == c"complete" {
            phase(c"preparing", None);
            return Ok(Some(Action::CheckComplete));
        }
        return Ok(None);
    }
    if file.recovery_proof {
        return Err((409, VERIFY_FIRST));
    }
    if file.active {
        return Err((409, FILE_FIRST));
    }
    let drive = Drive::find(sid);
    let _queue = OrbitLock::acquire();
    if occupied() {
        return Err((409, OCCUPIED));
    }
    let drive = drive.ok_or((409, DRIVE_MISSING))?;
    let target = reservation_path(&drive.root, &folder, name);
    if conflicting(&target) {
        return Err((409, DOWNLOADING));
    }
    if in_bundle && !bundle.pin.same_drive(&drive) {
        return Err((409, DRIVE_MISSING));
    }
    space(&drive, size)?;
    let new = FileView {
        pin: Pin::selected(&drive, &content),
        id: id.as_ptr(),
        owner: owner.as_ptr(),
        state: c"preparing".as_ptr(),
        error: c"".as_ptr(),
        hash: c"".as_ptr(),
        folder: folder.as_ptr(),
        filename: name.as_ptr(),
        offset: 0,
        size,
        identity: Identity {
            device: 0,
            inode: 0,
        },
        active: true,
        partials_retained: false,
        recovery_proof: false,
    };
    unsafe { orbit_receive_install_file(&new) };
    reserve_file_locked(&new, &bundle, false);
    receive_worker::set_accepted(0);
    Ok(Some(Action::Begin))
}

fn phase(state: &CStr, hash: Option<&CStr>) {
    unsafe {
        orbit_receive_update_file_locked(state.as_ptr(), hash.map_or(ptr::null(), CStr::as_ptr))
    };
}

fn confirmed(request: &Request) -> bool {
    unsafe { json::cJSON_IsTrue(request.field(c"confirmed")) != 0 }
}

fn file_action(
    path: &[u8],
    request: &Request,
    owner: &CStr,
    id: &CStr,
    file: &FileView,
) -> Result<Option<Action>> {
    if cstr(file.id) != id || cstr(file.owner) != owner {
        return Err((409, FOREIGN_FILE));
    }
    let prefix = request.field(c"prefixBytes");
    let prefix_hash = request.text(c"prefixSha256");
    let proof_ok =
        lower_hex(prefix_hash.to_bytes(), 64) && integer(prefix, 0, MAX_BYTES) == Some(file.offset);
    if file.recovery_proof && (path == b"/finish" || path == b"/resume" && !proof_ok) {
        return Err((409, VERIFY_FIRST));
    }
    if matches!(path, b"/resume" | b"/cancel")
        && !(prefix.is_null() && request.field(c"prefixSha256").is_null())
        && (!proof_ok || file.offset <= 0)
    {
        return Err((409, READ_OFFSET));
    }

    let action = match path {
        b"/abandon" => {
            if !confirmed(request) {
                return Err((400, CONFIRM));
            }
            if !file.active {
                return Ok(None);
            }
            phase(c"cancelling", None);
            Action::Abandon
        }
        b"/cancel" if !file.active => return Ok(None),
        b"/cancel" => {
            phase(c"cancelling", None);
            Action::Cancel
        }
        b"/resume" | b"/finish" if cstr(file.state) == c"complete" => {
            phase(c"preparing", None);
            Action::CheckComplete
        }
        b"/resume" | b"/finish" if !file.active => return Err((409, FILE_CANCELLED)),
        b"/resume" => {
            phase(c"preparing", None);
            Action::Resume
        }
        b"/finish" => {
            let hash = request.text(c"sha256");
            if file.offset != file.size || !lower_hex(hash.to_bytes(), 64) {
                return Err((409, INCOMPLETE));
            }
            phase(c"verifying", Some(hash));
            Action::Finish
        }
        _ => return Err((400, UNKNOWN)),
    };
    Ok(Some(action))
}

pub(in crate::backend) fn command(path: &[u8], request: &Request, owner: &CStr) -> Result<c_int> {
    let _lock = NativeLock::acquire();
    let id = request.text(c"id");
    admission(id, ID_INVALID)?;
    let file = FileView::from_native(ptr::null());
    let action = if path.is_empty() {
        begin(request, owner, id, &file)?
    } else {
        file_action(path, request, owner, id, &file)?
    };
    if let Some(action) = action {
        orbit_receive_touch();
        receive_worker::schedule(action, request.text(c"prefixSha256"));
        Ok(202)
    } else {
        Ok(200)
    }
}

fn is_pinned(meta: &fs::Metadata, identity: Identity) -> bool {
    meta.is_dir() && meta.device == identity.device && meta.inode == identity.inode
}

fn completed(bundle: &BundleView) -> Result<()> {
    let result = bundle
        .pin
        .open()
        .and_then(|dir| fs::metadata(dir.as_raw_fd(), Some(cstr(bundle.name))));
    if result.is_ok_and(|m| is_pinned(&m, bundle.identity)) {
        Ok(())
    } else {
        Err((409, COMPLETED_MISSING))
    }
}

fn missing(dir: RawFd, name: &CStr) -> bool {
    fs::metadata(dir, Some(name)).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn open_bundle(
    request: &Request,
    owner: &CStr,
    id: &CStr,
    file: &FileView,
    bundle: &BundleView,
) -> Result<()> {
    let (name, sid) = (request.text(c"name"), request.text(c"storageId"));
    let invalid = (400, FOLDER_INVALID);
    let content = release(request).map_err(|()| invalid)?;
    if !leaf_ok(name) || name.count_bytes() >= 256 {
        return Err(invalid);
    }
    let total = integer(request.field(c"totalBytes"), 0, MAX_BYTES).ok_or(invalid)?;
    if cstr(bundle.id) == id {
        let source = unsafe { &*bundle.pin.content };
        if cstr(bundle.owner) != owner
            || cstr(bundle.name) != name
            || cstr(bundle.pin.storage) != sid
            || bundle.total != total
            || text(&source.addon_id) != text(&content.addon_id)
        {
            return Err((409, BUNDLE_IDENTITY));
        }
        return if bundle.open {
            Ok(())
        } else if cstr(bundle.state) == c"complete" {
            completed(bundle)
        } else {
            Err((409, BUNDLE_CANCELLED))
        };
    }
    if bundle.open || file.active {
        return Err((
            409,
            if bundle.open {
                EXISTING_BUNDLE
            } else {
                FILE_FIRST
            },
        ));
    }
    let drive = Drive::find(sid);
    let drive = {
        let _queue = OrbitLock::acquire();
        if occupied() {
            return Err((409, OCCUPIED));
        }
        let drive = drive.ok_or((409, DRIVE_MISSING))?;
        let target = reservation_path(&drive.root, c"", name);
        if conflicting(&target) {
            return Err((409, DOWNLOADING));
        }
        space(&drive, total)?;
        // Reserve the destination until this request finishes opening the bundle.
        unsafe {
            orbit_receive_set_reservation_locked(
                true,
                drive.device,
                total as u64,
                target.as_ptr(),
                false,
            )
        };
        drive
    };
    let pin = Pin::selected(&drive, &content);
    let home = pin.open().map_err(|_| (409, DRIVE_MISSING))?;
    let dir = home.as_raw_fd();
    if !missing(dir, name) {
        return Err((409, TARGET_EXISTS));
    }
    let folder = stage(id);
    let metadata = fs::mkdir(dir, &folder)
        .and_then(|()| fs::metadata(dir, Some(&folder)))
        .and_then(|meta| fs::sync(dir).map(|()| meta))
        .map_err(|_| (409, CREATE_FAILED))?;
    let view = BundleView {
        pin,
        id: id.as_ptr(),
        owner: owner.as_ptr(),
        state: c"open".as_ptr(),
        name: name.as_ptr(),
        last: c"".as_ptr(),
        files: 0,
        bytes: 0,
        total,
        identity: Identity {
            device: metadata.device,
            inode: metadata.inode,
        },
        open: true,
    };
    if view.save() != 0 {
        let _ = fs::unlink(dir, &folder, true);
        return Err((503, SAVE_FAILED));
    }
    unsafe { orbit_receive_install_bundle(&view) };
    Ok(())
}

fn commit_bundle(request: &Request, file: &FileView, bundle: &mut BundleView) -> Result<()> {
    if cstr(bundle.state) == c"complete" {
        return completed(bundle);
    }
    if !bundle.open {
        return Err((409, BUNDLE_CANCELLED));
    }
    if file.active {
        return Err((409, FINISH_FILE));
    }
    let files = integer(request.field(c"files"), 0, MAX_FILES).ok_or((400, EXPECT_TOTAL))?;
    let bytes = integer(request.field(c"totalBytes"), 0, MAX_BYTES).ok_or((400, EXPECT_TOTAL))?;
    if files != bundle.files || bytes != bundle.bytes || bytes != bundle.total {
        return Err((409, MISSING_FILES));
    }

    let home = bundle.pin.open().map_err(|_| (409, RECONNECT))?;
    let dir = home.as_raw_fd();
    let folder = stage(cstr(bundle.id));
    let name = cstr(bundle.name);
    let staged = fs::metadata(dir, Some(&folder));
    let published = fs::metadata(dir, Some(name));
    let moved = staged
        .as_ref()
        .is_err_and(|e| e.kind() == ErrorKind::NotFound)
        && published
            .as_ref()
            .is_ok_and(|meta| is_pinned(meta, bundle.identity));
    if !moved {
        if !staged.is_ok_and(|meta| is_pinned(&meta, bundle.identity)) {
            return Err((409, PARTIAL_CHANGED));
        }
        if !published.is_err_and(|e| e.kind() == ErrorKind::NotFound) {
            return Err((409, TARGET_EXISTS));
        }
    }
    let checked = if moved { name } else { &folder };
    prepare_bundle(
        dir,
        checked,
        bundle.identity,
        bundle.files,
        bundle.bytes,
        super::io::permission_failure(),
    )
    .map_err(|_| (409, SAVE_FAILED))?;
    if !moved {
        fs::publish_directory(dir, &folder, dir, name)
            .and_then(|()| fs::sync(dir))
            .map_err(|_| (409, PUBLISH_FAILED))?;
    }
    bundle.state = c"complete".as_ptr();
    if bundle.save() != 0 {
        return Err((503, SAVE_PUBLISHED));
    }
    unsafe {
        orbit_receive_install_bundle(bundle);
        orbit_receive_bundle_finished_locked();
    }
    Ok(())
}

fn cancel_bundle(file: &FileView, bundle: &mut BundleView) -> Result<()> {
    match cstr(bundle.state).to_bytes() {
        b"cancelled" | b"abandoned" => return Ok(()),
        b"complete" => return Err((409, ALREADY_COMPLETE)),
        _ => {}
    }
    if file.active && file.in_bundle(bundle) {
        return Err((409, CANCEL_FILE));
    }
    let dir = bundle.pin.open().map_err(|_| (409, RECONNECT_CANCEL))?;
    let dir = dir.as_raw_fd();
    let folder = stage(cstr(bundle.id));
    match fs::metadata(dir, Some(&folder)) {
        Ok(meta) if is_pinned(&meta, bundle.identity) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        _ => return Err((409, PARTIAL_CHANGED)),
    }
    remove_tree(dir, &folder, 0).map_err(|_| (409, REMOVE_FAILED))?;
    let _ = fs::sync(dir);
    bundle.state = c"cancelled".as_ptr();
    unsafe { orbit_receive_install_bundle(bundle) };
    // Native state now reflects the removed folder even if the journal disk is unavailable.
    if bundle.save() != 0 {
        return Err((503, SAVE_FAILED));
    }
    Ok(())
}

fn mkdir(request: &Request, bundle: &BundleView) -> Result<()> {
    if cstr(bundle.state) == c"complete" {
        return Ok(());
    }
    let suffix = request.text(c"directory");
    if !bundle.open || suffix.is_empty() {
        return Err((400, FOLDER_INVALID));
    }
    let folder = folder_path(cstr(bundle.id), suffix).ok_or((400, FOLDER_INVALID))?;
    let root = bundle.pin.open().map_err(|_| (409, CREATE_FAILED))?;
    let dir = open_folder(
        root,
        &folder,
        true,
        &stage(cstr(bundle.id)),
        bundle.identity.device,
        bundle.identity.inode,
    )
    .map_err(|_| (409, CREATE_FAILED))?;
    fs::sync(dir.as_raw_fd()).map_err(|_| (503, SAVE_FAILED))
}

fn bundle_action(request: &Request, owner: &CStr) -> Result<()> {
    let id = request.text(c"bundle");
    admission(id, BUNDLE_ID_INVALID)?;
    let action = request.text(c"action").to_bytes();
    let file = FileView::from_native(ptr::null());
    if file.recovery_proof && !matches!(action, b"cancel" | b"abandon") {
        return Err((409, VERIFY_FIRST));
    }
    let mut bundle = BundleView::from_native();
    if action == b"open" {
        return open_bundle(request, owner, id, &file, &bundle);
    }
    if cstr(bundle.id) != id || cstr(bundle.owner) != owner {
        return Err((409, FOREIGN_BUNDLE));
    }
    match action {
        b"commit" => commit_bundle(request, &file, &mut bundle),
        b"mkdir" => mkdir(request, &bundle),
        b"cancel" => cancel_bundle(&file, &mut bundle),
        b"abandon" if !confirmed(request) => Err((400, CONFIRM)),
        b"abandon" => {
            if bundle.open && !bundle.abandon() {
                return Err((503, SAVE_FAILED));
            }
            Ok(())
        }
        _ => Err((400, UNKNOWN_BUNDLE)),
    }
}

pub(in crate::backend) fn bundle(request: &Request, owner: &CStr) -> Result<c_int> {
    let _lock = NativeLock::acquire();
    let result = bundle_action(request, owner);
    if result.is_ok() {
        orbit_receive_touch();
    }
    publish_reservation();
    result.map(|()| 200)
}
