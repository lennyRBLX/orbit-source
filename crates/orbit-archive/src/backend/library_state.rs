use std::{
    cell::UnsafeCell,
    ffi::{CStr, c_char, c_int},
    ptr,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread::{self, JoinHandle},
};

use super::{
    json::{self, Json},
    library_projection::Owned,
    library_view::{LibraryLock, monotonic_seconds, orbit_library_load_dismissed},
    library_worker::{self, Claimed},
    release::{set, text},
};

const WORKER_STACK: usize = 1024 * 1024;

#[repr(C)]
pub(super) struct State {
    pub(super) inventory_revision: u64,
    pub(super) games: *const Json,
    pub(super) capabilities: *const Json,
    pub(super) storage: *const Json,
    pub(super) storage_job: *const Json,
    pub(super) action: *const Json,
    pub(super) status: [c_char; 24],
    pub(super) message: [c_char; 256],
    pub(super) version: [c_char; 48],
    pub(super) storage_error: [c_char; 256],
    pub(super) attempted: i64,
    pub(super) checked: i64,
    pub(super) updated: i64,
    pub(super) refreshed: i64,
    pub(super) storage_attempted: i64,
    pub(super) storage_updated: i64,
    pub(super) follow_until: i64,
    pub(super) started: bool,
    pub(super) stopping: bool,
    pub(super) pending: bool,
    pub(super) busy: bool,
    pub(super) storage_pending: bool,
    pub(super) storage_busy: bool,
    pub(super) storage_stale: bool,
    pub(super) monitor_job: bool,
    pub(super) scanning: bool,
    pub(super) measuring: bool,
    pub(super) completion_scan_busy: bool,
    pub(super) has_command: bool,
}

#[repr(C)]
pub(super) struct Snapshot {
    pub(super) games: *const Json,
    pub(super) capabilities: *const Json,
    pub(super) measured: *const Json,
    pub(super) attempted: i64,
    pub(super) refreshed: i64,
    pub(super) storage_attempted: i64,
    pub(super) job_poll_at: i64,
    pub(super) package_check_after: i64,
    pub(super) scan_after: i64,
    pub(super) measure_after: i64,
    pub(super) measure_seen: i64,
    pub(super) follow_until: i64,
    pub(super) follow_next: i64,
    pub(super) drives_checked: i64,
    pub(super) started: bool,
    pub(super) stopping: bool,
    pub(super) command: bool,
    pub(super) pending: bool,
    pub(super) storage_pending: bool,
    pub(super) monitor_job: bool,
    pub(super) idle: bool,
    pub(super) ready: bool,
    pub(super) scan_wanted: bool,
}

#[repr(C)]
pub(super) struct Admission {
    pub(super) caps: *const Json,
    pub(super) previous: *const Json,
    pub(super) result: *const Json,
    pub(super) available: bool,
    pub(super) ready: bool,
    pub(super) idle: bool,
    pub(super) pending: bool,
    pub(super) monitoring: bool,
}

#[derive(Default)]
struct Cache {
    games: Option<Owned>,
    capabilities: Option<Owned>,
    storage: Option<Owned>,
    storage_job: Option<Owned>,
    command: Option<Owned>,
    last_request: Option<Owned>,
    action_result: Option<Owned>,
    measured: Option<Owned>,
}

#[derive(Default)]
struct Work {
    started: bool,
    stopping: bool,
    pending: bool,
    busy: bool,
    storage_pending: bool,
    storage_busy: bool,
    monitor_job: bool,
    completion_scan_busy: bool,
    scan_wanted: bool,
    scanning: bool,
    measuring: bool,
    attempted: i64,
    refreshed: i64,
    storage_attempted: i64,
    job_poll_at: i64,
    package_check_after: i64,
    scan_after: i64,
    measure_after: i64,
    measure_seen: i64,
    follow_until: i64,
    follow_next: i64,
    drives_checked: i64,
}

