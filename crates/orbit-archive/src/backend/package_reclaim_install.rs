//! "Install on PS5" for a downloaded package: stream the file to the PS5
//! installer through ShadowMountPlus and free the parts it has already
//! installed once the drive runs low (`package_reclaim`). The installation
//! runs on its own thread; the package worker only watches it.

use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::super::package_reclaim::{Config, DriveSpace, Reclaim};
use super::super::package_stream::{self, Host, Outcome, Turn};
use super::files::{Writable, consumed_name};
use super::{Lock, add_bool, json, orbit_packages_persist_locked, record_by_id, remove, set, text};

pub(super) const INSTALLING: &CStr = /* i18n */ c"Installing on PS5…";
const FREEING: &CStr =
    /* i18n */
    c"Installing on PS5. Orbit frees parts of the downloaded package the PS5 has installed to make room.";
const INSTALLED_KEPT: &CStr = /* i18n */ c"Installed on PS5. The downloaded package was kept.";
const INSTALLED_DELETED: &CStr =
    /* i18n */
    c"Installed on PS5. The downloaded package was deleted.";
const INSTALLED_USED: &CStr =
    /* i18n */
    c"Installed on PS5. The downloaded package was used to make room and removed.";
const KEPT: &CStr = /* i18n */ c"The downloaded package was kept.";
const USED: &CStr =
    /* i18n */
    c"Part of the downloaded package was already freed to make room, so Orbit removed the rest. Download it again: installing from its link needs no extra space.";

unsafe extern "C" {
    fn orbit_package_delete_enabled() -> bool;
    fn notify_install(title: *const c_char, installed: bool, cleanup: c_int);
    fn power_installation_failed();
    fn power_download_completed();
}

/// The package being installed by `run`, as (receipt, package id).
static RUNNING: Mutex<Option<(CString, CString)>> = Mutex::new(None);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Whether this package's installation thread is running.
pub(super) fn running(receipt: &CStr, id: &CStr) -> bool {
    RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|(r, i)| r.as_c_str() == receipt && i.as_c_str() == id)
}

