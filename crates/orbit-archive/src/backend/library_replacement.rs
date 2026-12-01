use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::ErrorKind;

use super::{
    extract::copy_text,
    fs, json,
    queue::contains_path,
    release::{Release, text},
    state_lock::OrbitLock,
};
use crate::{library_version, pspkg};

unsafe extern "C" {
    fn packages_registered_source(id: *const c_char, path: *const c_char) -> bool;
}

#[derive(Clone, Copy)]
struct Row<'a>(&'a json::Json);

impl<'a> Row<'a> {
    fn text(self, name: &CStr) -> &'a CStr {
        unsafe { json::text(self.0, name) }
    }

    fn flag(self, name: &CStr) -> bool {
        unsafe {
            json::cJSON_IsTrue(json::cJSON_GetObjectItemCaseSensitive(
                self.0,
                name.as_ptr(),
            )) != 0
        }
    }

    fn rows(self, name: &CStr) -> impl Iterator<Item = Self> {
        let list = unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, name.as_ptr()) };
        unsafe { rows(list) }
    }
}

// The caller keeps the whole cJSON tree alive and immutable while iterating.
unsafe fn rows<'a>(list: *const json::Json) -> impl Iterator<Item = Row<'a>> {
    let child = unsafe { list.as_ref().and_then(|node| node.child.as_ref()) };
    std::iter::successors(child, |row| unsafe { row.next.as_ref() }).map(Row)
}

fn split_leaf(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let slash = path.iter().rposition(|&byte| byte == b'/')?;
    Some((&path[..slash], &path[slash + 1..]))
}

fn metadata(path: &CStr) -> std::io::Result<fs::Metadata> {
    fs::metadata(libc::AT_FDCWD, Some(path))
}

