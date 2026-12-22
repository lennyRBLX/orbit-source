use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::Mutex,
    thread::{self, JoinHandle},
};

use super::super::extract::copy_text;
use super::{
    CHAIN_KEY, Document, Json, Lock, OrbitLock, add_bool, add_number, array, copy_field, job_find,
    json, number, orbit_package_job_receipt, orbit_package_store, orbit_packages_persist_locked,
    package_platform_available, packages_completed, prune_history, record_by_id, record_by_origin,
    records, release_download_title, release_text, remove, set, text, yes,
};

const STACK: usize = 1024 * 1024;
static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

unsafe extern "C" {
    fn orbit_package_wait_locked();
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn cJSON_GetArrayItem(array: *const Json, index: c_int) -> *mut Json;
    fn orbit_transfer_stream_install_locked(job: *const c_void) -> bool;
}

fn install_checked(record: *mut Json) {
    if !yes(record, c"autoInstall") || !text(record, CHAIN_KEY).is_empty() {
        return;
    }
    remove(record, c"autoInstall");
    if text(record, c"state") != c"ready" {
        return;
    }
    for package in array(record, c"packages").filter(|&package| text(package, c"state") == c"ready")
    {
        if unsafe { package_platform_available(false) } {
            set(package, c"state", c"queued");
            set(package, c"message", c"Waiting to install…");
        } else {
            set(package, c"state", c"error");
            set(package, c"message", c"Enable the local API on a ShadowMountPlus version that supports package installation.");
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_auto_install(origin: *const c_char, after: *const c_char) {
    let origin = unsafe { CStr::from_ptr(origin) };
    let after = unsafe { CStr::from_ptr(after) };
    let lock = Lock::acquire();
    let state = lock.state();
    if state.receipts.is_null() || state.broken || state.stopping {
        return;
    }
    let Some(record) = record_by_origin(state.receipts, origin) else {
        return;
    };
    let status = text(record, c"state");
    if yes(record, c"autoInstall")
        || !matches!(status.to_bytes(), b"checking" | b"ready")
        || array(record, c"packages").any(|package| text(package, c"state") != c"ready")
    {
        return;
    }
    add_bool(record, c"autoInstall", true);
    if !after.is_empty() {
        set(record, CHAIN_KEY, after);
    }
    if text(record, c"shadowMount") == c"available" {
        remove(record, c"autoScan");
        add_bool(record, c"autoScan", true);
        set(record, c"shadowMount", c"pending");
    }
    if status == c"ready" {
        install_checked(record);
    }
    lock.dirty();
    lock.wake();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dependency {
    Ready,
    Waiting,
    Blocked,
}

fn receipt_dependency(prior: *const Json) -> Dependency {
    let mut remaining = false;
    let automatic = yes(prior, c"autoInstall");
    for package in array(prior, c"packages") {
        let status = text(package, c"state");
        if matches!(status.to_bytes(), b"error" | b"blocked") || (!automatic && status == c"ready")
        {
            return Dependency::Blocked;
        }
        remaining |= status != c"installed";
    }
    let status = text(prior, c"state");
    let mount = text(prior, c"shadowMount");
    if status == c"error"
        || matches!(
            mount.to_bytes(),
            b"available" | b"unavailable" | b"unconfirmed"
        )
    {
        Dependency::Blocked
    } else if status == c"checking"
        || remaining
        || matches!(mount.to_bytes(), b"pending" | b"requested")
    {
        Dependency::Waiting
    } else {
        Dependency::Ready
    }
}

fn message(before: &[u8], title: &CStr, after: &[u8]) -> CString {
    let mut message = Vec::with_capacity(before.len() + title.count_bytes() + after.len());
    message.extend_from_slice(before);
    message.extend_from_slice(title.to_bytes());
    message.extend_from_slice(after);
    CString::new(message).expect("message contains no NUL")
}

/// Where the item `after` stands for a chained installation. Both locks must be held.
fn chain_verdict(receipts: *mut Json, after: &CStr, title: &mut [c_char; 512]) -> Dependency {
    let job = unsafe { job_find(after.as_ptr()) };
    if let Some(prior) = record_by_origin(receipts, after) {
        unsafe {
            copy_text(
                title.as_mut_ptr(),
                title.len(),
                text(prior, c"title").to_bytes(),
            )
        };
        receipt_dependency(prior)
    } else if !job.is_null() {
        let facts = unsafe { orbit_package_job_receipt(job) };
        unsafe { release_download_title(facts.release, title.as_mut_ptr(), title.len()) };
        let status = unsafe { CStr::from_ptr(facts.status) };
        let streamed = unsafe { orbit_transfer_stream_install_locked(job) };
        match status.to_bytes() {
            b"cancelled" | b"error" | b"failed" => Dependency::Blocked,
            // A package installed from its link leaves no receipt behind.
            b"complete" if streamed => Dependency::Ready,
            _ => Dependency::Waiting,
        }
    } else {
        Dependency::Ready
    }
}

/// Where the chained item `after` stands, with its title.
pub(crate) fn dependency(after: &CStr) -> (Dependency, CString) {
    let _orbit = OrbitLock::acquire();
    let lock = Lock::acquire();
    let state = lock.state();
    let mut title = [0; 512];
    let verdict = if state.receipts.is_null() {
        Dependency::Ready
    } else {
        chain_verdict(state.receipts, after, &mut title)
    };
    (verdict, release_text(&title).to_owned())
}

/// Whether the package installer has a submission in ShadowMountPlus's slot.
pub(crate) fn packages_installing() -> bool {
    let lock = Lock::acquire();
    let state = lock.state();
    !state.receipts.is_null()
        && records(state.receipts).any(|record| {
            array(record, c"packages").any(|package| {
                text(package, c"state") == c"installing"
            })
        })
}

fn advance_chains() {
    let _orbit = OrbitLock::acquire();
    let lock = Lock::acquire();
    let state = lock.state();
    if state.receipts.is_null() || state.broken || state.stopping {
        return;
    }
    for record in records(state.receipts) {
        let after = text(record, CHAIN_KEY);
        if !yes(record, c"autoInstall") || after.is_empty() || text(record, c"state") != c"ready" {
            continue;
        }
        let mut title = [0; 512];
        let verdict = chain_verdict(state.receipts, after, &mut title);
        let title = release_text(&title);
        match verdict {
            Dependency::Ready => {
                remove(record, CHAIN_KEY);
                set(record, c"chain", c"");
                set(record, c"chainTitle", c"");
                set(record, c"message", c"");
                install_checked(record);
            }
            Dependency::Blocked => {
                remove(record, c"autoInstall");
                set(record, c"chain", c"blocked");
                set(record, c"chainTitle", title);
                set(
                    record,
                    c"message",
                    &message(b"Install ", title, b" first, then select Install."),
                );
            }
            Dependency::Waiting => {
                if text(record, c"chain") == c"waiting" && text(record, c"chainTitle") == title {
                    continue;
                }
                set(record, c"chain", c"waiting");
                set(record, c"chainTitle", title);
                set(
                    record,
                    c"message",
                    &message(b"Installs after ", title, b"."),
                );
            }
        }
        lock.dirty();
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Inspect,
    Submit,
    Poll,
    Scan,
}

struct Selection {
    record: *mut Json,
    package: Option<*mut Json>,
    operation: Operation,
}

impl Selection {
    fn snapshot(self) -> Option<Work> {
        if let Operation::Poll = self.operation {
            let package = self.package?;
            if !yes(package, c"reclaim") {
                return Some(Work::Poll(super::worker::Poll::capture(
                    self.record,
                    package,
                )));
            }
        }
        let record = Document::copy(self.record)?;
        let package = if let Some(package) = self.package {
            let id = text(package, c"id");
            Some(array(record.ptr(), c"packages").find(|&package| text(package, c"id") == id)?)
        } else {
            None
        };
        Some(match self.operation {
            Operation::Inspect => Work::Inspect(record),
            Operation::Scan => Work::Scan(record),
            Operation::Submit => Work::Submit(record, package?),
            Operation::Poll => Work::Reclaim(record, package?),
        })
    }
}

enum Work {
    Inspect(Document),
    Scan(Document),
    Submit(Document, *mut Json),
    Reclaim(Document, *mut Json),
    Poll(super::worker::Poll),
}

fn select(receipts: *mut Json, cursor: &mut u32, now: i64) -> Option<Selection> {
    // ShadowMountPlus has one installation slot. Poll the current job before submitting another.
    for record in records(receipts) {
        if let Some(package) =
            array(record, c"packages").find(|&package| text(package, c"state") == c"installing")
        {
            return Some(Selection {
                record,
                package: Some(package),
                operation: Operation::Poll,
            });
        }
    }
    let count = unsafe { json::cJSON_GetArraySize(receipts) } as u32;
    if count == 0 {
        return None;
    }
    let mut record = unsafe { cJSON_GetArrayItem(receipts, (*cursor % count) as c_int) };
    for _ in 0..count {
        if record.is_null() {
            return None;
        }
        let row = record;
        let next = unsafe { (*row).next };
        record = if next.is_null() {
            unsafe { (*receipts).child.cast_mut() }
        } else {
            next.cast_mut()
        };
        *cursor = cursor.wrapping_add(1);
        if yes(row, c"removingFiles") {
            continue;
        }
        if let Some(package) =
            array(row, c"packages").find(|&package| text(package, c"state") == c"queued")
        {
            return Some(Selection {
                record: row,
                package: Some(package),
                operation: Operation::Submit,
            });
        }
        if text(row, c"state") == c"checking" {
            return Some(Selection {
                record: row,
                package: None,
                operation: Operation::Inspect,
            });
        }
        if matches!(
            text(row, c"shadowMount").to_bytes(),
            b"pending" | b"requested"
        ) && now >= number(row, c"scanAfter")
        {
            return Some(Selection {
                record: row,
                package: None,
                operation: Operation::Scan,
            });
        }
    }
    None
}

fn update_inspection(copy: *mut Json) -> bool {
    let lock = Lock::acquire();
    let Some(live) = record_by_id(lock.state().receipts, text(copy, c"id")) else {
        return false;
    };
    for name in [c"device", c"inode", c"state", c"message", c"shadowMount"] {
        set(live, name, text(copy, name));
    }
    for name in [c"mountTargets", c"packages", c"verifications"] {
        copy_field(live, name, copy);
    }
    install_checked(live);
    lock.dirty();
    text(live, c"state") != c"checking"
}

fn update_scan(copy: *mut Json) {
    let lock = Lock::acquire();
    if let Some(live) = record_by_id(lock.state().receipts, text(copy, c"id"))
        && !yes(live, c"removingFiles")
        && text(live, c"state") == text(copy, c"state")
        && number(live, c"scanRevision") == number(copy, c"scanRevision")
    {
        set(live, c"shadowMount", text(copy, c"shadowMount"));
        set(
            live,
            c"shadowMountMessage",
            text(copy, c"shadowMountMessage"),
        );
        remove(live, c"scanAfter");
        add_number(live, c"scanAfter", number(copy, c"scanAfter"));
        copy_field(live, c"mountTargets", copy);
        lock.dirty();
    }
}

impl Work {
    fn run(self, installer: &mut super::worker::Installer) -> bool {
        match self {
            Self::Inspect(record) => {
                super::tree::inspect(record.ptr());
                return update_inspection(record.ptr());
            }
            Self::Submit(record, package) => installer.submit(record.ptr(), package),
            Self::Poll(poll) => return installer.poll(poll),
            Self::Reclaim(record, package) => {
                if !super::reclaim_install::running(text(record.ptr(), c"id"), text(package, c"id"))
                {
                    super::reclaim_install::recover(record.ptr(), package);
                }
            }
            Self::Scan(record) => {
                super::scan::scan(record.ptr());
                update_scan(record.ptr());
            }
        }
        false
    }
}

fn worker() {
    let mut cursor = 0;
    let mut installer = super::worker::Installer::new();
    let mut pruned = 0;
    loop {
        prune_history(&mut pruned);
        advance_chains();
        let work = {
            let lock = Lock::acquire();
            let state = lock.state();
            if state.stopping {
                if state.dirty {
                    orbit_packages_persist_locked();
                }
                break;
            }
            let now = unsafe { libc::time(ptr::null_mut()) };
            let selected = select(state.receipts, &mut cursor, now);
            if state.dirty {
                orbit_packages_persist_locked();
            }
            selected.and_then(Selection::snapshot)
        };
        let continue_work = work.is_some_and(|work| work.run(&mut installer));
        let lock = Lock::acquire();
        let state = lock.state();
        if state.dirty {
            orbit_packages_persist_locked();
        }
        if !state.stopping && !continue_work {
            unsafe { orbit_package_wait_locked() };
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn packages_start() -> c_int {
    let result = {
        let _lock = Lock::acquire();
        let thread = thread::Builder::new().stack_size(STACK).spawn(worker);
        unsafe { ptr::addr_of_mut!(orbit_package_store.started).write(thread.is_ok()) };
        match thread {
            Ok(thread) => {
                *WORKER
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(thread);
                0
            }
            Err(error) => error.raw_os_error().unwrap_or(libc::EAGAIN),
        }
    };

    // Restore receipts for completed Store jobs written before their receipt existed.
    let _orbit = OrbitLock::acquire();
    for index in 0..unsafe { orbit_queue_action_count() } {
        let job = unsafe { orbit_queue_action_at(index) };
        let facts = unsafe { orbit_package_job_receipt(job) };
        if unsafe { CStr::from_ptr(facts.status) } == c"complete" {
            unsafe { packages_completed(job, facts.id, facts.output, false) };
        }
    }
    result
}

#[unsafe(no_mangle)]
extern "C" fn packages_stop() {
    let thread = {
        let lock = Lock::acquire();
        unsafe { ptr::addr_of_mut!(orbit_package_store.stopping).write(true) };
        lock.wake();
        WORKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    };
    if let Some(thread) = thread {
        let _ = thread.join();
    }
    super::reclaim_install::join();
    let _lock = Lock::acquire();
    unsafe { ptr::addr_of_mut!(orbit_package_store.started).write(false) };
}
