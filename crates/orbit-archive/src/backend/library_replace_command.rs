use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr::{self, NonNull},
};

use crate::pspkg::compare_versions;

use super::{
    extract::copy_text,
    json::Json,
    library_command::Hold,
    library_projection::{Row, add_text, normalize_inventory, normalize_job},
    library_storage_job::ShadowMount,
    library_view::LibraryLock,
    queue::contains_path,
    release::{Release, set, text},
    state_lock::OrbitLock,
};

#[repr(C)]
struct Plan {
    phase: [c_char; 16],
    path: [c_char; 1024],
    parent: [c_char; 1024],
    parent_identity: [c_char; 64],
    from: [c_char; 32],
    target: [c_char; 32],
    edition: [c_char; 128],
    native: bool,
}

impl Plan {
    fn empty() -> Self {
        // The C queue receipt contains zero-valid character arrays and a bool.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
struct NativePin {
    _opaque: [u8; 0],
}

#[repr(C)]
struct NativeDrive {
    _opaque: [u8; 0],
}

struct Pin(NonNull<NativePin>);
struct Drive(NonNull<NativeDrive>);

impl Drop for Pin {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr().cast()) };
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr().cast()) };
    }
}

struct Source {
    row: Row,
    plan: Plan,
    pin: Option<Pin>,
    finger: [c_char; 160],
}

