use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io,
    os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd},
    ptr,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use super::super::{
    extract::{
        Extraction, copy_text, extract_archive, extract_try_lock, extract_unlock, inspect_archive,
    },
    files_tree::{
        CANCELLABLE, COUNTED, CopyPlan, Tally, orbit_files_remove_tree, orbit_files_run_copy,
        orbit_files_sweep, orbit_files_tally,
    },
    fs,
    game_verify::{game_repair, game_verify},
    http_response::{Message, Request},
    json::{self, Json},
    storage::open_drive_path,
};
use super::{absolute, file_type, game_folder, parts, progress, related};

const DRIVE_MISSING: &CStr = /* i18n */ c"This drive or folder isn't there anymore.";
const SHADOWMOUNT_FAILED: &CStr = /* i18n */ c"ShadowMount couldn't add this game.";
const REPAIR_LOCKED: &CStr = /* i18n */
    c"Unmount this game and wait for its installation to finish before repairing it.";

#[repr(C)]
pub(super) struct DriveView {
    pub(super) id: *const c_char,
    pub(super) root: *const c_char,
    pub(super) device: u64,
    pub(super) inode: u64,
}

impl DriveView {
    fn id(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.id) }
    }

    fn root(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.root) }
    }

    fn open(&self, path: &CStr) -> io::Result<OwnedFd> {
        open_drive_path(self.id(), self.root(), self.device, self.inode, path)
    }
}

#[repr(C)]
struct Operation {
    id: *const c_char,
    action: *const c_char,
    path: *const c_char,
    to_path: *const c_char,
    origin: *const c_char,
    preview: *const c_char,
    from: DriveView,
    to: DriveView,
    cancel: *const AtomicBool,
    stop: *const AtomicBool,
}

#[repr(C)]
struct Status {
    id: *const c_char,
    action: *const c_char,
    state: *const c_char,
    name: *const c_char,
    storage: *const c_char,
    path: *const c_char,
    to_storage: *const c_char,
    to_path: *const c_char,
    error: *const c_char,
    verification: *const Json,
    processed: i64,
    total: i64,
    size: i64,
    speed: f64,
}

// The native caller holds the operation lock while Rust reads this snapshot.
#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_files_worker_status(snapshot: *const Status) -> *mut Json {
    let output = unsafe { json::cJSON_CreateObject() };
    let Some(status) = (unsafe { snapshot.as_ref() }) else {
        unsafe { json::cJSON_AddNullToObject(output, c"operation".as_ptr()) };
        return output;
    };
    let operation = unsafe { json::cJSON_CreateObject() };
    let state = unsafe { CStr::from_ptr(status.state) };
    if unsafe { json::cJSON_AddItemToObject(output, c"operation".as_ptr(), operation) } == 0 {
        unsafe { json::cJSON_Delete(operation) };
        return output;
    }
    for (key, value) in [
        (c"id", status.id),
        (c"action", status.action),
        (c"state", status.state),
        (c"name", status.name),
        (c"storageId", status.storage),
        (c"path", status.path),
        (c"toStorageId", status.to_storage),
        (c"toPath", status.to_path),
        (c"error", status.error),
    ] {
        unsafe { json::cJSON_AddStringToObject(operation, key.as_ptr(), value) };
    }
    let speed = if state == c"running" {
        status.speed
    } else {
        0.0
    };
    for (key, value) in [
        (c"processedBytes", status.processed as f64),
        (c"totalBytes", status.total as f64),
        (c"speed", speed),
    ] {
        unsafe { json::cJSON_AddNumberToObject(operation, key.as_ptr(), value) };
    }
    if !status.verification.is_null() {
        let verification = unsafe { json::cJSON_Duplicate(status.verification, 1) };
        if unsafe { json::cJSON_AddItemToObject(operation, c"verification".as_ptr(), verification) }
            == 0
        {
            unsafe { json::cJSON_Delete(verification) };
        }
    }
    if status.size >= 0 {
        unsafe {
            json::cJSON_AddNumberToObject(operation, c"sizeBytes".as_ptr(), status.size as f64)
        };
    } else {
        unsafe { json::cJSON_AddNullToObject(operation, c"sizeBytes".as_ptr()) };
    }
    output
}

