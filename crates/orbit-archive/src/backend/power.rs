use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::Write,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{
    extract::copy_text,
    json::{self, Json},
    state_lock::OrbitLock,
};

const CLIENT_SLOTS: usize = 16;
const OWNER_CAP: usize = 65;
const JOB_ID_CAP: usize = 24;
const SAVE_ERROR: (c_int, &CStr) = (503, c"Could not save the setting.");
const CLIENTS_FULL: (c_int, &CStr) = (409, c"Too many computers are reporting active downloads.");
const INVALID_WORK: (c_int, &CStr) = (400, c"Invalid computer download status.");

type Error = (c_int, &'static CStr);
type Time = libc::time_t;

#[repr(C)]
struct NativeSettings {
    selected: *const c_char,
    holds: *const [[c_char; OWNER_CAP]; CLIENT_SLOTS],
    enabled: bool,
    receiver_active: bool,
    files_storage_busy: bool,
    library_storage_busy: bool,
}

#[repr(C)]
struct NativeJob {
    id: *const c_char,
    status: *const c_char,
    history_removing: bool,
}

unsafe extern "C" {
    fn orbit_power_keep_awake(busy: bool);
    fn job_active(job: *const c_void) -> bool;
    fn orbit_power_read_locked() -> NativeSettings;
    fn orbit_power_job_locked(job: *const c_void) -> NativeJob;
    fn orbit_power_set_preference_locked(enabled: bool, selected: *const c_char);
    fn orbit_power_set_hold_locked(index: usize, owner: *const c_char);
    fn orbit_power_stop_locked();
    fn orbit_power_test_mode() -> bool;
    fn orbit_power_platform_available() -> bool;
    fn orbit_power_platform_shutdown() -> bool;
    fn orbit_queue_stopping() -> bool;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_state_wake_workers_locked();
    fn state_save_locked() -> c_int;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn links_busy() -> bool;
    fn space_busy() -> bool;
    fn packages_status() -> *mut Json;
    fn files_status() -> *mut Json;
    fn updates_status() -> *mut Json;
    fn browser_status() -> *mut Json;
    fn orbit_is_stopping() -> bool;
    fn orbit_request_stop();
    fn notify_shutdown(failed: bool);
}

struct Settings<'a> {
    selected: &'a CStr,
    holds: &'a [[c_char; OWNER_CAP]; CLIENT_SLOTS],
    native: NativeSettings,
}

impl<'a> Settings<'a> {
    fn read(_lock: &'a OrbitLock) -> Self {
        let native = unsafe { orbit_power_read_locked() };
        Self {
            selected: unsafe { CStr::from_ptr(native.selected) },
            holds: unsafe { &*native.holds },
            native,
        }
    }

    fn holds(&self) -> impl Iterator<Item = &CStr> {
        self.holds
            .iter()
            .map(|owner| unsafe { CStr::from_ptr(owner.as_ptr()) })
    }

    fn storage_busy(&self) -> bool {
        self.native.receiver_active
            || self.native.files_storage_busy
            || self.native.library_storage_busy
    }
}

fn selected_status<'a>(_lock: &'a OrbitLock, id: &CStr) -> Option<&'a CStr> {
    let job = unsafe { job_find(id.as_ptr()) };
    if job.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(orbit_power_job_locked(job).status) })
}

fn queue_busy(_lock: &OrbitLock) -> bool {
    (0..unsafe { orbit_queue_action_count() }).any(|index| {
        let job = unsafe { orbit_power_job_locked(orbit_queue_action_at(index)) };
        job.history_removing
            || (unsafe { *job.id } != 0
                && !matches!(
                    unsafe { CStr::from_ptr(job.status) }.to_bytes(),
                    b"complete" | b"cancelled"
                ))
    })
}

static COMPLETED: AtomicU64 = AtomicU64::new(0);
static INSTALL_FAILURES: AtomicU64 = AtomicU64::new(0);
static SCHEDULE: Mutex<Schedule> = Mutex::new(Schedule::new());

