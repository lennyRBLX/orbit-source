use std::{
    ffi::{CStr, CString, c_char},
    os::fd::AsRawFd,
};

use super::super::{
    fs::Metadata,
    json::{self, Json},
};
use super::{
    Drive, Entry, Error, Guards, OP_BUSY, PATH_LIMIT, RECEIVING, Result, absolute, file_type,
    game_folder, locked_text, open_entry, orbit_files_receiving, orbit_files_storage_release,
    path_ok, random_hex,
    worker::{
        DriveView, archive_name, mounted_path, orbit_files_worker_join, orbit_files_worker_spawn,
        orbit_files_worker_take,
    },
};

const INVALID_DESTINATION: &CStr = /* i18n */ c"Choose a folder on the destination drive.";
const VERIFY_FIRST: &CStr = /* i18n */
    c"Verify the game and review its proposed repairs first.";
const VERIFIED_BUSY: &CStr =
    /* i18n */
    c"Unmount this game and wait for active downloads or installations before checking it.";
const REMOVING_ORIGINALS: &CStr = /* i18n */
    c"The copy is already in place. Orbit is removing the originals.";
const PASSWORD_LIMIT: usize = 128;

#[repr(C)]
struct State {
    id: *const c_char,
    action: *const c_char,
    state: *const c_char,
    storage: *const c_char,
    path: *const c_char,
    verification: *const Json,
    stack_size: usize,
    present: bool,
    stopping: bool,
    final_phase: bool,
    from_root: *const c_char,
    to_storage: *const c_char,
    to_root: *const c_char,
    to_path: *const c_char,
    name: *const c_char,
}

#[repr(C)]
struct Preparation {
    id: *const c_char,
    action: *const c_char,
    state: *const c_char,
    name: *const c_char,
    path: *const c_char,
    to_path: *const c_char,
    origin: *const c_char,
    preview: *const c_char,
    from: DriveView,
    to: DriveView,
}

unsafe extern "C" {
    fn orbit_files_admission_lock();
    fn orbit_files_admission_unlock();
    fn orbit_files_admission_state() -> State;
    fn orbit_files_admission_hold(destination: *const c_char, source: *const c_char);
    fn orbit_files_admission_prepare(operation: *const Preparation);
    fn orbit_files_admission_failed(error: *const c_char);
    fn orbit_files_admission_cancel();
    fn orbit_files_admission_password(password: *const c_char);
    fn orbit_files_admission_pause(pause: bool);
}

pub(super) struct Lock(std::marker::PhantomData<*mut ()>);

impl Lock {
    pub(super) fn acquire() -> Self {
        unsafe { orbit_files_admission_lock() };
        Self(std::marker::PhantomData)
    }

    fn state(&self) -> State {
        unsafe { orbit_files_admission_state() }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { orbit_files_admission_unlock() };
    }
}

impl State {
    fn status(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.state) }
    }

    fn ended(&self) -> bool {
        matches!(
            self.status().to_bytes(),
            b"complete" | b"failed" | b"cancelled"
        )
    }

    fn active(&self) -> bool {
        self.present && !self.ended()
    }

    fn preview_matches(&self, source: &Entry<'_>, requested: &CStr) -> bool {
        !self.verification.is_null()
            && self.ended()
            && source.drive.id.as_c_str() == unsafe { CStr::from_ptr(self.storage) }
            && source.path == unsafe { CStr::from_ptr(self.path) }
            && unsafe {
                json::cJSON_IsTrue(json::cJSON_GetObjectItemCaseSensitive(
                    self.verification,
                    c"canRepair".as_ptr(),
                )) != 0
            }
            && requested.count_bytes() == 64
            && unsafe { json::text(self.verification, c"token") } == requested
    }
}

pub(super) fn guard_paths() -> [Option<CString>; 2] {
    let lock = Lock::acquire();
    let state = lock.state();
    if !state.active() {
        return [None, None];
    }
    let source = unsafe {
        absolute(
            CStr::from_ptr(state.from_root),
            CStr::from_ptr(state.path),
            c"",
        )
    };
    let destination = (!unsafe { CStr::from_ptr(state.to_storage) }.is_empty()).then(|| unsafe {
        absolute(
            CStr::from_ptr(state.to_root),
            CStr::from_ptr(state.to_path),
            CStr::from_ptr(state.name),
        )
    });
    [Some(source), destination]
}

fn bounded(bytes: &[u8], limit: usize) -> CString {
    CString::new(&bytes[..bytes.len().min(limit)]).expect("path from C strings")
}

fn hold(destination: &CStr, source: &CStr) {
    unsafe { orbit_files_admission_hold(destination.as_ptr(), source.as_ptr()) };
}

fn is_within(path: &CStr, parent: &CStr) -> bool {
    path == parent
        || path
            .to_bytes()
            .strip_prefix(parent.to_bytes())
            .is_some_and(|suffix| suffix.starts_with(b"/"))
}

