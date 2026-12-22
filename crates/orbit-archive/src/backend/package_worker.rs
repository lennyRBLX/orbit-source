use std::ffi::{CStr, CString, c_char, c_int};

use super::super::{
    package_platform::{Progress, package_platform_submit, poll_with},
    private_state::Secret,
    shadowmount_transport::Reader,
};
use super::{
    Json, Lock, json, number, orbit_packages_persist_locked, receipt_path_with_cap, record_by_id,
    remove, set, text, yes,
};
use super::{
    actions::reset_number,
    files::{checked_package, delete_installed, package_by_id, writable_package},
    reclaim_install,
};

pub(super) const DELETED: &CStr = /* i18n */
    c"Installed on PS5. The downloaded package was deleted.";
const NO_STREAM: &CStr = /* i18n */
    c"Installing from a computer is no longer supported. Download the package to the PS5 instead.";
const INSTALLING: &CStr = /* i18n */ c"Installing on PS5…";
const SAVE_FAILED: &CStr =
    /* i18n */
    c"Could not save installation progress. No installation was started.";
const SOURCE_CAP: usize = 2400;

unsafe extern "C" {
    fn library_package_waiting() -> bool;
    fn orbit_package_delete_enabled() -> bool;
    fn notify_install(title: *const c_char, installed: bool, cleanup: c_int);
    fn power_installation_failed();
    fn power_download_completed();
    fn package_platform_available(stream: bool) -> bool;
}

fn live(lock: &Lock, receipt: &CStr, id: &CStr) -> Option<*mut Json> {
    package_by_id(record_by_id(lock.state().receipts, receipt)?, id)
}

fn reset_counter(package: *mut Json, key: &CStr, number: u64) {
    remove(package, key);
    unsafe { json::cJSON_AddNumberToObject(package, key.as_ptr(), number as f64) };
}

pub(super) fn result(
    receipt: &CStr,
    id: &CStr,
    state: &CStr,
    message: &CStr,
    progress: Option<&Progress>,
) {
    let lock = Lock::acquire();
    let Some(package) = live(&lock, receipt, id) else {
        return;
    };
    apply_result(&lock, package, state, message, progress);
}

fn apply_result(
    lock: &Lock,
    package: *mut Json,
    state: &CStr,
    message: &CStr,
    progress: Option<&Progress>,
) {
    let previous = text(package, c"state");
    let transition = previous != state || text(package, c"message") != message;
    if previous != state {
        match state.to_bytes() {
            b"error" => unsafe { power_installation_failed() },
            b"installed" => unsafe { power_download_completed() },
            _ => {}
        }
    }
    set(package, c"state", state);
    set(package, c"message", message);
    if let Some(progress) = progress {
        reset_counter(package, c"received", progress.received);
        reset_counter(package, c"total", progress.total);
    }
    // Transfer counters alone do not warrant a durable checkpoint.
    if transition {
        lock.dirty();
    }
}

pub(super) struct Poll {
    receipt: CString,
    id: CString,
    source: CString,
    job: i64,
    stream: bool,
    stamp: super::files::Stamp,
}

impl Poll {
    pub(super) fn capture(record: *const Json, package: *const Json) -> Self {
        Self {
            receipt: text(record, c"id").to_owned(),
            id: text(package, c"id").to_owned(),
            source: receipt_path_with_cap(record, text(package, c"filename"), SOURCE_CAP),
            job: number(package, c"installJob"),
            stream: yes(record, c"stream"),
            stamp: super::files::Stamp::receipt(package),
        }
    }

    // A poll releases the receipts lock for I/O. Never apply a late reply to
    // a replacement job, even if the new package uses the same name.
    fn current(&self, lock: &Lock) -> Option<(*mut Json, *mut Json)> {
        let record = record_by_id(lock.state().receipts, &self.receipt)?;
        let package = package_by_id(record, &self.id)?;
        (text(package, c"state") == c"installing"
            && number(package, c"installJob") == self.job
            && !yes(package, c"reclaim")
            && yes(record, c"stream") == self.stream
            && super::files::Stamp::receipt(package) == self.stamp
            && receipt_path_with_cap(record, text(package, c"filename"), SOURCE_CAP) == self.source)
            .then_some((record, package))
    }
}

pub(super) struct Installer(Reader);

impl Installer {
    pub(super) fn new() -> Self {
        Self(Reader::default())
    }