// The native Files lock admits one operation. Its fields stay live until the
// worker calls finish; only the cancellation flags are mutable during work.
unsafe extern "C" {
    fn orbit_files_worker_operation() -> Operation;
    fn orbit_files_worker_begin_stop() -> *mut c_void;
    fn orbit_files_worker_name(output: *mut c_char, cap: usize);
    fn orbit_files_worker_reserve_unpack(dir: RawFd, size: i64) -> bool;
    fn orbit_files_worker_install(
        folder: *const c_char,
        leaf: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_files_worker_report(verification: *mut Json);
    fn orbit_is_stopping() -> bool;
    fn packages_for_download(origin: *const c_char) -> *mut Json;
    fn packages_path_busy(path: *const c_char) -> bool;
    fn packages_verification_changed(path: *const c_char, report: *const Json);
    fn library_snapshot(refresh: bool) -> *mut Json;
    fn library_auto_scan();
    fn json_int(object: *const Json, key: *const c_char) -> i64;
}

fn fail(error: &mut Message, value: &CStr) -> c_int {
    unsafe { copy_text(error.0.as_mut_ptr(), error.0.len(), value.to_bytes()) };
    -1
}

impl Operation {
    fn action(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.action) }
    }

    fn path(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.path) }
    }

    fn target(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.to_path) }
    }

    fn copy(&self, moving: bool, error: &mut Message) -> c_int {
        let (parent, leaf) = parts(self.path());
        let plan = CopyPlan {
            src: self.from.open(&parent).map_or(-1, IntoRawFd::into_raw_fd),
            dst: self
                .to
                .open(self.target())
                .map_or(-1, IntoRawFd::into_raw_fd),
            move_file: moving,
            same_drive: self.from.id() == self.to.id(),
            src_device: self.from.device,
            dst_device: self.to.device,
            name: leaf.as_ptr(),
            id: self.id,
            dst_root: self.to.root,
            dst_path: self.to_path,
        };
        unsafe { orbit_files_run_copy(&plan, error.0.as_mut_ptr(), error.0.len()) }
    }

    fn tally_or_delete(&self, deleting: bool, error: &mut Message) -> c_int {
        let (parent, leaf) = parts(self.path());
        let Ok(dir) = self.from.open(&parent) else {
            return fail(error, DRIVE_MISSING);
        };
        let mut tally = Tally::default();
        let mut ignored = Message::new();
        let tally_error = if deleting { &mut ignored } else { &mut *error };
        let measured = unsafe {
            orbit_files_tally(
                dir.as_raw_fd(),
                leaf.as_ptr(),
                self.from.device,
                false,
                &mut tally,
                tally_error.0.as_mut_ptr(),
                tally_error.0.len(),
            )
        };

        if !deleting {
            if measured == 0 {
                progress::measured(tally.bytes);
            }
            return measured;
        }
        if measured == 0 {
            progress::total(tally.bytes);
        }
        let rc = unsafe {
            orbit_files_remove_tree(
                dir.as_raw_fd(),
                leaf.as_ptr(),
                self.from.device,
                COUNTED | CANCELLABLE,
                error.0.as_mut_ptr(),
                error.0.len(),
            )
        };
        if rc == 0 {
            let _ = fs::sync(dir.as_raw_fd());
        }
        rc
    }

    fn unpack(&self, error: &mut Message) -> c_int {
        let (parent, leaf) = parts(self.path());
        let (folder, compression) = archive_name(leaf);
        let Ok(dir) = self.from.open(&parent) else {
            return fail(error, DRIVE_MISSING);
        };
        unsafe {
            orbit_files_sweep(
                dir.as_raw_fd(),
                c".orbit-extract-".as_ptr(),
                self.from.device,
            )
        };
        let result = loop {
            let password = progress::password();
            let supplied = !password.text().is_empty();
            let mut extraction = Extraction {
                dir: dir.as_raw_fd(),
                archive: leaf.as_ptr(),
                job_id: self.id,
                compression: compression.as_ptr(),
                password: if supplied {
                    password.text().as_ptr()
                } else {
                    ptr::null()
                },
                folder: folder.as_ptr(),
                expected: 0,
                pause: ptr::null(),
                cancel: self.cancel,
                stop: self.stop,
                progress: Some(unpacked),
                context: ptr::null_mut(),
                output: [0; 160],
            };
            // Only one download or Files extraction can hold the archive lock.
            while !extract_try_lock() {
                if progress::stopped() {
                    return 1;
                }
                thread::sleep(Duration::from_millis(100));
            }
            let lock = ExtractLock;
            let mut size = 0;
            let mut format = [0; 12];
            error.0[0] = 0;
            let mut rc = unsafe {
                inspect_archive(
                    &extraction,
                    &mut size,
                    format.as_mut_ptr(),
                    error.0.as_mut_ptr(),
                    error.0.len(),
                )
            };
            if rc == 0 {
                progress::total(size);
                rc = if unsafe { orbit_files_worker_reserve_unpack(dir.as_raw_fd(), size) } {
                    extraction.expected = size;
                    unsafe { extract_archive(&mut extraction, error.0.as_mut_ptr(), error.0.len()) }
                } else {
                    fail(
                        error,
                        /* i18n */
                        c"There isn't enough free space on this drive for the archive's contents.",
                    )
                };
            }
            drop(lock);
            drop(password);
            if rc != -2 {
                break rc;
            }
            let message = if supplied {
                /* i18n */
                c"That password didn't work. Try again."
            } else {
                c""
            };
            if !progress::wait_password(message) {
                break 1;
            }
        };
        let bytes = error.text().to_bytes();
        if result == -1
            && bytes
                .windows(8)
                .any(|word| word == b"download" || word == b"Download")
        {
            return fail(error, /* i18n */ c"The archive couldn't be unpacked. It may be damaged or use an unsupported format.");
        }
        result
    }

    fn install(&self, error: &mut Message) -> c_int {
        let (parent, leaf) = parts(self.path());
        let parent = if parent.is_empty() {
            c"."
        } else {
            parent.as_c_str()
        };
        let code = unsafe {
            orbit_files_worker_install(
                parent.as_ptr(),
                leaf.as_ptr(),
                error.0.as_mut_ptr(),
                error.0.len(),
            )
        };
        if code != 202 {
            return -1;
        }
        // The PS5 can continue an accepted installation independently of Files.
        while !unsafe { (*self.stop).load(Ordering::SeqCst) || orbit_is_stopping() } {
            thread::sleep(Duration::from_millis(250));
            let receipt = Request(unsafe { packages_for_download(self.origin) });
            let state = receipt.text(c"state");
            if unsafe { json::cJSON_IsObject(receipt.0) } == 0 || state == c"error" {
                return fail(
                    error,
                    fallback(
                        receipt.text(c"message"),
                        /* i18n */ c"The installer couldn't check these files.",
                    ),
                );
            }
            if state == c"checking" {
                continue;
            }
            let scan = receipt.text(c"shadowMount");
            let progress = install_progress(&receipt, scan);
            if progress.total > 0 {
                progress::total(progress.total);
                progress::processed(progress.received);
            }
            if progress.busy {
                continue;
            }
            if let Some(message) = progress.failed {
                return fail(
                    error,
                    fallback(
                        message,
                        /* i18n */ c"The package couldn't be installed.",
                    ),
                );
            }
            if matches!(scan.to_bytes(), b"unavailable" | b"unconfirmed") {
                return fail(
                    error,
                    fallback(receipt.text(c"shadowMountMessage"), SHADOWMOUNT_FAILED),
                );
            }
            if !progress.packages && scan != c"registered" {
                return fail(
                    error,
                    /* i18n */ c"No package, game image or game folder was found.",
                );
            }
            return 0;
        }
        fail(
            error,
            /* i18n */
            c"Orbit stopped while following the installation. Check the PS5 home screen.",
        )
    }

    fn verify(&self, repair: bool, error: &mut Message) -> c_int {
        let full = absolute(self.from.root(), self.path(), c"");
        if repair && (mounted_path(&full) || unsafe { packages_path_busy(full.as_ptr()) }) {
            return fail(error, REPAIR_LOCKED);
        }
        let Ok(root) = self.from.open(self.path()) else {
            return fail(
                error,
                /* i18n */ c"The game folder is no longer available.",
            );
        };
        let mut report = ptr::null_mut();
        let error_buf = error.0.as_mut_ptr();
        let capacity = error.0.len();
        let code = if repair {
            unsafe {
                game_repair(
                    root.as_raw_fd(),
                    self.preview,
                    self.cancel.cast(),
                    &mut report,
                    error_buf,
                    capacity,
                )
            }
        } else {
            report =
                unsafe { game_verify(root.as_raw_fd(), self.cancel.cast(), error_buf, capacity) };
            0
        };
        drop(root);
        if !report.is_null() {
            unsafe { packages_verification_changed(full.as_ptr(), report) };
        }
        unsafe { orbit_files_worker_report(report) };
        if unsafe { (*self.cancel).load(Ordering::SeqCst) } {
            1
        } else if code != 0 || report.is_null() {
            -1
        } else {
            0
        }
    }

    fn landed_game(&self) -> bool {
        if self.action() == c"unpack" {
            return in_homebrew(&parts(self.path()).0);
        }
        if !in_homebrew(self.target()) {
            return false;
        }
        let mut name = [0; 256];
        unsafe { orbit_files_worker_name(name.as_mut_ptr(), name.len()) };
        let name = unsafe { CStr::from_ptr(name.as_ptr()) };
        if file_type(name) == c"image" {
            return true;
        }
        self.to
            .open(self.target())
            .is_ok_and(|dir| game_folder(dir.as_raw_fd(), name, self.from.device))
    }
}