fn to_drive<'a>(
    input: *const Json,
    entry: &Entry<'_>,
    source: &CStr,
    moving: bool,
) -> Result<(Drive, &'a CStr)> {
    let path = unsafe { json::text(input, c"toPath") };
    if path.count_bytes() >= PATH_LIMIT {
        return Err((400, INVALID_DESTINATION));
    }
    let drive = Drive::find(unsafe { json::text(input, c"toStorageId") }).ok_or((
        404,
        /* i18n */ c"The destination drive is not connected.",
    ))?;
    if !path_ok(&drive.id, path) {
        return Err((400, INVALID_DESTINATION));
    }
    let directory = bounded(absolute(&drive.root, path, c"").to_bytes(), 1199);
    if is_within(&directory, source) {
        return Err((409, c"A folder can't be copied or moved into itself."));
    }
    if moving && drive.id == entry.drive.id && path == entry.parent.as_c_str() {
        return Err((409, /* i18n */ c"It's already in this folder."));
    }
    drive.open(path).map_err(|_| {
        (
            404,
            /* i18n */ c"The destination folder isn't there anymore.",
        )
    })?;
    let target = bounded(absolute(&directory, c"", entry.leaf).to_bytes(), 1499);
    hold(&target, if moving { source } else { c"" });
    let reason = Guards::collect().locked(&target);
    if !reason.is_empty() {
        return Err((409, locked_text(reason)));
    }
    Ok((drive, path))
}

fn source_guard(
    action: &CStr,
    source: &CStr,
    game: bool,
    reason: &CStr,
) -> std::result::Result<(), Error> {
    let verify = action == c"verify";
    let repair = action == c"repair";
    let guarded = !reason.is_empty();
    if (verify || repair) && !game {
        return Err((
            400,
            /* i18n */ c"Choose an extracted game folder to check.",
        ));
    }
    if (verify || repair) && guarded && reason != c"game" || repair && mounted_path(source) {
        return Err((409, VERIFIED_BUSY));
    }
    let changes = matches!(action.to_bytes(), b"move" | b"delete");
    let reads = matches!(
        action.to_bytes(),
        b"copy" | b"unpack" | b"install" | b"verify" | b"repair"
    );
    if ((changes || action == c"unpack") && guarded)
        || (reads && matches!(reason.to_bytes(), b"busy" | b"download" | b"orbit"))
        || (action == c"install" && reason == c"install")
    {
        return Err((409, locked_text(reason)));
    }
    Ok(())
}

fn origin(path: &CStr, metadata: &Metadata) -> CString {
    let mut identity = path.to_bytes().to_vec();
    identity.extend_from_slice(
        format!(
            "\n{}\n{}\n{}\n{}",
            metadata.device, metadata.inode, metadata.size, metadata.modified.seconds
        )
        .as_bytes(),
    );
    identity.truncate(1399);
    let hash = identity
        .into_iter()
        .fold(1_469_598_103_934_665_603_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(1_099_511_628_211)
        });
    CString::new(format!("files-{hash:016x}")).expect("hex receipt ID")
}

fn operation_id() -> CString {
    let mut random = [0_u8; 17];
    unsafe { random_hex(random.as_mut_ptr().cast(), 8) };
    CString::new([b"files-".as_slice(), &random[..16]].concat()).expect("hex operation ID")
}

fn drive_view(drive: Option<&Drive>) -> DriveView {
    let Some(drive) = drive else {
        return DriveView {
            id: c"".as_ptr(),
            root: c"".as_ptr(),
            device: 0,
            inode: 0,
        };
    };
    DriveView {
        id: drive.id.as_ptr(),
        root: drive.root.as_ptr(),
        device: drive.device,
        inode: drive.inode,
    }
}

fn prepare(
    input: *const Json,
    action: &CStr,
    entry: &Entry<'_>,
    destination: Option<&Drive>,
    to_path: &CStr,
    install: &CStr,
) -> Result<i32> {
    let mut lock = Lock::acquire();
    loop {
        let state = lock.state();
        if state.active() || state.stopping {
            return Err((409, OP_BUSY));
        }
        let previous = orbit_files_worker_take();
        if previous.is_null() {
            break;
        }
        drop(lock);
        unsafe { orbit_files_worker_join(previous) };
        lock = Lock::acquire();
    }

    let state = lock.state();
    let preview = if action == c"repair" {
        let requested = unsafe { json::text(input, c"preview") };
        if !state.preview_matches(entry, requested) {
            return Err((409, VERIFY_FIRST));
        }
        requested
    } else {
        c""
    };
    let id = operation_id();
    let useful_state = if action == c"measure" {
        c"measuring"
    } else {
        c"running"
    };
    let operation = Preparation {
        id: id.as_ptr(),
        action: action.as_ptr(),
        state: useful_state.as_ptr(),
        name: entry.leaf.as_ptr(),
        path: entry.path.as_ptr(),
        to_path: to_path.as_ptr(),
        origin: install.as_ptr(),
        preview: preview.as_ptr(),
        from: drive_view(Some(&entry.drive)),
        to: drive_view(destination),
    };
    unsafe { orbit_files_admission_prepare(&operation) };
    if !orbit_files_worker_spawn(state.stack_size) {
        unsafe {
            orbit_files_admission_failed(
                (/* i18n */c"Orbit couldn't start this. Try again.").as_ptr(),
            );
            if action != c"measure" {
                orbit_files_storage_release();
            }
        }
    }
    Ok(202)
}