unsafe extern "C" {
    fn orbit_library_replacement_state_path() -> *const c_char;
    fn orbit_library_replacement_identity(path: *const c_char, out: *mut c_char) -> bool;
    fn orbit_library_replacement_pin(path: *const c_char) -> *mut NativePin;
    fn orbit_library_replacement_pin_ids(pin: *const NativePin, device: *mut u64, inode: *mut u64);
    fn orbit_library_replacement_drive(id: *const c_char) -> *mut NativeDrive;
    fn orbit_library_replacement_install_drive() -> *const c_char;
    fn orbit_library_replacement_same_device(a: *const NativeDrive, b: *const NativeDrive) -> bool;
    fn orbit_library_replacement_viking(release: *mut Release, missing: *mut bool) -> bool;
    fn orbit_library_replacement_resolve(
        release: *mut Release,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_library_replacement_verify(
        release: *mut Release,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_library_replacement_hold_source_locked(path: *const c_char);
    fn orbit_library_replacement_result_locked() -> *mut Json;
    fn library_source_unchanged(path: *const c_char, pin: *const c_void) -> bool;
    fn library_remove_copy(
        path: *const c_char,
        pin: *const c_void,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_library_safe_path(path: *const c_char) -> bool;
    fn files_game_source_allowed(path: *const c_char) -> bool;
    fn orbit_library_source_shared(
        selected: *const Json,
        games: *const Json,
        unique_title: bool,
        pinned: bool,
        device: u64,
        inode: u64,
    ) -> bool;
    fn orbit_library_pin_parent(
        path: *const c_char,
        native: bool,
        parent: *mut c_char,
        parent_cap: usize,
        identity: *mut c_char,
        identity_cap: usize,
    ) -> bool;
    fn release_find_into_locked(id: *const c_char, release: *mut Release) -> *const Release;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn remote_link_missing_locked(release: *const c_void) -> bool;
    fn library_catalog_version_locked(
        game: *const Json,
        release: *const Release,
        known: bool,
        version: *mut c_char,
    ) -> bool;
    fn library_build_version(
        game: *const Json,
        release: *const Release,
        version: *mut c_char,
    ) -> bool;
    fn provider_supported(release: *const c_void) -> bool;
    fn packages_path_busy(path: *const c_char) -> bool;
    fn space_busy() -> bool;
    fn job_space_fits_locked(drive: *const c_void, size: u64) -> bool;
    fn storage_path_downloading_locked(path: *const c_char) -> bool;
    fn job_create_replacement_locked(
        release: *const Release,
        drive: *const NativeDrive,
        plan: *const Plan,
        preview: bool,
        error: *mut c_char,
        cap: usize,
        job: *mut *mut c_void,
    ) -> c_int;
    fn orbit_library_manual_source(
        port: c_int,
        route: *const c_char,
        path: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> bool;
    fn orbit_library_follow_scan();
}

type Buffer = [c_char; 256];
type Outcome = Result<(), &'static CStr>;
const STALE: &CStr = /* i18n */ c"This game's source changed. Select it again.";
const UNMANAGED: &CStr = /* i18n */ c"This source is missing or does not support that action.";
const REMOVED: &CStr = /* i18n */
    c"The source no longer has this file. Choose another download option if there is one.";

fn select_source(caps: Row, rows: Row, input: Row) -> Result<Source, &'static CStr> {
    let row = rows
        .rows()
        .find(|row| row.text(c"sourceKey") == input.text(c"sourceKey"))
        .filter(|row| {
            row.text(c"titleId") == input.text(c"titleId")
                && row.text(c"titleId") != c"PPSA99177"
                && row.flag(c"onDrive") == Some(true)
                && row.text(c"version") == input.text(c"from")
        })
        .ok_or(STALE)?;
    let path = row.text(c"path");
    let mut plan = Plan::empty();
    if !unsafe { orbit_library_safe_path(path.as_ptr()) }
        || path.to_bytes().len() >= plan.path.len()
        || row.text(c"edition").to_bytes().len() >= plan.edition.len()
    {
        return Err(c"");
    }
    plan.native = super::library_installed::native_app_path(path, row.text(c"titleId"))
        && row.text(c"format") == c"PKG";
    let pin = if plan.native {
        None
    } else {
        let state_dir =
            unsafe { CStr::from_ptr(orbit_library_replacement_state_path()) }.to_bytes();
        if contains_path(path.to_bytes(), state_dir) || contains_path(state_dir, path.to_bytes()) {
            return Err(c"");
        }
        if !caps.has(c"delete_game_source")
            || !caps.has(c"storage_job_status")
            || row.flag(c"canManageSource") != Some(true)
            || row.flag(c"managed") != Some(true)
            || !unsafe { files_game_source_allowed(path.as_ptr()) }
        {
            return Err(UNMANAGED);
        }
        let pin = NonNull::new(unsafe { orbit_library_replacement_pin(path.as_ptr()) })
            .ok_or(UNMANAGED)?;
        Some(Pin(pin))
    };
    let (mut device, mut inode) = (0, 0);
    if let Some(pin) = &pin {
        unsafe { orbit_library_replacement_pin_ids(pin.0.as_ptr(), &mut device, &mut inode) };
    }
    if unsafe {
        orbit_library_source_shared(row.0, rows.0, plan.native, pin.is_some(), device, inode)
    } {
        return Err(/* i18n */ c"Another Library game uses this source.");
    }
    if row.flag(c"mounted") == Some(true) {
        return Err(
            /* i18n */ c"Unmount this game before replacing its source.",
        );
    }
    set(&mut plan.path, path.to_bytes());
    set(&mut plan.phase, b"removal");
    set(&mut plan.from, row.text(c"version").to_bytes());
    set(&mut plan.edition, row.text(c"edition").to_bytes());
    let mut finger = [0; 160];
    if !unsafe {
        orbit_library_pin_parent(
            path.as_ptr(),
            plan.native,
            plan.parent.as_mut_ptr(),
            plan.parent.len(),
            plan.parent_identity.as_mut_ptr(),
            plan.parent_identity.len(),
        ) && orbit_library_replacement_identity(path.as_ptr(), finger.as_mut_ptr())
    } {
        return Err(c"");
    }
    Ok(Source {
        row,
        plan,
        pin,
        finger,
    })
}

fn live_build(source: &mut Source, input: Row) -> Result<Release, &'static CStr> {
    let _lock = OrbitLock::acquire();
    let mut selected = Release::empty();
    let release = unsafe {
        release_find_into_locked(input.text(c"releaseId").as_ptr(), &mut selected).as_ref()
    };
    release
        .copied()
        .filter(|release| unsafe {
            let pointer = ptr::from_ref(release).cast();
            source_enabled_locked(pointer)
                && !remote_link_missing_locked(pointer)
                && library_catalog_version_locked(
                    source.row.0,
                    release,
                    false,
                    source.plan.target.as_mut_ptr(),
                )
                && text(&source.plan.target) == input.text(c"target")
        })
        .ok_or(
            /* i18n */ c"Choose a complete build for this game's edition.",
        )
}

fn verifies_build(source: &Source, release: &mut Release, error: &mut Buffer) -> Outcome {
    let format = release.format;
    if text(&release.source) == c"vikingfile"
        && !unsafe { provider_supported(ptr::from_ref(release).cast()) }
    {
        let mut missing = false;
        if !unsafe { orbit_library_replacement_viking(release, &mut missing) } {
            const WRONG_FILE: &CStr = /* i18n */ c"The provider did not return the expected file. Nothing was added to Downloads.";
            return Err(if missing { REMOVED } else { WRONG_FILE });
        }
    }
    if release.pending() {
        if unsafe { orbit_library_replacement_resolve(release, error.as_mut_ptr(), error.len()) }
            != 0
        {
            return Err(c"");
        }
    } else {
        let mut probe = *release;
        if unsafe { orbit_library_replacement_verify(&mut probe, error.as_mut_ptr(), error.len()) }
            != 0
        {
            return Err(c"");
        }
        if release.size == 0 {
            release.size = probe.size;
        }
    }
    let mut identified = *release;
    identified.remote_filename_synthetic = false;
    set(
        &mut identified.remote_filename,
        text(&release.filename).to_bytes(),
    );
    let mut version = [0; 32];
    if release.filename[0] == 0
        || !unsafe { library_build_version(source.row.0, &identified, version.as_mut_ptr()) }
        || text(&release.format) != text(&format)
        || !compare_versions(
            text(&version).to_bytes(),
            text(&source.plan.target).to_bytes(),
        )
        .is_eq()
    {
        return Err(
            /* i18n */ c"The mirror did not return the selected file.",
        );
    }
    Ok(())
}

fn duplicate_title(rows: Row, selected: Row, id: &CStr) -> bool {
    rows.rows()
        .any(|row| row.0 != selected.0 && row.text(c"titleId") == id)
}

fn require_unchanged(
    port: ShadowMount,
    caps: Row,
    input: Row,
    source: &Source,
    pkg: bool,
    release: &Release,
    error: &mut Buffer,
) -> Outcome {
    let rows = port
        .request(c"games", c"{\"include_size\":false}", error)
        .and_then(|reply| normalize_inventory(reply.row(), error.as_mut_ptr(), error.len()))
        .ok_or(c"")?;
    super::library_installed::add_installed_packages(rows.ptr(), caps);
    let current = select_source(caps, rows.row(), input).map_err(|_| STALE)?;
    if text(&source.finger) != text(&current.finger)
        || text(&source.plan.edition) != text(&current.plan.edition)
        || text(&source.plan.parent_identity) != text(&current.plan.parent_identity)
        || (pkg && duplicate_title(rows.row(), current.row, text(&release.title_id)))
    {
        return Err(STALE);
    }
    Ok(())
}

fn drive(id: &CStr) -> Option<Drive> {
    NonNull::new(unsafe { orbit_library_replacement_drive(id.as_ptr()) }).map(Drive)
}

fn reserve_queue(
    source: &Source,
    release: &Release,
    destination: &Drive,
    preview: bool,
    pkg: bool,
    error: &mut Buffer,
) -> Outcome {
    const SPACE: &CStr = /* i18n */
        c"Not enough space after unfinished downloads. Free space or cancel a queued download.";
    const BUSY: &CStr = /* i18n */ c"A download or transfer is using this.";
    let _lock = OrbitLock::acquire();
    let required = (release.size as u64).wrapping_add(release.extracted_size as u64);
    let mut space = unsafe { job_space_fits_locked(destination.0.as_ptr().cast(), required) };
    if space && pkg {
        let install_id = unsafe { CStr::from_ptr(orbit_library_replacement_install_drive()) };
        let install = if release.extracted_size > 0 {
            release.extracted_size
        } else {
            release.size
        } as u64;
        space = drive(install_id).is_some_and(|internal| unsafe {
            let same =
                orbit_library_replacement_same_device(destination.0.as_ptr(), internal.0.as_ptr());
            let required = if same {
                required.wrapping_add(install)
            } else {
                install
            };
            job_space_fits_locked(internal.0.as_ptr().cast(), required)
        });
    }
    let path = text(&source.plan.path);
    if unsafe { storage_path_downloading_locked(path.as_ptr()) } {
        return Err(BUSY);
    }
    if !space {
        return Err(SPACE);
    }
    let mut job = ptr::null_mut();
    let code = unsafe {
        job_create_replacement_locked(
            release,
            destination.0.as_ptr(),
            &source.plan,
            preview,
            error.as_mut_ptr(),
            error.len(),
            &mut job,
        )
    };
    if code == 201 && !source.plan.native {
        unsafe { orbit_library_replacement_hold_source_locked(path.as_ptr()) };
    }
    (code == if preview { 200 } else { 201 })
        .then_some(())
        .ok_or(c"")
}

fn preview_result(source: &Source, input: Row) {
    let _lock = LibraryLock::acquire();
    let result = unsafe { orbit_library_replacement_result_locked() };
    add_text(
        result,
        &[
            (c"identity", text(&source.finger)),
            (c"releaseId", input.text(c"releaseId")),
            (c"sourceKey", input.text(c"sourceKey")),
            (c"storageId", input.text(c"storageId")),
            (c"from", text(&source.plan.from)),
            (c"target", text(&source.plan.target)),
        ],
    );
}

fn replace(
    port: ShadowMount,
    caps: Row,
    rows: Row,
    input: Row,
    error: &mut Buffer,
) -> Result<&'static CStr, &'static CStr> {
    let preview = input.text(c"action") == c"preview-version";
    let mut source = select_source(caps, rows, input)?;
    let mut release = live_build(&mut source, input)?;
    let pkg = matches!(text(&release.format).to_bytes(), b"PKG" | b"FPKG");
    if !caps.has(if pkg { c"pkg_install" } else { c"rescan" }) {
        return Err(
            /* i18n */ c"This action is unavailable in the running ShadowMount version.",
        );
    }
    if pkg && duplicate_title(rows, source.row, text(&release.title_id)) {
        return Err(/* i18n */ c"Multiple copies use this title ID.");
    }
    verifies_build(&source, &mut release, error)?;
    let destination = drive(input.text(c"storageId")).ok_or(
        /* i18n */ c"Selected storage is not connected or writable.",
    )?;
    if !preview && text(&source.finger) != input.text(c"identity") {
        return Err(STALE);
    }
    let path = text(&source.plan.path);
    if unsafe { packages_path_busy(path.as_ptr()) } {
        return Err(
            /* i18n */ c"Wait for package installation to finish before deleting this game.",
        );
    }
    if !source.plan.native {
        let idle = port
            .request(c"games/storage/status", c"{}", error)
            .and_then(|reply| normalize_job(reply.row()))
            .is_some_and(|job| job.row().flag(c"active") == Some(false));
        if !idle {
            return Err(
                /* i18n */ c"Cannot confirm the current storage job. Try again in a moment.",
            );
        }
    }
    if !preview {
        require_unchanged(port, caps, input, &source, pkg, &release, error)?;
    }
    const BUSY: &CStr = /* i18n */
        c"Another file operation is running. Wait for it to finish, or cancel it.";
    if unsafe { space_busy() } {
        return Err(BUSY);
    }
    let _hold = Hold::acquire().map_err(|_| BUSY)?;
    reserve_queue(&source, &release, &destination, preview, pkg, error)?;
    if preview {
        preview_result(&source, input);
        return Ok(/* i18n */ c"Ready to replace the selected copy.");
    }
    if source.plan.native {
        return Ok(
            /* i18n */
            c"Delete the selected game from the PS5 home screen, then return to Library.",
        );
    }

    // The durable removal intent already exists. Failure leaves it for reconciliation.
    let pin = source.pin.as_ref().ok_or(STALE)?.0.as_ptr().cast();
    if !unsafe { library_source_unchanged(path.as_ptr(), pin) } {
        return Err(STALE);
    }
    if unsafe { library_remove_copy(path.as_ptr(), pin, error.as_mut_ptr(), error.len()) } != 0 {
        return Err(c"");
    }
    if caps.has(c"remove_manual_source") {
        unsafe {
            orbit_library_manual_source(
                port.0,
                c"manual/remove".as_ptr(),
                path.as_ptr(),
                ptr::null_mut(),
                0,
            );
        }
    }
    port.request(c"scan", c"{\"reset_attempts\":false}", &mut [0; 256]);
    unsafe { orbit_library_follow_scan() };
    Ok(
        /* i18n */ c"Checking removal before starting the replacement.",
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_command_replace_version(
    port: c_int,
    caps: *const Json,
    rows: *const Json,
    input: *const Json,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let mut detail = [0; 256];
    let original = if error.is_null() || cap == 0 {
        c""
    } else {
        unsafe { CStr::from_ptr(error) }
    };
    set(&mut detail, original.to_bytes());
    let result = replace(
        ShadowMount(port),
        Row(caps),
        Row(rows),
        Row(input),
        &mut detail,
    );
    let (code, result) = match result {
        Ok(message) => (0, message),
        Err(message) => (
            -1,
            if message.is_empty() {
                text(&detail)
            } else {
                message
            },
        ),
    };
    unsafe { copy_text(error, cap, result.to_bytes()) };
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_plan_matches_queue_receipt_layout() {
        assert_eq!(std::mem::size_of::<Plan>(), 2321);
        assert_eq!(std::mem::offset_of!(Plan, parent_identity), 2064);
        assert_eq!(std::mem::offset_of!(Plan, native), 2320);
    }
}