/// Wait for the installation thread after Orbit asked it to stop.
pub(super) fn join() {
    let thread = THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

struct PackageHost {
    receipt: CString,
    id: CString,
    total: i64,
    /// Parts of the package have been freed.
    freeing: Arc<AtomicBool>,
}

impl Host for PackageHost {
    fn stopped(&self) -> bool {
        Lock::acquire().state().stopping
    }

    fn progress(&self, served: i64, phase: &CStr) {
        let lock = Lock::acquire();
        let Some(package) = live(&lock, &self.receipt, &self.id) else {
            return;
        };
        let phase = if phase.is_empty() {
            INSTALLING
        } else if phase == INSTALLING && self.freeing.load(Ordering::Relaxed) {
            FREEING
        } else {
            phase
        };
        if text(package, c"message") != phase {
            set(package, c"message", phase);
            lock.dirty();
        }
        for (key, value) in [(c"received", served), (c"total", self.total)] {
            remove(package, key);
            unsafe { json::cJSON_AddNumberToObject(package, key.as_ptr(), value as f64) };
        }
    }
}

fn live(lock: &Lock, receipt: &CStr, id: &CStr) -> Option<*mut super::Json> {
    super::files::package_by_id(record_by_id(lock.state().receipts, receipt)?, id)
}

/// Record the end of the installation.
fn finish(receipt: &CStr, id: &CStr, state: &CStr, message: &CStr) {
    let lock = Lock::acquire();
    let Some(package) = live(&lock, receipt, id) else {
        return;
    };
    match state.to_bytes() {
        b"installed" => unsafe { power_download_completed() },
        _ => unsafe { power_installation_failed() },
    }
    set(package, c"state", state);
    set(package, c"message", message);
    remove(package, c"reclaim");
    lock.dirty();
    orbit_packages_persist_locked();
    lock.wake();
}

/// Mark the package as used before the first part of it is freed.
fn mark_consumed(receipt: &CStr, id: &CStr) -> bool {
    let lock = Lock::acquire();
    let Some(package) = live(&lock, receipt, id) else {
        return false;
    };
    remove(package, c"consumed");
    add_bool(package, c"consumed", true);
    lock.dirty();
    orbit_packages_persist_locked() == 0
}

/// Start installing `writable` in the background. The package is already
/// marked installing.
pub(super) fn start(receipt: &CStr, id: &CStr, title: &CStr, writable: Writable) -> bool {
    let mut running = RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if running.is_some() {
        return false;
    }
    let (receipt, id, title) = (receipt.to_owned(), id.to_owned(), title.to_owned());
    *running = Some((receipt.clone(), id.clone()));
    drop(running);
    let spawned = std::thread::Builder::new()
        .name("orbit-pkg-reclaim".into())
        .stack_size(512 * 1024)
        .spawn({
            let (receipt, id) = (receipt.clone(), id.clone());
            move || {
                run(&receipt, &id, &title, writable);
                *RUNNING
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                Lock::acquire().wake();
            }
        });
    match spawned {
        Ok(thread) => {
            let previous = THREAD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .replace(thread);
            if let Some(previous) = previous {
                let _ = previous.join();
            }
            true
        }
        Err(_) => {
            *RUNNING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            false
        }
    }
}

fn run(receipt: &CStr, id: &CStr, title: &CStr, writable: Writable) {
    let Writable {
        file,
        parent,
        name,
        size,
        inode,
    } = writable;
    let host = PackageHost {
        receipt: receipt.to_owned(),
        id: id.to_owned(),
        total: size,
        freeing: Arc::new(AtomicBool::new(false)),
    };
    let Some(turn) = Turn::take(&host, true) else {
        return;
    };
    let fd = file.as_raw_fd();
    let rename_parent = parent.as_raw_fd();
    let (marked_receipt, marked_id, original) = (receipt.to_owned(), id.to_owned(), name.clone());
    let freeing = Arc::clone(&host.freeing);
    let source = Reclaim::new(
        file,
        size,
        Config::DEFAULT,
        DriveSpace(fd),
        Box::new(move || {
            // Saved first, so a restart cleans up rather than offering a
            // package that is no longer whole.
            if !mark_consumed(&marked_receipt, &marked_id) {
                return false;
            }
            let consumed = consumed_name(&original);
            let renamed = super::fs::rename(rename_parent, &original, rename_parent, &consumed)
                .is_ok()
                && super::fs::sync(rename_parent).is_ok();
            freeing.store(renamed, Ordering::Relaxed);
            renamed
        }),
    );
    let Some(mut source) = source else {
        finish(
            receipt,
            id,
            c"error",
            c"Could not prepare the package for installation.",
        );
        return;
    };
    let display = name
        .to_bytes()
        .rsplit(|&byte| byte == b'/')
        .next()
        .map_or(name.clone(), |base| CString::new(base).unwrap_or_default());
    let outcome = package_stream::serve(&host, &mut source, &display, size, INSTALLING);
    drop(turn);
    let consumed = source.consumed();
    drop(source);
    let parent_fd = parent.as_raw_fd();
    let remove_used = || {
        let consumed = consumed_name(&name);
        let _ = super::fs::unlink(parent_fd, &consumed, false);
    };
    match outcome {
        Outcome::Installed => {
            let (message, cleanup) = if consumed {
                remove_used();
                (INSTALLED_USED, 1)
            } else if unsafe { orbit_package_delete_enabled() } {
                // Delete only the file that was installed.
                let same = super::fs::metadata(parent_fd, Some(&name))
                    .is_ok_and(|stat| stat.inode == inode);
                if same && super::fs::unlink(parent_fd, &name, false).is_ok() {
                    (INSTALLED_DELETED, 1)
                } else {
                    (INSTALLED_KEPT, 2)
                }
            } else {
                (INSTALLED_KEPT, 0)
            };
            finish(receipt, id, c"installed", message);
            unsafe { notify_install(title.as_ptr(), true, cleanup) };
        }
        // Orbit is stopping: the next start finds the package installing
        // without this thread and cleans up.
        Outcome::Stopped if host.stopped() => {}
        Outcome::Stopped => {
            if consumed {
                remove_used();
            }
            let message = failure(b"The installation was stopped.", consumed);
            finish(
                receipt,
                id,
                if consumed { c"blocked" } else { c"error" },
                &message,
            );
            unsafe { notify_install(title.as_ptr(), false, 0) };
        }
        Outcome::Failed(reason) | Outcome::Interrupted(reason) | Outcome::Source(reason) => {
            if consumed {
                remove_used();
            }
            let message = failure(&reason, consumed);
            finish(
                receipt,
                id,
                if consumed { c"blocked" } else { c"error" },
                &message,
            );
            unsafe { notify_install(title.as_ptr(), false, 0) };
        }
    }
}

/// The installer's reason, then what became of the downloaded package.
fn failure(reason: &[u8], consumed: bool) -> CString {
    let mut message = reason.to_vec();
    if !message.is_empty() && !message.ends_with(b".") {
        message.push(b'.');
    }
    if !message.is_empty() {
        message.push(b' ');
    }
    message.extend_from_slice(if consumed { USED } else { KEPT }.to_bytes());
    message.retain(|&byte| byte != 0);
    CString::new(message).unwrap_or_default()
}

/// The package was installing when Orbit last stopped. Clean up after it.
pub(super) fn recover(record: *const super::Json, package: *const super::Json) {
    let receipt = text(record, c"id");
    let id = text(package, c"id");
    let consumed =
        super::files::remove_consumed(record, package) || super::yes(package, c"consumed");
    let message = if consumed {
        failure(b"The installation was interrupted.", true)
    } else {
        failure(
            b"The installation was interrupted. Select Install on PS5 to try again.",
            false,
        )
    };
    finish(
        receipt,
        id,
        if consumed { c"blocked" } else { c"error" },
        &message,
    );
}