struct Client {
    owner: Option<CString>,
    busy: bool,
    completed: c_int,
}

struct Schedule {
    baseline: u64,
    failure_baseline: u64,
    armed: bool,
    requested: bool,
    deadline: Option<Time>,
    requests: u32,
    request_epoch: u64,
    failure: &'static CStr,
    clients: [Client; CLIENT_SLOTS],
}

#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Wait,
    Announce,
    Stop,
}

impl Schedule {
    const fn new() -> Self {
        Self {
            baseline: 0,
            failure_baseline: 0,
            armed: false,
            requested: false,
            deadline: None,
            requests: 0,
            request_epoch: 0,
            failure: c"",
            clients: [const {
                Client {
                    owner: None,
                    busy: false,
                    completed: 0,
                }
            }; CLIENT_SLOTS],
        }
    }

    fn begin_request(&mut self) {
        self.requests = self.requests.wrapping_add(1);
        self.request_epoch = self.request_epoch.wrapping_add(1);
    }

    fn end_request(&mut self) {
        self.requests = self.requests.saturating_sub(1);
    }

    fn request_intervened(&self, before: u64) -> bool {
        self.requests != 0 || self.request_epoch != before
    }

    fn phase(&self, enabled: bool) -> &'static CStr {
        if self.requested {
            c"stopping"
        } else if !enabled {
            c"off"
        } else if self.deadline.is_some() {
            c"countdown"
        } else {
            c"waiting"
        }
    }

    fn countdown(&mut self, ready: bool, now: Time, grace: impl FnOnce() -> Time) -> Effect {
        if !ready {
            self.deadline = None;
            return Effect::Wait;
        }
        match self.deadline {
            None => {
                self.deadline = Some(now + grace());
                Effect::Announce
            }
            Some(deadline) if now >= deadline => {
                self.requested = true;
                Effect::Stop
            }
            Some(_) => Effect::Wait,
        }
    }

    fn client_slot(&self, owner: &CStr) -> Option<(usize, bool)> {
        self.clients
            .iter()
            .position(|client| client.owner.as_deref() == Some(owner))
            .map(|index| (index, true))
            .or_else(|| {
                self.clients
                    .iter()
                    .position(|client| !client.busy)
                    .map(|index| (index, false))
            })
    }
}

// Acquire orbit.mutex first where a power transition also checks or updates native state.
fn schedule() -> MutexGuard<'static, Schedule> {
    SCHEDULE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn monotonic_seconds() -> Time {
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock) };
    clock.tv_sec
}

fn grace() -> Time {
    if unsafe { orbit_power_test_mode() }
        && std::env::var_os("ORBIT_TEST_POWER_GRACE").as_deref() == Some("1".as_ref())
    {
        1
    } else {
        60
    }
}

#[unsafe(no_mangle)]
extern "C" fn power_available() -> bool {
    unsafe { orbit_power_test_mode() || orbit_power_platform_available() }
}

#[unsafe(no_mangle)]
extern "C" fn power_download_completed() {
    COMPLETED.fetch_add(1, Ordering::SeqCst);
}

#[unsafe(no_mangle)]
extern "C" fn power_installation_failed() {
    INSTALL_FAILURES.fetch_add(1, Ordering::SeqCst);
}

#[unsafe(no_mangle)]
extern "C" fn power_request_begin() -> bool {
    let _orbit = OrbitLock::acquire();
    let mut schedule = schedule();
    if unsafe { orbit_queue_stopping() } || schedule.requested {
        return false;
    }
    schedule.begin_request();
    true
}

#[unsafe(no_mangle)]
extern "C" fn power_request_end() {
    schedule().end_request();
}