struct Model {
    inventory_revision: u64,
    cache: Cache,
    work: Work,
    checked: i64,
    updated: i64,
    storage_updated: i64,
    storage_stale: bool,
    status: [c_char; 24],
    message: [c_char; 256],
    version: [c_char; 48],
    storage_error: [c_char; 256],
}

impl Default for Model {
    fn default() -> Self {
        let mut status = [0; 24];
        set(&mut status, b"idle");
        Self {
            inventory_revision: 0,
            cache: Cache::default(),
            work: Work::default(),
            checked: 0,
            updated: 0,
            storage_updated: 0,
            storage_stale: true,
            status,
            message: [0; 256],
            version: [0; 48],
            storage_error: [0; 256],
        }
    }
}

impl Model {
    fn idle(&self) -> bool {
        self.cache.command.is_none()
            && !self.work.monitor_job
            && !self.work.completion_scan_busy
            && !self.work.busy
            && !self.work.storage_busy
            && !self.cache.action_result.as_ref().is_some_and(|action| {
                matches!(
                    action.row().text(c"state").to_bytes(),
                    b"queued" | b"running"
                )
            })
    }

    // Publish under the same Library mutex used by status reads. Polling
    // changes to the job or the checked time do not invalidate inventory.
    fn publish_inventory(&mut self, games: Option<Owned>, capabilities: Option<Owned>) {
        // A failed scan keeps the previous games but can still withdraw capabilities.
        let games_changed = games.is_some()
            && !unsafe { json::same_projection(raw(&self.cache.games), raw(&games)) };
        if games_changed
            || !unsafe { json::same_projection(raw(&self.cache.capabilities), raw(&capabilities)) }
        {
            self.inventory_revision = self.inventory_revision.wrapping_add(1);
        }
        if games_changed {
            self.cache.games = games;
        }
        self.cache.capabilities = capabilities;
    }

    fn publish_measured(&mut self, games: Option<Owned>) {
        if !unsafe { json::same_projection(raw(&self.cache.games), raw(&games)) } {
            self.inventory_revision = self.inventory_revision.wrapping_add(1);
            self.cache.games = games;
        }
        self.checked = wall_time();
        self.updated = self.checked;
        self.work.refreshed = monotonic_seconds();
    }
}

struct Shared(UnsafeCell<Model>);

// All readers and writers hold the Library mutex. The native condition wait
// releases and reacquires that mutex only after each model borrow has ended.
unsafe impl Sync for Shared {}
unsafe impl Send for Shared {}

static MODEL: std::sync::LazyLock<Shared> =
    std::sync::LazyLock::new(|| Shared(UnsafeCell::new(Model::default())));
static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static PACKAGE_INSTALL: AtomicBool = AtomicBool::new(false);
static PACKAGE_STREAM: AtomicBool = AtomicBool::new(false);
/// ShadowMountPlus has answered a capability check since Orbit started.
static PACKAGE_KNOWN: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn orbit_library_wake_locked();
}

unsafe fn inspect<T>(read: impl FnOnce(&Model) -> T) -> T {
    read(unsafe { &*MODEL.0.get() })
}

unsafe fn modify<T>(write: impl FnOnce(&mut Model) -> T) -> T {
    write(unsafe { &mut *MODEL.0.get() })
}

fn raw(value: &Option<Owned>) -> *mut Json {
    value.as_ref().map_or(ptr::null_mut(), Owned::ptr)
}

fn wall_time() -> i64 {
    unsafe { libc::time(ptr::null_mut()) }
}