fn directory_identity(path: &CStr) -> Option<String> {
    let stat = metadata(path).ok().filter(fs::Metadata::is_dir)?;
    Some(format!("{}:{}", stat.device, stat.inode))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_source_shared(
    selected: *const json::Json,
    games: *const json::Json,
    unique_title: bool,
    has_identity: bool,
    device: u64,
    inode: u64,
) -> bool {
    let Some(selected) = (unsafe { selected.as_ref() }) else {
        return false;
    };
    let path = Row(selected).text(c"path").to_bytes();
    let title_id = Row(selected).text(c"titleId");
    unsafe { rows(games) }.any(|game| {
        if std::ptr::eq(game.0, selected) {
            return false;
        }
        let other = game.text(c"path");
        contains_path(path, other.to_bytes())
            || contains_path(other.to_bytes(), path)
            || (unique_title && title_id == game.text(c"titleId"))
            || (has_identity
                && !other.is_empty()
                && metadata(other).is_ok_and(|stat| (stat.device, stat.inode) == (device, inode)))
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_pin_parent(
    path: *const c_char,
    native: bool,
    parent: *mut c_char,
    parent_cap: usize,
    identity: *mut c_char,
    identity_cap: usize,
) -> bool {
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    let Some((mut directory, leaf)) = split_leaf(path) else {
        return false;
    };
    // The shell removes the title directory along with a native app package.
    if native && leaf == b"app.pkg" {
        let Some((root, _)) = split_leaf(directory) else {
            return false;
        };
        directory = root;
    }
    let directory = CString::new(directory).expect("bytes from CStr have no NUL");
    let Some(value) = directory_identity(&directory) else {
        return false;
    };
    let parent_bytes = directory.as_bytes_with_nul();
    if parent_bytes.len() > parent_cap || value.len() >= identity_cap {
        return false;
    }
    unsafe {
        parent
            .cast::<u8>()
            .copy_from_nonoverlapping(parent_bytes.as_ptr(), parent_bytes.len());
        identity
            .cast::<u8>()
            .copy_from_nonoverlapping(value.as_ptr(), value.len());
        identity.add(value.len()).write(0);
    }
    true
}

fn removed(
    path: &CStr,
    parent: &CStr,
    identity: &CStr,
    native: bool,
    title_id: &CStr,
    games: *const json::Json,
) -> bool {
    if !directory_identity(parent).is_some_and(|actual| actual.as_bytes() == identity.to_bytes()) {
        return false;
    }
    let package = split_leaf(path.to_bytes()).filter(|(_, leaf)| *leaf != b"app.pkg");
    let path_to_check = (native && package.is_some()).then(|| {
        let mut bytes = path.to_bytes().to_vec();
        bytes.extend_from_slice(b"/app.pkg");
        CString::new(bytes).expect("bytes from CStr have no NUL")
    });
    matches!(metadata(path_to_check.as_deref().unwrap_or(path)), Err(error) if error.kind() == ErrorKind::NotFound)
        && !unsafe { rows(games) }.any(|game| {
            (native
                && game.text(c"titleId") == title_id
                && game.text(c"format") == c"PKG"
                && game.flag(c"installed"))
                || (game.text(c"path") == path && (game.flag(c"onDrive") || game.flag(c"mounted")))
        })
}

fn installed_phase(
    job: &ReplacementJob,
    games: *const json::Json,
    receipt: *const json::Json,
) -> &'static CStr {
    let release = unsafe { &*job.release };
    let title_id = text(&release.title_id);
    let platform = text(&release.platform);
    let format = text(&release.format);
    let (edition, replacement_path, target) = unsafe {
        (
            CStr::from_ptr(job.edition),
            CStr::from_ptr(job.path),
            CStr::from_ptr(job.target),
        )
    };
    let receipt = unsafe { receipt.as_ref() }.map(Row);
    let mounted = receipt.is_some_and(|receipt| receipt.text(c"shadowMount") == c"registered");
    let installed = receipt
        .into_iter()
        .flat_map(|receipt| receipt.rows(c"packages"))
        .filter(|package| package.text(c"state") == c"installed")
        .collect::<Vec<_>>();
    let package = format == c"PKG" || format == c"FPKG";
    let verified = unsafe { rows(games) }.any(|game| {
        let version = game.text(c"version").to_bytes();
        if !game.flag(c"installed")
            || !game.flag(c"onDrive")
            || game.text(c"titleId") != title_id
            || game.text(c"platform") != platform
            || game.text(c"edition") != edition
            || !library_version::numeric(version)
            || !pspkg::compare_versions(version, target.to_bytes()).is_eq()
            || package != (game.text(c"format") == c"PKG")
        {
            return false;
        }
        let path = game.text(c"path");
        if package {
            (!job.native || path == replacement_path)
                && installed.iter().any(|package| {
                    let content_id = package.text(c"contentId").to_bytes();
                    content_id.get(7..16) == Some(title_id.to_bytes())
                        && content_id.get(16) == Some(&b'_')
                })
        } else {
            mounted && unsafe { packages_registered_source(job.id, path.as_ptr()) }
        }
    });
    if verified {
        c""
    } else if mounted || !installed.is_empty() {
        c"verify"
    } else {
        c"install"
    }
}

fn replacement_error<'a>(receipt: &'a Receipt, fallback: &'a CStr) -> &'a CStr {
    let Some(receipt) = (unsafe { receipt.0.as_ref() }).map(Row) else {
        return fallback;
    };
    if let Some(package) = receipt
        .rows(c"packages")
        .filter(|package| package.text(c"state") == c"error")
        .last()
    {
        return package.text(c"message");
    }
    let mount = receipt.text(c"shadowMount");
    if mount == c"unavailable" || mount == c"unconfirmed" {
        return receipt.text(c"shadowMountMessage");
    }
    if receipt.text(c"state") == c"error" {
        return receipt.text(c"message");
    }
    fallback
}

// These pointers refer to a stable queue slot while OrbitLock is held.
#[repr(C)]
struct ReplacementJob {
    release: *const Release,
    id: *const c_char,
    phase: *const c_char,
    status: *const c_char,
    error: *const c_char,
    path: *const c_char,
    parent: *const c_char,
    parent_identity: *const c_char,
    from: *const c_char,
    target: *const c_char,
    edition: *const c_char,
    native: bool,
    auto_install: bool,
    awaits_removal: bool,
}

unsafe extern "C" {
    fn orbit_replacement_job(job: *const c_void) -> ReplacementJob;
    fn orbit_replacement_set_job(
        job: *mut c_void,
        phase: *const c_char,
        status: *const c_char,
        error: *const c_char,
        auto_install: bool,
    );
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_queue_stopping() -> bool;
    fn orbit_queue_can_save() -> bool;
    fn orbit_state_wake_workers_locked();
    fn job_find(id: *const c_char) -> *mut c_void;
    fn storage_matches(job: *const c_void) -> bool;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn state_save_locked() -> c_int;
    fn packages_for_download(id: *const c_char) -> *mut json::Json;
}

struct Receipt(*mut json::Json);

impl Receipt {
    fn for_job(job: &ReplacementJob) -> Self {
        if unsafe { CStr::from_ptr(job.status) } == c"complete" {
            Self(unsafe { packages_for_download(job.id) })
        } else {
            Self(std::ptr::null_mut())
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

impl ReplacementJob {
    fn save(
        &self,
        slot: *mut c_void,
        phase: &'static CStr,
        status: Option<&'static CStr>,
        error: Option<&'static CStr>,
        auto_install: bool,
    ) -> bool {
        // The C fields are overwritten by this commit. Own their previous values
        // so a failed save restores the in-memory job before releasing the lock.
        let (previous_phase, previous_status, previous_error) = unsafe {
            (
                CStr::from_ptr(self.phase).to_owned(),
                CStr::from_ptr(self.status).to_owned(),
                CStr::from_ptr(self.error).to_owned(),
            )
        };
        unsafe {
            orbit_replacement_set_job(
                slot,
                phase.as_ptr(),
                status.map_or(std::ptr::null(), CStr::as_ptr),
                error.map_or(std::ptr::null(), CStr::as_ptr),
                auto_install,
            );
            if state_save_locked() == 0 {
                return true;
            }
            orbit_replacement_set_job(
                slot,
                previous_phase.as_ptr(),
                previous_status.as_ptr(),
                previous_error.as_ptr(),
                self.auto_install,
            );
        }
        false
    }
}

#[unsafe(no_mangle)]
extern "C" fn library_reconcile_replacement(games: *const json::Json) {
    let _lock = OrbitLock::acquire();
    for index in 0..unsafe { orbit_queue_action_count() } {
        if unsafe { orbit_queue_stopping() || !orbit_queue_can_save() } {
            break;
        }
        let slot = unsafe { orbit_queue_action_at(index) };
        let job = unsafe { orbit_replacement_job(slot) };
        let (phase, status) = unsafe { (CStr::from_ptr(job.phase), CStr::from_ptr(job.status)) };
        if phase.is_empty() {
            continue;
        }
        let (next, new_status, error) = if job.awaits_removal {
            let observed = phase == c"removed";
            if !observed
                && !removed(
                    unsafe { CStr::from_ptr(job.path) },
                    unsafe { CStr::from_ptr(job.parent) },
                    unsafe { CStr::from_ptr(job.parent_identity) },
                    job.native,
                    text(&unsafe { &*job.release }.title_id),
                    games,
                )
            {
                continue;
            }
            let drive = unsafe { storage_matches(slot) };
            let enabled = unsafe { source_enabled_locked(job.release.cast()) };
            if drive && enabled {
                (c"transfer", Some(c"queued"), Some(c""))
            } else {
                if observed {
                    continue;
                }
                let message = if drive {
                    c"This download option is no longer available."
                } else {
                    c"Reconnect the selected drive first."
                };
                (c"removed", None, Some(message))
            }
        } else if status == c"complete" {
            let receipt = Receipt::for_job(&job);
            let next = installed_phase(&job, games, receipt.0);
            if phase == next {
                continue;
            }
            (next, None, None)
        } else {
            continue;
        };
        if job.save(slot, next, new_status, error, job.auto_install) {
            unsafe { orbit_state_wake_workers_locked() };
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn library_replacement_snapshot() -> *mut json::Json {
    let _lock = OrbitLock::acquire();
    for index in 0..unsafe { orbit_queue_action_count() } {
        let job = unsafe { orbit_replacement_job(orbit_queue_action_at(index)) };
        if unsafe { CStr::from_ptr(job.phase) }.is_empty() {
            continue;
        }
        let out = unsafe { json::cJSON_CreateObject() };
        if out.is_null() {
            return out;
        }
        let receipt = Receipt::for_job(&job);
        let title = text(&unsafe { &*job.release }.title);
        let error = replacement_error(&receipt, unsafe { CStr::from_ptr(job.error) });
        for (key, value) in [
            (c"id", job.id),
            (c"title", title.as_ptr()),
            (c"path", job.path),
            (c"from", job.from),
            (c"target", job.target),
            (c"phase", job.phase),
            (c"status", job.status),
            (c"error", error.as_ptr()),
        ] {
            unsafe { json::cJSON_AddStringToObject(out, key.as_ptr(), value) };
        }
        unsafe { json::cJSON_AddBoolToObject(out, c"native".as_ptr(), job.native.into()) };
        return out;
    }
    std::ptr::null_mut()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_cancel_replacement(
    id: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let _lock = OrbitLock::acquire();
    let slot = unsafe { job_find(id) };
    if !slot.is_null() {
        let job = unsafe { orbit_replacement_job(slot) };
        let (phase, status) = unsafe { (CStr::from_ptr(job.phase), CStr::from_ptr(job.status)) };
        if !phase.is_empty()
            && (status == c"cancelled" || (job.awaits_removal && status == c"paused"))
        {
            if job.save(slot, c"", Some(c"cancelled"), None, false) {
                return 202;
            }
            unsafe { copy_text(error, capacity, b"This item changed. Check the list again.") };
            return 503;
        }
    }
    unsafe { copy_text(error, capacity, b"This item changed. Check the list again.") };
    409
}