#[unsafe(no_mangle)]
extern "C" fn power_status() -> *mut Json {
    let available = power_available();
    let orbit = OrbitLock::acquire();
    let schedule = schedule();
    let settings = Settings::read(&orbit);
    let seconds = schedule.deadline.map_or(0, |deadline| {
        deadline.saturating_sub(monotonic_seconds()).max(0)
    });
    let body = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::cJSON_AddBoolToObject(body, c"available".as_ptr(), available.into());
        json::cJSON_AddBoolToObject(body, c"enabled".as_ptr(), settings.native.enabled.into());
        json::cJSON_AddBoolToObject(body, c"armed".as_ptr(), schedule.armed.into());
        json::add_text(body, c"jobId", settings.selected);
        json::add_text(body, c"error", schedule.failure);
        json::cJSON_AddNumberToObject(body, c"seconds".as_ptr(), seconds as f64);
        json::add_text(body, c"state", schedule.phase(settings.native.enabled));
    }
    body
}

unsafe fn member(input: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(input, key.as_ptr()) }
}

fn boolean(value: *const Json) -> Option<bool> {
    if unsafe { json::cJSON_IsTrue(value) } != 0 {
        Some(true)
    } else if unsafe { json::cJSON_IsFalse(value) } != 0 {
        Some(false)
    } else {
        None
    }
}

fn set_preference(enabled: bool, id: &CStr) -> Result<(), Error> {
    if id.count_bytes() >= JOB_ID_CAP {
        return Err((400, c"Choose when to shut down the PS5."));
    }
    if enabled && !power_available() {
        return Err((409, c"Automatic shutdown is unavailable on this PS5."));
    }
    let orbit = OrbitLock::acquire();
    let mut schedule = schedule();
    if unsafe { orbit_queue_stopping() } || schedule.requested {
        return Err((409, c"Orbit is stopping."));
    }
    let armed = if id.is_empty() {
        false
    } else {
        match selected_status(&orbit, id) {
            None => return Err((409, c"Choose a download that is still in Downloads.")),
            Some(status) if status == c"cancelled" => {
                return Err((409, c"Choose a download that is still in Downloads."));
            }
            Some(status) => status == c"complete",
        }
    };

    let settings = Settings::read(&orbit);
    let previous = settings.native.enabled;
    let previous_job = settings.selected.to_owned();
    unsafe { orbit_power_set_preference_locked(enabled, id.as_ptr()) };
    if unsafe { state_save_locked() } != 0 {
        unsafe { orbit_power_set_preference_locked(previous, previous_job.as_ptr()) };
        return Err(SAVE_ERROR);
    }

    schedule.baseline = COMPLETED.load(Ordering::SeqCst);
    schedule.failure_baseline = INSTALL_FAILURES.load(Ordering::SeqCst);
    schedule.armed = armed;
    schedule.deadline = None;
    schedule.failure = c"";
    Ok(())
}