pub(super) fn archive_name(leaf: &CStr) -> (CString, &'static CStr) {
    let bytes = leaf.to_bytes();
    let dot = bytes
        .iter()
        .rposition(|&byte| byte == b'.')
        .filter(|&dot| dot > 0)
        .unwrap_or(bytes.len());
    let suffix = &bytes[dot..];
    let format = if suffix.eq_ignore_ascii_case(b".zip") {
        c"zip"
    } else if suffix.eq_ignore_ascii_case(b".7z") {
        c"7z"
    } else {
        c"rar"
    };
    (
        CString::new(&bytes[..dot]).expect("archive stem from C string"),
        format,
    )
}

struct ExtractLock;

impl Drop for ExtractLock {
    fn drop(&mut self) {
        extract_unlock();
    }
}

extern "C" fn unpacked(_: *mut c_void, bytes: i64) {
    progress::processed(bytes);
}

struct InstallProgress<'a> {
    received: i64,
    total: i64,
    busy: bool,
    packages: bool,
    failed: Option<&'a CStr>,
}

fn install_progress<'a>(receipt: &'a Request, scan: &CStr) -> InstallProgress<'a> {
    let mut progress = InstallProgress {
        received: 0,
        total: 0,
        busy: matches!(scan.to_bytes(), b"pending" | b"requested"),
        packages: false,
        failed: None,
    };
    for package in unsafe { json::children(receipt.field(c"packages")) } {
        progress.packages = true;
        progress.received = progress
            .received
            .saturating_add(unsafe { json_int(package, c"received".as_ptr()) });
        progress.total = progress
            .total
            .saturating_add(unsafe { json_int(package, c"total".as_ptr()) });
        match unsafe { json::text(package, c"state") }.to_bytes() {
            b"queued" | b"installing" => progress.busy = true,
            b"error" | b"blocked" | b"ready" => {
                progress.failed = Some(unsafe { json::text(package, c"message") })
            }
            _ => {}
        }
    }
    progress
}