pub(super) unsafe fn start(input: *const Json, action: &CStr) -> Result<i32> {
    let entry = unsafe { open_entry(input) }?;
    let folder = entry.info.is_dir();
    let game = folder && game_folder(entry.dir.as_raw_fd(), entry.leaf, entry.drive.device);
    if action != c"measure" && unsafe { orbit_files_receiving() } {
        return Err((409, RECEIVING));
    }
    let source = bounded(
        absolute(&entry.drive.root, entry.path, c"").to_bytes(),
        1199,
    );
    let (destination, to_path) = if matches!(action.to_bytes(), b"copy" | b"move") {
        let (drive, path) = to_drive(input, &entry, &source, action == c"move")?;
        (Some(drive), path)
    } else {
        (None, c"")
    };
    let kind = file_type(entry.leaf);
    match action.to_bytes() {
        b"unpack" if folder || kind != c"archive" => {
            return Err((400, /* i18n */ c"Choose a ZIP, 7z or RAR archive."));
        }
        b"install"
            if if folder {
                !game
            } else {
                kind != c"package" && kind != c"image"
            } =>
        {
            return Err((
                400,
                /* i18n */ c"Choose a PKG file, game image or game folder.",
            ));
        }
        b"measure" if !folder => {
            return Err((400, /* i18n */ c"Choose a folder to measure."));
        }
        b"delete" => hold(c"", &source),
        b"unpack" => {
            let (stem, _) = archive_name(entry.leaf);
            let suffix = entry.leaf.count_bytes() - stem.count_bytes();
            let folder = bounded(
                source.to_bytes(),
                source.count_bytes().saturating_sub(suffix),
            );
            hold(&folder, c"");
        }
        _ => {}
    }
    let reason = Guards::collect().locked(&source);
    source_guard(action, &source, game, reason)?;
    let install = (action == c"install").then(|| origin(&source, &entry.info));
    prepare(
        input,
        action,
        &entry,
        destination.as_ref(),
        to_path,
        install.as_deref().unwrap_or(c""),
    )
}

pub(super) unsafe fn control(input: *const Json, action: &CStr) -> Result<i32> {
    let lock = Lock::acquire();
    let state = lock.state();
    if !state.active() || unsafe { json::text(input, c"id") != CStr::from_ptr(state.id) } {
        return Err((404, /* i18n */ c"This operation has already finished."));
    }
    let operation = unsafe { CStr::from_ptr(state.action) };
    match action.to_bytes() {
        b"cancel" => {
            if operation == c"install" {
                return Err((
                    409,
                    /* i18n */ c"An installation can't be stopped from Orbit.",
                ));
            }
            if state.final_phase {
                return Err((409, REMOVING_ORIGINALS));
            }
            unsafe { orbit_files_admission_cancel() };
        }
        b"password" => {
            if state.status() != c"password" {
                return Err((
                    409,
                    /* i18n */ c"This archive isn't waiting for a password.",
                ));
            }
            let password = unsafe { json::text(input, c"password") };
            if password.is_empty() || password.count_bytes() > PASSWORD_LIMIT {
                return Err((400, /* i18n */ c"Enter the archive's password."));
            }
            unsafe { orbit_files_admission_password(password.as_ptr()) };
        }
        _ => {
            if !matches!(operation.to_bytes(), b"copy" | b"move") {
                return Err((409, /* i18n */ c"Only copies and moves can be paused."));
            }
            if state.final_phase {
                return Err((409, REMOVING_ORIGINALS));
            }
            unsafe { orbit_files_admission_pause(action == c"pause") };
        }
    }
    Ok(200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_operation_receipt_identity_keeps_legacy_hash_and_path_boundary() {
        let stamp = Metadata {
            device: 7,
            inode: 9,
            size: 4096,
            modified: super::super::super::fs::Timestamp {
                seconds: 17,
                nanos: 300,
            },
            ..Metadata::default()
        };
        assert_eq!(
            origin(c"/drive/homebrew/Game.pkg", &stamp).as_c_str(),
            c"files-de617b1fb5515fd6"
        );
        assert!(is_within(c"/drive/Folder/child", c"/drive/Folder"));
        assert!(!is_within(c"/drive/Folder (2)/child", c"/drive/Folder"));
    }
}