unsafe fn reply(result: Result<(), Error>, error: *mut c_char, cap: usize) -> c_int {
    match result {
        Ok(()) => 200,
        Err((code, message)) => {
            unsafe { copy_text(error, cap, message.to_bytes()) };
            code
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn power_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int {
    let result = boolean(unsafe { member(input, c"enabled") })
        .ok_or((400, c"Choose when to shut down the PS5."))
        .and_then(|enabled| set_preference(enabled, unsafe { json::text(input, c"jobId") }));
    unsafe { reply(result, error, cap) }
}

fn record_client(owner: &CStr, busy: bool, count: c_int) -> Result<(), Error> {
    let orbit = OrbitLock::acquire();
    let mut schedule = schedule();
    let (index, existing) = schedule.client_slot(owner).ok_or(CLIENTS_FULL)?;

    // A busy computer blocks shutdown across disconnects and service restarts.
    let settings = Settings::read(&orbit);
    let hold = settings.holds().position(|held| held == owner);
    if busy != hold.is_some() {
        let slot = if let Some(slot) = hold {
            slot
        } else {
            settings
                .holds()
                .position(CStr::is_empty)
                .ok_or(CLIENTS_FULL)?
        };
        let new_hold = if busy { owner } else { c"" };
        unsafe { orbit_power_set_hold_locked(slot, new_hold.as_ptr()) };
        if unsafe { state_save_locked() } != 0 {
            let old_hold = if hold.is_some() { owner } else { c"" };
            unsafe { orbit_power_set_hold_locked(slot, old_hold.as_ptr()) };
            return Err(SAVE_ERROR);
        }
    }

    let client = &mut schedule.clients[index];
    if !existing {
        client.owner = Some(owner.to_owned());
    } else if count > client.completed {
        power_download_completed();
    }
    client.completed = count;
    client.busy = busy;
    if busy {
        schedule.deadline = None;
    }
    Ok(())
}

unsafe fn client_work(input: *const Json, owner: *const c_char) -> Result<(), Error> {
    if owner.is_null() {
        return Err(INVALID_WORK);
    }
    let owner = unsafe { CStr::from_ptr(owner) };
    if owner.is_empty() || owner.count_bytes() >= OWNER_CAP {
        return Err(INVALID_WORK);
    }
    let busy = boolean(unsafe { member(input, c"busy") }).ok_or(INVALID_WORK)?;
    let count = unsafe { member(input, c"completed") };
    if unsafe { json::cJSON_IsNumber(count) } == 0 {
        return Err(INVALID_WORK);
    }
    let count = unsafe { &*count };
    if count.number != f64::from(count.integer) || !(0..=1_000_000).contains(&count.integer) {
        return Err(INVALID_WORK);
    }
    record_client(owner, busy, count.integer)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn power_client_work(
    input: *const Json,
    owner: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    unsafe { reply(client_work(input, owner), error, cap) }
}

fn packages_busy(status: *const Json) -> bool {
    unsafe {
        json::children(member(status, c"downloads")).any(|download| {
            let state = json::text(download, c"state");
            let mount = json::text(download, c"shadowMount");
            state == c"checking"
                || matches!(mount.to_bytes(), b"pending" | b"requested")
                || json::children(member(download, c"packages")).any(|package| {
                    matches!(
                        json::text(package, c"state").to_bytes(),
                        b"queued" | b"installing" | b"unconfirmed"
                    )
                })
        })
    }
}

fn files_busy(status: *const Json) -> bool {
    let state = unsafe { json::text(member(status, c"operation"), c"state") };
    !matches!(state.to_bytes(), b"" | b"complete" | b"cancelled")
}

fn background_busy() -> bool {
    let mut busy = unsafe { links_busy() || space_busy() };
    // Probe each status source outside orbit.mutex. These calls take their own locks.
    for (status, check) in [
        (
            packages_status as unsafe extern "C" fn() -> *mut Json,
            packages_busy as fn(*const Json) -> bool,
        ),
        (files_status, files_busy),
        (updates_status, |status| unsafe {
            json::cJSON_IsTrue(member(status, c"busy")) != 0
        }),
        (browser_status, |status| unsafe {
            json::cJSON_IsTrue(member(status, c"active")) != 0
        }),
    ] {
        let snapshot = unsafe { status() };
        busy |= check(snapshot);
        unsafe { json::cJSON_Delete(snapshot) };
    }
    busy
}

fn tick_locked(orbit: &OrbitLock, schedule: &mut Schedule, before: u64, busy: bool) -> Effect {
    let settings = Settings::read(orbit);
    if !settings.native.enabled
        || unsafe { orbit_queue_stopping() }
        || schedule.requested
        || schedule.request_intervened(before)
    {
        return Effect::Wait;
    }
    if INSTALL_FAILURES.load(Ordering::SeqCst) != schedule.failure_baseline {
        schedule.deadline = None;
        schedule.armed = false;
        schedule.failure = c"Automatic shutdown was cancelled because installation failed.";
        let selected = settings.selected.to_owned();
        unsafe {
            orbit_power_set_preference_locked(false, selected.as_ptr());
            state_save_locked();
        }
        return Effect::Wait;
    }
    if COMPLETED.load(Ordering::SeqCst) != schedule.baseline {
        schedule.armed = true;
    }
    let selected_ready = if settings.selected.is_empty() {
        true
    } else {
        match selected_status(orbit, settings.selected) {
            Some(status) if status != c"cancelled" => status == c"complete",
            _ => {
                schedule.failure = c"The selected download was removed or cancelled. Choose it again to schedule shutdown.";
                schedule.armed = false;
                schedule.deadline = None;
                return Effect::Wait;
            }
        }
    };
    let ready = schedule.armed
        && selected_ready
        && !busy
        && !settings.storage_busy()
        && !settings.holds().any(|owner| !owner.is_empty())
        && !schedule.clients.iter().any(|client| client.busy)
        && !queue_busy(orbit);
    schedule.countdown(ready, monotonic_seconds(), grace)
}

/// A download, link installation or package installation is running.
fn transfers_active() -> bool {
    if super::package_stream::streaming()
        || super::package_receipts::installation::packages_installing()
    {
        return true;
    }
    let _orbit = OrbitLock::acquire();
    super::queue_storage::jobs().any(|job| unsafe { job_active(job) })
}

#[unsafe(no_mangle)]
extern "C" fn power_tick() {
    let stopping = unsafe { orbit_is_stopping() };
    unsafe { orbit_power_keep_awake(!stopping && transfers_active()) };
    if !power_available() || stopping {
        return;
    }
    let before = schedule().request_epoch;
    let busy = background_busy();
    let effect = {
        let orbit = OrbitLock::acquire();
        let mut schedule = schedule();
        let effect = tick_locked(&orbit, &mut schedule, before, busy);
        if effect == Effect::Stop {
            unsafe {
                orbit_power_stop_locked();
                orbit_request_stop();
                orbit_state_wake_workers_locked();
            }
        }
        effect
    };
    if effect == Effect::Announce {
        unsafe { notify_shutdown(false) };
    }
}

#[unsafe(no_mangle)]
extern "C" fn power_finish() {
    if !schedule().requested {
        return;
    }
    // The normal stop path has drained and synced workers and the receiver.
    if unsafe { orbit_power_test_mode() } {
        if let Some(path) = std::env::var_os("ORBIT_TEST_POWER_LOG")
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
        {
            let _ = file.write_all(b"shutdown\n");
        }
    } else if !unsafe { orbit_power_platform_shutdown() } {
        unsafe { notify_shutdown(true) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_work_restarts_the_full_countdown() {
        let mut schedule = Schedule::new();
        assert_eq!(schedule.phase(true), c"waiting");
        assert_eq!(schedule.countdown(true, 100, || 60), Effect::Announce);
        assert_eq!(schedule.phase(true), c"countdown");
        assert_eq!(schedule.countdown(true, 159, || 60), Effect::Wait);
        assert_eq!(schedule.countdown(false, 160, || 60), Effect::Wait);
        assert_eq!(schedule.phase(true), c"waiting");
        assert_eq!(schedule.countdown(true, 162, || 60), Effect::Announce);
        assert_eq!(schedule.countdown(true, 221, || 60), Effect::Wait);
        assert_eq!(schedule.countdown(true, 222, || 60), Effect::Stop);
        assert_eq!(schedule.phase(true), c"stopping");
    }

    #[test]
    fn finished_request_invalidates_the_background_probe() {
        let mut schedule = Schedule::new();
        let before = schedule.request_epoch;
        assert!(!schedule.request_intervened(before));
        schedule.begin_request();
        assert!(schedule.request_intervened(schedule.request_epoch));
        schedule.end_request();
        assert!(schedule.request_intervened(before));
        assert!(!schedule.request_intervened(schedule.request_epoch));
    }
}