    fn submit_to_shadowmount(&mut self, record: *const Json, package: *const Json, path: &CStr) {
        let receipt = text(record, c"id");
        let id = text(package, c"id");
        let mut error = [0; 256];
        let mut token = Secret::<33>::EMPTY;
        let mut job = 0;
        let rc = unsafe {
            package_platform_submit(
                path.as_ptr(),
                text(package, c"filename").as_ptr(),
                0,
                &mut job,
                token.0.as_mut_ptr().cast(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if rc != 0 {
            let state = if rc < 0 { c"error" } else { c"unconfirmed" };
            let error = unsafe { CStr::from_ptr(error.as_ptr()) };
            let message = if rc < 0 && !error.is_empty() {
                error
            } else {
                /* i18n */
                c"Could not confirm the ShadowMountPlus request. Check its installation status. The source file was kept."
            };
            result(receipt, id, state, message, None);
            if rc < 0 {
                unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
            }
            return;
        }
        {
            let lock = Lock::acquire();
            if let Some(package) = live(&lock, receipt, id) {
                reset_number(package, c"installJob", job);
                reset_number(package, c"pollErrors", 0);
                lock.dirty();
                orbit_packages_persist_locked();
            }
        }
    }

    pub(super) fn submit(&mut self, record: *const Json, package: *const Json) {
        // A Library move accepted before Install must finish before submitting the package.
        if unsafe { library_package_waiting() } {
            return;
        }
        // A download installing from its link holds ShadowMountPlus's slot.
        if crate::backend::package_stream::streaming() {
            return;
        }
        let receipt = text(record, c"id");
        let id = text(package, c"id");
        // Receipts saved by older versions can still name a computer stream.
        if yes(record, c"stream") {
            result(receipt, id, c"error", NO_STREAM, None);
            return;
        }
        const CHANGED: &CStr = /* i18n */ c"The package or drive changed. Reconnect its original drive and check the downloaded file before installing.";
        // A ShadowMountPlus that installs from a stream is fed the file by
        // Orbit, which frees what the PS5 has installed once the drive runs
        // low: the package needs no second copy's worth of free space.
        if unsafe { package_platform_available(true) } {
            let Some(writable) = writable_package(record, package) else {
                result(receipt, id, c"error", CHANGED, None);
                unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
                return;
            };
            if !checkpoint(receipt, id, true) {
                result(receipt, id, c"error", SAVE_FAILED, None);
                unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
                return;
            }
            if !reclaim_install::start(receipt, id, text(record, c"title"), writable) {
                result(receipt, id, c"error", /* i18n */ c"Could not start the installation. The downloaded package was kept.", None);
                unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
            }
            return;
        }
        let Some(file) = checked_package(record, package) else {
            result(receipt, id, c"error", CHANGED, None);
            unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
            return;
        };
        let path = receipt_path_with_cap(record, text(package, c"filename"), SOURCE_CAP);
        if !checkpoint(receipt, id, false) {
            result(receipt, id, c"error", SAVE_FAILED, None);
            unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
            return;
        }
        self.submit_to_shadowmount(record, package, &path);
        drop(file);
    }

    pub(super) fn poll(&mut self, poll: Poll) -> bool {
        if poll.stream {
            let lock = Lock::acquire();
            if let Some((_, package)) = poll.current(&lock) {
                apply_result(&lock, package, c"error", NO_STREAM, None);
            }
            return false;
        }
        let mut progress = std::mem::MaybeUninit::uninit();
        let rc = unsafe {
            poll_with(
                &mut self.0,
                poll.job,
                false,
                poll.source.as_ptr(),
                progress.as_mut_ptr(),
            )
        };
        let lock = Lock::acquire();
        let Some((record, package)) = poll.current(&lock) else {
            return false;
        };
        if rc != 0 {
            let count = number(package, c"pollErrors").saturating_add(1);
            reset_number(package, c"pollErrors", count);
            if count >= 5 {
                apply_result(&lock, package, c"unconfirmed", /* i18n */ c"Orbit could not confirm installation progress. Check the PS5 home screen, then select Check installation. The package was kept.", None);
            }
            return false;
        }
        reset_number(package, c"pollErrors", 0);
        let progress = unsafe { progress.assume_init() };
        let reported = unsafe { CStr::from_ptr(progress.state.as_ptr()) };
        let mut cleanup = 0;
        let error;
        let (state, message) = if progress.error != 0
            || matches!(
                reported.to_bytes(),
                b"error" | b"failed" | b"cancelled" | b"stopped"
            ) {
            drop(lock);
            let detail = unsafe { CStr::from_ptr(progress.message.as_ptr()) };
            let mut bytes = format!(
                "ShadowMountPlus installation failed (0x{:08x}). ",
                progress.error as u32
            )
            .into_bytes();
            bytes.extend_from_slice(detail.to_bytes());
            error = CString::new(bytes).expect("error from C string");
            (c"error", error.as_c_str())
        } else if reported == c"completed"
            || (reported == c"playable"
                && progress.total > 0
                && progress.received >= progress.total)
        {
            let message = if unsafe { orbit_package_delete_enabled() } {
                // Only the terminal cleanup needs an owned receipt.
                let cleanup_snapshot = super::Document::copy(record);
                drop(lock);
                let deleted = cleanup_snapshot.as_ref().is_some_and(|snapshot| {
                    package_by_id(snapshot.ptr(), &poll.id)
                        .is_some_and(|item| delete_installed(snapshot.ptr(), item))
                });
                if deleted {
                    cleanup = 1;
                    DELETED
                } else {
                    cleanup = 2;
                    /* i18n */
                    c"Installed on PS5. The downloaded package was kept because it changed or could not be deleted."
                }
            } else {
                drop(lock);
                /* i18n */
                c"Installed on PS5. The downloaded package was kept."
            };
            (c"installed", message)
        } else {
            apply_result(&lock, package, c"installing", INSTALLING, Some(&progress));
            return false;
        };
        let lock = Lock::acquire();
        let Some((record, package)) = poll.current(&lock) else {
            return false;
        };
        let title = text(record, c"title").to_owned();
        apply_result(&lock, package, state, message, Some(&progress));
        drop(lock);
        if matches!(state.to_bytes(), b"installed" | b"error") {
            unsafe { notify_install(title.as_ptr(), state == c"installed", cleanup) };
        }
        state == c"installed"
    }
}

fn checkpoint(receipt: &CStr, id: &CStr, reclaim: bool) -> bool {
    let lock = Lock::acquire();
    let Some(package) = live(&lock, receipt, id) else {
        return false;
    };
    remove(package, c"installJob");
    remove(package, c"reclaim");
    remove(package, c"consumed");
    if reclaim {
        unsafe { json::cJSON_AddBoolToObject(package, c"reclaim".as_ptr(), 1) };
    }
    set(package, c"state", c"installing");
    set(package, c"message", INSTALLING);
    super::history_changed();
    // Save before submitting to the PS5 so a restart cannot submit twice.
    orbit_packages_persist_locked() == 0
}