fn fallback<'a>(message: &'a CStr, default: &'a CStr) -> &'a CStr {
    if message.is_empty() { default } else { message }
}

fn in_homebrew(folder: &CStr) -> bool {
    let folder = folder.to_bytes();
    folder == b"homebrew" || folder.starts_with(b"homebrew/")
}

pub(super) fn mounted_path(path: &CStr) -> bool {
    let snapshot = Request(unsafe { library_snapshot(false) });
    unsafe { json::children(snapshot.field(c"games")) }.any(|game| {
        (unsafe {
            json::cJSON_IsTrue(json::cJSON_GetObjectItemCaseSensitive(
                game,
                c"mounted".as_ptr(),
            ))
        } != 0)
            && related(
                path.to_bytes(),
                unsafe { json::text(game, c"path") }.to_bytes(),
            )
    })
}

fn run() {
    let op = unsafe { orbit_files_worker_operation() };
    let mut error = Message::new();
    let action = op.action();
    let result = match action.to_bytes() {
        b"copy" | b"move" => op.copy(action == c"move", &mut error),
        b"delete" | b"measure" => op.tally_or_delete(action == c"delete", &mut error),
        b"unpack" => op.unpack(&mut error),
        b"install" => op.install(&mut error),
        b"verify" | b"repair" => op.verify(action == c"repair", &mut error),
        _ => -1,
    };
    if result == 0 && matches!(action.to_bytes(), b"copy" | b"move" | b"unpack") && op.landed_game()
    {
        unsafe { library_auto_scan() };
    }
    progress::finish(action, result, error.text());
}

static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_files_worker_spawn(stack_size: usize) -> bool {
    let mut current = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if current.is_some() {
        return false;
    }
    if let Ok(worker) = thread::Builder::new()
        .name("Orbit Files".into())
        .stack_size(stack_size)
        .spawn(run)
    {
        *current = Some(worker);
        true
    } else {
        false
    }
}

// The native operation lock serializes taking a finished worker and starting another.
#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_files_worker_take() -> *mut c_void {
    WORKER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .map_or(ptr::null_mut(), |worker| {
            Box::into_raw(Box::new(worker)).cast()
        })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_files_worker_join(worker: *mut c_void) {
    if !worker.is_null() {
        let worker = unsafe { Box::from_raw(worker.cast::<JoinHandle<()>>()) };
        let _ = worker.join();
    }
}

#[unsafe(no_mangle)]
extern "C" fn files_stop() {
    unsafe { orbit_files_worker_join(orbit_files_worker_begin_stop()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_archive_stems_and_homebrew_boundaries_match_worker_operations() {
        let (folder, format) = archive_name(c"Game.backup.ZIP");
        assert_eq!(folder.as_c_str(), c"Game.backup");
        assert_eq!(format, c"zip");
        assert_eq!(archive_name(c"Game.7z").1, c"7z");
        assert_eq!(
            archive_name(c"Game.part01.rar").0.as_c_str(),
            c"Game.part01"
        );
        assert!(in_homebrew(c"homebrew/game"));
        assert!(!in_homebrew(c"homebrewed/game"));
    }
}
