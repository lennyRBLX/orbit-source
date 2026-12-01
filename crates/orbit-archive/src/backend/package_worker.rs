use std::ffi::{CStr, CString, c_char, c_int};

use super::super::{
    package_platform::{
        Progress, package_platform_poll, package_platform_stream, package_platform_submit,
        stream_header,
    },
    private_state::Secret,
};
use super::{
    Json, Lock, json, number, orbit_packages_persist_locked, receipt_path_with_cap, record_by_id,
    remove, set, text, yes,
};
use super::{
    actions::reset_number,
    files::{HEADER_SIZE, Header, checked_package, delete_installed, package_by_id},
};

pub(super) const DELETED: &CStr = /* i18n */
    c"Installed on PS5. The downloaded package was deleted.";
const STREAMING: &CStr = /* i18n */ c"Installing from your computer. Keep Orbit Zero open.";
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

pub(super) struct Installer {
    stream: Option<(CString, Secret<33>)>,
}

impl Installer {
    pub(super) fn new() -> Self {
        Self { stream: None }
    }

    fn submit_to_shadowmount(
        &mut self,
        record: *const Json,
        package: *const Json,
        path: Option<&CStr>,
        size: i64,
    ) {
        let receipt = text(record, c"id");
        let id = text(package, c"id");
        let mut error = [0; 256];
        let mut token = Secret::<33>::EMPTY;
        let mut job = 0;
        let rc = unsafe {
            package_platform_submit(
                path.map_or(std::ptr::null(), CStr::as_ptr),
                text(package, c"filename").as_ptr(),
                size,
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

        if size > 0 {
            // This capability is never written to the receipt store.
            self.stream = Some((receipt.to_owned(), token));
        }
    }

    pub(super) fn submit(&mut self, record: *const Json, package: *const Json) {
        // A Library move accepted before Install must finish before submitting the package.
        if unsafe { library_package_waiting() } {
            return;
        }
        let receipt = text(record, c"id");
        let id = text(package, c"id");
        if yes(record, c"stream") {
            let url = text(record, c"streamUrl");
            let size = number(package, c"sizeBytes");
            let mut header = [0; HEADER_SIZE];
            let identity = if size >= HEADER_SIZE as i64 && stream_header(url, size, &mut header) {
                Header::parse(&header, size as u64)
            } else {
                None
            };
            let Some(identity) = identity else {
                result(receipt, id, c"error", /* i18n */ c"Could not read the computer package. Keep Orbit Zero open and allow it through your firewall, then try again.", None);
                return;
            };
            if !checkpoint(receipt, id, Some(&identity)) {
                result(receipt, id, c"error", SAVE_FAILED, None);
                return;
            }
            self.submit_to_shadowmount(record, package, None, size);
            return;
        }
        let Some(file) = checked_package(record, package) else {
            result(receipt, id, c"error", /* i18n */ c"The package or drive changed. Reconnect its original drive and check the downloaded file before installing.", None);
            unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
            return;
        };
        let path = receipt_path_with_cap(record, text(package, c"filename"), SOURCE_CAP);
        if !checkpoint(receipt, id, None) {
            result(receipt, id, c"error", SAVE_FAILED, None);
            unsafe { notify_install(text(record, c"title").as_ptr(), false, 0) };
            return;
        }
        self.submit_to_shadowmount(record, package, Some(&path), 0);
        drop(file);
    }

    pub(super) fn poll(&mut self, record: *const Json, package: *const Json) -> bool {
        let receipt = text(record, c"id");
        let id = text(package, c"id");
        let is_stream = yes(record, c"stream");
        let filename = text(package, c"filename");
        let mut full_turn = false;
        let path;
        let source = if is_stream {
            if let Some((current, token)) = self.stream.as_ref()
                && current.as_c_str() == receipt
            {
                full_turn = unsafe {
                    package_platform_stream(
                        text(record, c"streamUrl").as_ptr(),
                        number(package, c"sizeBytes"),
                        token.text().as_ptr(),
                    )
                };
            }
            filename
        } else {
            path = receipt_path_with_cap(record, filename, SOURCE_CAP);
            path.as_c_str()
        };
        let mut progress = std::mem::MaybeUninit::uninit();
        let rc = unsafe {
            package_platform_poll(
                number(package, c"installJob"),
                is_stream,
                source.as_ptr(),
                progress.as_mut_ptr(),
            )
        };
        if rc != 0 {
            if poll_errors(receipt, id, true) >= 5 {
                result(receipt, id, c"unconfirmed", /* i18n */ c"Orbit could not confirm installation progress. Check the PS5 home screen, then select Check installation. The package was kept.", None);
                if is_stream {
                    self.stream = None;
                }
            }
            return false;
        }

        poll_errors(receipt, id, false);
        let progress = unsafe { progress.assume_init() };
        let reported = unsafe { CStr::from_ptr(progress.state.as_ptr()) };
        let mut cleanup = 0;
        let error;
        let (state, message) = if progress.error != 0
            || matches!(
                reported.to_bytes(),
                b"error" | b"failed" | b"cancelled" | b"stopped"
            ) {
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
            let message = if is_stream {
                /* i18n */
                c"Installed on PS5. Your computer copy was kept."
            } else if unsafe { orbit_package_delete_enabled() } {
                if delete_installed(record, package) {
                    cleanup = 1;
                    DELETED
                } else {
                    cleanup = 2;
                    /* i18n */
                    c"Installed on PS5. The downloaded package was kept because it changed or could not be deleted."
                }
            } else {
                /* i18n */
                c"Installed on PS5. The downloaded package was kept."
            };
            (c"installed", message)
        } else {
            (
                c"installing",
                if is_stream { STREAMING } else { INSTALLING },
            )
        };
        result(receipt, id, state, message, Some(&progress));
        if is_stream && state != c"installing" {
            self.stream = None;
        }
        if matches!(state.to_bytes(), b"installed" | b"error") {
            unsafe {
                notify_install(
                    text(record, c"title").as_ptr(),
                    state == c"installed",
                    cleanup,
                )
            };
        }
        state == c"installed" || (full_turn && state == c"installing")
    }
}

fn checkpoint(receipt: &CStr, id: &CStr, header: Option<&Header>) -> bool {
    let lock = Lock::acquire();
    let Some(package) = live(&lock, receipt, id) else {
        return false;
    };
    remove(package, c"installJob");
    set(package, c"state", c"installing");
    if let Some(header) = header {
        set(package, c"message", STREAMING);
        set(package, c"contentId", header.content_id());
        set(package, c"platform", header.platform());
    } else {
        set(package, c"message", INSTALLING);
    }
    // Save before submitting to the PS5 so a restart cannot submit twice.
    orbit_packages_persist_locked() == 0
}

fn poll_errors(receipt: &CStr, id: &CStr, failed: bool) -> i64 {
    let lock = Lock::acquire();
    let Some(package) = live(&lock, receipt, id) else {
        return i64::from(failed);
    };
    let count = if failed {
        number(package, c"pollErrors").saturating_add(1)
    } else {
        0
    };
    reset_number(package, c"pollErrors", count);
    count
}