unsafe fn copy(field: &mut [c_char], value: *const c_char) {
    let value = if value.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(value) }
    };
    set(field, value.to_bytes());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_state_locked() -> State {
    unsafe {
        inspect(|m| State {
            inventory_revision: m.inventory_revision,
            games: raw(&m.cache.games),
            capabilities: raw(&m.cache.capabilities),
            storage: raw(&m.cache.storage),
            storage_job: raw(&m.cache.storage_job),
            action: raw(&m.cache.action_result),
            status: m.status,
            message: m.message,
            version: m.version,
            storage_error: m.storage_error,
            attempted: m.work.attempted,
            checked: m.checked,
            updated: m.updated,
            refreshed: m.work.refreshed,
            storage_attempted: m.work.storage_attempted,
            storage_updated: m.storage_updated,
            follow_until: m.work.follow_until,
            started: m.work.started,
            stopping: m.work.stopping,
            pending: m.work.pending,
            busy: m.work.busy,
            storage_pending: m.work.storage_pending,
            storage_busy: m.work.storage_busy,
            storage_stale: m.storage_stale,
            monitor_job: m.work.monitor_job,
            scanning: m.work.scanning,
            measuring: m.work.measuring,
            completion_scan_busy: m.work.completion_scan_busy,
            has_command: m.cache.command.is_some(),
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_request_locked(storage: bool, at: i64) {
    unsafe {
        modify(|m| {
            let (pending, attempted) = if storage {
                (&mut m.work.storage_pending, &mut m.work.storage_attempted)
            } else {
                (&mut m.work.pending, &mut m.work.attempted)
            };
            *pending = true;
            if at >= 0 {
                *attempted = at;
            }
        });
        orbit_library_wake_locked();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_scan_busy_locked(occupied: bool) {
    unsafe {
        modify(|m| m.work.completion_scan_busy = occupied);
        if !occupied {
            orbit_library_wake_locked();
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_transport_stopping() -> bool {
    let _lock = LibraryLock::acquire();
    unsafe { inspect(|m| m.work.stopping) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_storage_locked(
    next: *mut Json,
    stale: bool,
    error: *const c_char,
) {
    unsafe {
        modify(|m| {
            if let Some(next) = Owned::new(next) {
                m.cache.storage = Some(next);
                m.storage_updated = wall_time();
            }
            m.storage_stale = stale;
            copy(&mut m.storage_error, error);
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_monitoring_locked() -> bool {
    unsafe { inspect(|m| m.work.monitor_job) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_job_locked(
    next: *mut Json,
    active: bool,
    ended: bool,
    poll_at: i64,
) {
    unsafe {
        modify(|m| {
            m.cache.storage_job = Owned::new(next);
            m.work.monitor_job = active;
            m.work.job_poll_at = poll_at;
            if ended {
                m.work.pending = true;
                m.work.storage_pending = true;
            }
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_unknown_job_locked(poll_at: i64, error: *const c_char) {
    unsafe {
        modify(|m| {
            m.work.job_poll_at = poll_at;
            if !error.is_null() {
                copy(&mut m.storage_error, error);
                m.storage_stale = true;
            }
        });
    }
}

unsafe fn replace_text(object: &Owned, name: &CStr, value: *const c_char) {
    let Some(value) = Owned::new(unsafe { json::cJSON_CreateString(value) }) else {
        return;
    };
    if unsafe {
        json::cJSON_ReplaceItemInObjectCaseSensitive(object.ptr(), name.as_ptr(), value.ptr())
    } != 0
    {
        value.into_raw();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_command_result(state: *const c_char, message: *const c_char) {
    let _lock = LibraryLock::acquire();
    unsafe {
        inspect(|m| {
            if let Some(result) = &m.cache.action_result {
                replace_text(result, c"state", state);
                replace_text(result, c"message", message);
            }
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_follow_locked(first: i64, until: i64) {
    unsafe {
        modify(|m| {
            m.work.follow_next = first;
            m.work.follow_until = until;
        });
        orbit_library_wake_locked();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_storage_job_locked() -> *mut Json {
    unsafe { inspect(|m| raw(&m.cache.storage_job)) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_publish_storage_job_locked(next: *mut Json) {
    unsafe { modify(|m| m.cache.storage_job = Owned::new(next)) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_monitor_storage_job_locked() {
    unsafe {
        modify(|m| {
            m.work.monitor_job = true;
            m.work.job_poll_at = 0;
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_replacement_result_locked() -> *mut Json {
    unsafe { inspect(|m| raw(&m.cache.action_result)) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_command_publish_measure_locked(next: *mut Json) {
    unsafe {
        modify(|m| {
            m.publish_measured(Owned::new(next));
            set(&mut m.status, b"ready");
            m.message[0] = 0;
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_mark_drives_locked(appeared: bool, refresh: bool) {
    unsafe {
        modify(|m| {
            m.work.scan_wanted |= appeared;
            m.work.pending |= refresh;
            m.work.storage_pending |= refresh;
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_scan_done_locked() {
    unsafe { modify(|m| m.work.scanning = false) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_refresh_measure_done_locked(
    next: *mut Json,
    keys: *mut Json,
    retry_at: i64,
) {
    unsafe {
        modify(|m| {
            let keys = Owned::new(keys);
            if let Some(next) = Owned::new(next) {
                m.publish_measured(Some(next));
                m.cache.measured = keys;
            } else {
                m.work.measure_after = retry_at;
            }
            m.work.measuring = false;
        });
    }
}

#[unsafe(no_mangle)]
extern "C" fn library_auto_scan() {
    let _lock = LibraryLock::acquire();
    unsafe {
        modify(|m| m.work.scan_wanted = true);
        orbit_library_wake_locked();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_snapshot_locked() -> Snapshot {
    unsafe {
        inspect(|m| Snapshot {
            games: raw(&m.cache.games),
            capabilities: raw(&m.cache.capabilities),
            measured: raw(&m.cache.measured),
            attempted: m.work.attempted,
            refreshed: m.work.refreshed,
            storage_attempted: m.work.storage_attempted,
            job_poll_at: m.work.job_poll_at,
            package_check_after: m.work.package_check_after,
            scan_after: m.work.scan_after,
            measure_after: m.work.measure_after,
            measure_seen: m.work.measure_seen,
            follow_until: m.work.follow_until,
            follow_next: m.work.follow_next,
            drives_checked: m.work.drives_checked,
            started: m.work.started,
            stopping: m.work.stopping,
            command: m.cache.command.is_some(),
            pending: m.work.pending,
            storage_pending: m.work.storage_pending,
            monitor_job: m.work.monitor_job,
            idle: m.idle(),
            ready: text(&m.status) == c"ready",
            scan_wanted: m.work.scan_wanted,
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_follow_locked(next: i64, until: i64) {
    unsafe {
        modify(|m| {
            m.work.pending = true;
            m.work.follow_next = next;
            m.work.follow_until = until;
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_measure_seen_locked(seen: i64) {
    unsafe { modify(|m| m.work.measure_seen = seen) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_take_command_locked() -> *mut Json {
    unsafe {
        modify(|m| {
            m.cache
                .command
                .take()
                .map_or(ptr::null_mut(), Owned::into_raw)
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_start_task_locked(task: Claimed, now: i64, next: i64) {
    unsafe {
        modify(|m| {
            let work = &mut m.work;
            match task {
                Claimed::Inventory => {
                    work.pending = false;
                    work.attempted = now;
                    work.busy = true;
                    work.package_check_after = next;
                }
                Claimed::Storage => {
                    work.storage_pending = false;
                    work.storage_busy = true;
                }
                Claimed::Packages => work.package_check_after = next,
                Claimed::Scan => {
                    work.scan_wanted = false;
                    work.scanning = true;
                    work.scan_after = next;
                }
                Claimed::Measure => {
                    work.measuring = true;
                    work.measure_after = next;
                }
                Claimed::Drives => work.drives_checked = now,
            }
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_finish_storage_locked(
    can_read: bool,
    error: *const c_char,
) {
    unsafe {
        modify(|m| {
            if !can_read {
                m.storage_stale = true;
                copy(&mut m.storage_error, error);
            }
            m.work.storage_busy = false;
        });
    }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_worker_package_flags(install: bool, stream: bool) {
    PACKAGE_INSTALL.store(install, SeqCst);
    PACKAGE_STREAM.store(stream, SeqCst);
    PACKAGE_KNOWN.store(true, SeqCst);
}

/// Whether ShadowMountPlus has told Orbit what it supports yet. Until then the
/// package flags read false only because nothing has answered.
pub(super) fn package_caps_known() -> bool {
    PACKAGE_KNOWN.load(SeqCst)
}

#[unsafe(no_mangle)]
extern "C" fn shadowmount_package_support(stream: bool) -> bool {
    if stream {
        &PACKAGE_STREAM
    } else {
        &PACKAGE_INSTALL
    }
    .load(SeqCst)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_worker_inventory_locked(
    next: *mut Json,
    capabilities: *mut Json,
    version: *const c_char,
    status: *const c_char,
    error: *const c_char,
    job_poll: bool,
    answered: bool,
    can_install: bool,
    can_stream: bool,
) {
    unsafe {
        modify(|m| {
            m.checked = wall_time();
            let games = Owned::new(next);
            if games.is_some() {
                m.updated = m.checked;
                m.work.refreshed = monotonic_seconds();
                copy(&mut m.version, version);
                if job_poll {
                    m.work.storage_pending = true;
                    m.work.storage_attempted = monotonic_seconds();
                }
            }
            m.publish_inventory(games, Owned::new(capabilities));
            if answered {
                orbit_library_worker_package_flags(can_install, can_stream);
            }
            copy(&mut m.status, status);
            copy(&mut m.message, error);
            m.work.busy = false;
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_command_admission_locked() -> Admission {
    unsafe {
        inspect(|m| Admission {
            caps: raw(&m.cache.capabilities),
            previous: raw(&m.cache.last_request),
            result: raw(&m.cache.action_result),
            available: m.work.started && !m.work.stopping,
            ready: text(&m.status) == c"ready",
            idle: m.idle(),
            pending: m.work.completion_scan_busy || m.cache.command.is_some(),
            monitoring: m.work.monitor_job,
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_command_submit_locked(
    input: *mut Json,
    previous: *mut Json,
    result: *mut Json,
) {
    unsafe {
        modify(|m| {
            m.cache.command = Owned::new(input);
            m.cache.last_request = Owned::new(previous);
            m.cache.action_result = Owned::new(result);
        });
        orbit_library_wake_locked();
    }
}

#[unsafe(no_mangle)]
extern "C" fn library_start() -> c_int {
    let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if worker.is_some() {
        return libc::EBUSY;
    }
    orbit_library_load_dismissed();
    let _lock = LibraryLock::acquire();
    unsafe {
        modify(|m| {
            m.work.stopping = false;
            m.work.pending = true;
        });
    }
    match thread::Builder::new()
        .name("library".into())
        .stack_size(WORKER_STACK)
        .spawn(library_worker::run)
    {
        Ok(handle) => {
            *worker = Some(handle);
            unsafe { modify(|m| m.work.started = true) };
            0
        }
        Err(error) => error.raw_os_error().unwrap_or(libc::EAGAIN),
    }
}

#[unsafe(no_mangle)]
extern "C" fn library_stop() {
    let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    {
        let _lock = LibraryLock::acquire();
        unsafe {
            modify(|m| m.work.stopping = true);
            orbit_library_wake_locked();
        }
    }
    if let Some(worker) = worker.take() {
        let _ = worker.join();
    }
    // A status request admitted before shutdown can still be finishing.
    let _lock = LibraryLock::acquire();
    unsafe {
        modify(|m| {
            m.work.started = false;
            m.inventory_revision = m.inventory_revision.wrapping_add(1);
            m.cache = Cache::default();
        });
    }
}
