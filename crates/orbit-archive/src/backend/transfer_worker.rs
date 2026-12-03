use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;
use std::sync::{Mutex, PoisonError};
use std::thread::{Builder, JoinHandle};

use super::{remote_metadata::now, state_lock::OrbitLock};

type Job = c_void;
type Time = libc::time_t;

#[repr(C)]
struct Settings {
    concurrent: c_uint,
    connections: c_uint,
    max_connections: c_uint,
    default_connections: c_uint,
    retries: c_uint,
    stopping: bool,
    state_failed: bool,
}

#[repr(C)]
struct JobRow {
    status: *const c_char,
    order: c_uint,
    attempts: c_uint,
    connections: c_uint,
    retry_at: Time,
    source_retry_at: Time,
    active: bool,
    retry_worker: bool,
    awaiting_replacement: bool,
    browser: bool,
    torbox: bool,
    pause: bool,
    cancel: bool,
}

unsafe extern "C" {
    fn orbit_transfer_settings_locked() -> Settings;
    fn orbit_transfer_job_locked(job: *mut Job) -> JobRow;
    fn orbit_transfer_set_retry_locked(job: *mut Job, retain_worker: bool);
    fn orbit_transfer_set_retry_at_locked(job: *mut Job, at: Time);
    fn orbit_transfer_set_status_locked(job: *mut Job, status: *const c_char, error: *const c_char);
    fn orbit_transfer_set_connections_locked(job: *mut Job, connections: c_uint);
    fn orbit_browser_job_release(job: *const Job) -> *const super::release::Release;
    fn provider_connections(release: *const super::release::Release, torbox: bool) -> c_uint;
    fn orbit_transfer_notice_locked(job: *mut Job, output: *mut c_char, capacity: usize) -> bool;
    fn orbit_transfer_browser_start_locked(job: *mut Job) -> c_int;
    fn orbit_transfer_source_enabled_locked(job: *mut Job) -> bool;
    fn orbit_transfer_paths_conflict_locked(job: *mut Job, other: *mut Job) -> bool;
    fn orbit_transfer_run_job(job: *mut Job);
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut Job;
    fn storage_hold_conflict_locked(job: *const Job) -> bool;
    fn state_save_locked() -> c_int;
    fn orbit_state_wait_until_locked(deadline: Time);
    fn orbit_state_wake_workers_locked();
    fn diagnostics_event_locked(
        stage: *const c_char,
        job: *const Job,
        status: libc::c_long,
        result: c_int,
    );
    fn notify_download(title: *const c_char, completed: bool);
}

fn jobs() -> impl Iterator<Item = *mut Job> {
    (0..unsafe { orbit_queue_action_count() }).map(|index| unsafe { orbit_queue_action_at(index) })
}

fn row(job: *mut Job) -> JobRow {
    unsafe { orbit_transfer_job_locked(job) }
}

impl JobRow {
    fn state(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.status) }
    }

    fn retry_time(&self) -> Time {
        self.retry_at.max(self.source_retry_at)
    }

    fn interrupted(&self, settings: &Settings) -> bool {
        self.pause || self.cancel || settings.stopping
    }
}

impl Settings {
    /// `recommended` is the provider's (or TorBox's) connections per download.
    fn budget(&self, reserved: c_uint, recommended: c_uint) -> c_uint {
        let share = (self.max_connections / self.concurrent.max(1)).max(1);
        let available = self.max_connections.saturating_sub(reserved).max(1);
        recommended.max(1).min(share).min(available)
    }
}

fn recommended(job: *mut Job, torbox: bool) -> c_uint {
    unsafe { provider_connections(orbit_browser_job_release(job), torbox) }
}

fn reservations(exclude: *mut Job) -> (c_uint, c_uint) {
    let mut count = 0;
    let mut used: c_uint = 0;
    for job in jobs().filter(|&job| job != exclude) {
        let row = row(job);
        if row.active {
            count += 1;
            used = used.saturating_add(row.connections.max(1));
        }
    }
    (count, used)
}

fn state(job: *mut Job, status: &CStr, error: Option<&CStr>) {
    unsafe {
        orbit_transfer_set_status_locked(
            job,
            status.as_ptr(),
            error.map_or(ptr::null(), CStr::as_ptr),
        );
    }
}

enum Retry {
    ReturnToQueue,
    Wait,
    Exhausted,
    Run,
}

fn retry(settings: &Settings, job: &JobRow, now: Time) -> Retry {
    if !job.retry_worker {
        return Retry::ReturnToQueue;
    }
    // run_job performs cancellation and deletes partial data as requested,
    // including when an interrupt arrives while a worker is waiting to retry.
    if job.interrupted(settings) {
        return Retry::Run;
    }
    if job.attempts > settings.retries {
        return Retry::Exhausted;
    }
    let at = job.retry_time();
    if at > now.saturating_add(30) {
        Retry::ReturnToQueue
    } else if at > now {
        Retry::Wait
    } else {
        Retry::Run
    }
}

fn run(job: *mut Job) {
    loop {
        unsafe { orbit_transfer_run_job(job) };
        let _lock = OrbitLock::acquire();
        loop {
            let settings = unsafe { orbit_transfer_settings_locked() };
            let row = row(job);
            let now = now();
            match retry(&settings, &row, now) {
                Retry::Wait => unsafe { orbit_state_wait_until_locked(now + 1) },
                Retry::ReturnToQueue => {
                    unsafe {
                        orbit_transfer_set_retry_locked(job, false);
                        orbit_state_wake_workers_locked();
                    }
                    return;
                }
                Retry::Exhausted => {
                    unsafe { orbit_transfer_set_retry_locked(job, false) };
                    state(job, c"error", None);
                    unsafe {
                        state_save_locked();
                        orbit_state_wake_workers_locked();
                    }
                    return;
                }
                Retry::Run => {
                    let (_, reserved) = reservations(job);
                    unsafe {
                        orbit_transfer_set_retry_locked(job, false);
                        orbit_transfer_set_connections_locked(
                            job,
                            settings.budget(reserved, recommended(job, row.torbox)),
                        );
                    }
                    state(job, c"downloading", Some(c""));
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
struct Notices {
    entries: Vec<[c_char; 512]>,
}

impl Notices {
    fn fail(&mut self, job: *mut Job, error: Option<&CStr>) {
        state(job, c"error", error);
        if self.entries.len() < 4 {
            let mut title = [0; 512];
            if unsafe { orbit_transfer_notice_locked(job, title.as_mut_ptr(), title.len()) } {
                self.entries.push(title);
            }
        }
    }

    fn send(self) {
        for title in &self.entries {
            unsafe { notify_download(title.as_ptr(), false) };
        }
    }
}

fn choose(settings: &Settings, now: Time, notices: &mut Notices) -> Option<*mut Job> {
    let mut next: Option<(*mut Job, c_uint)> = None;
    for job in jobs() {
        let row = row(job);
        if row.retry_worker
            || row.awaiting_replacement
            || unsafe { storage_hold_conflict_locked(job) }
        {
            continue;
        }
        if row.state() == c"retrying" && row.attempts > settings.retries {
            notices.fail(job, None);
            unsafe {
                orbit_transfer_set_retry_at_locked(job, 0);
                state_save_locked();
            }
            continue;
        }
        if !matches!(row.state().to_bytes(), b"queued" | b"retrying") || now < row.retry_time() {
            continue;
        }
        if !unsafe { orbit_transfer_source_enabled_locked(job) } {
            state(
                job,
                c"paused",
                Some(c"This download option is no longer available."),
            );
            unsafe { state_save_locked() };
            continue;
        }
        if jobs().any(|other| {
            other != job && unsafe { orbit_transfer_paths_conflict_locked(job, other) }
        }) {
            notices.fail(job, Some(c"Another download uses this filename on that drive. Open Downloads to manage it."));
            unsafe { state_save_locked() };
        } else if next.is_none_or(|(_, order)| row.order < order) {
            next = Some((job, row.order));
        }
    }
    next.map(|(job, _)| job)
}

fn browser(job: *mut Job, now: Time, notices: &mut Notices) {
    match unsafe { orbit_transfer_browser_start_locked(job) } {
        1.. => {
            unsafe { orbit_transfer_set_retry_at_locked(job, 0) };
            state(job, c"verifying", None);
            if unsafe { state_save_locked() } != 0 {
                notices.fail(job, Some(c"Could not persist the download start."));
            }
        }
        0 => unsafe { orbit_transfer_set_retry_at_locked(job, now + 1) },
        _ => {
            notices.fail(job, None);
            unsafe { state_save_locked() };
        }
    }
}

fn worker() {
    loop {
        let lock = OrbitLock::acquire();
        let settings = unsafe { orbit_transfer_settings_locked() };
        if settings.stopping {
            return;
        }
        let now = now();
        let (active, reserved) = reservations(ptr::null_mut());
        let mut notices = Notices::default();
        let next = if active < settings.concurrent
            && reserved < settings.max_connections
            && !settings.state_failed
        {
            choose(&settings, now, &mut notices)
        } else {
            None
        };
        let started = next.filter(|&job| {
            let row = row(job);
            if row.browser {
                browser(job, now, &mut notices);
                return false;
            }
            unsafe {
                orbit_transfer_set_connections_locked(job, settings.budget(reserved, recommended(job, row.torbox)))
            };
            state(job, c"downloading", Some(c""));
            if unsafe { state_save_locked() } != 0 {
                state(
                    job,
                    c"error",
                    Some(c"Could not persist the download start."),
                );
                return false;
            }
            unsafe { diagnostics_event_locked(c"transfer-start".as_ptr(), job, 0, 0) };
            true
        });
        if next.is_none() && notices.entries.is_empty() {
            unsafe { orbit_state_wait_until_locked(now + 1) };
        }
        drop(lock);
        notices.send();
        if let Some(job) = started {
            run(job);
        }
    }
}

static WORKERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

#[unsafe(no_mangle)]
extern "C" fn download_workers_start(count: c_uint, stack_size: usize) -> c_int {
    let mut workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
    for index in workers.len()..count as usize {
        let started = Builder::new()
            .name(format!("orbit-download-{index}"))
            .stack_size(stack_size)
            .spawn(worker);
        match started {
            Ok(worker) => workers.push(worker),
            Err(_) => return -1,
        }
    }
    0
}

#[unsafe(no_mangle)]
extern "C" fn download_workers_join() {
    let mut workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
    for worker in workers.drain(..) {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            concurrent: 4,
            connections: 32,
            max_connections: 64,
            default_connections: 8,
            retries: 3,
            stopping: false,
            state_failed: false,
        }
    }

    #[test]
    fn provider_connections_follow_free_slots_and_backoff() {
        // caps provider connections by free slots
        {
            let settings = settings();
            assert_eq!(settings.budget(0, 8), 8);
            assert_eq!(settings.budget(0, 32), 16);
            assert_eq!(settings.budget(0, 4), 4);
            assert_eq!(settings.budget(62, 8), 2);
            assert_eq!(settings.budget(64, 8), 1);
            assert_eq!(settings.budget(0, 0), 1);
        }
        // hands long provider backoff to the queue but keeps cancellation with its worker
        {
            let settings = settings();
            let mut job = JobRow {
                status: c"retrying".as_ptr(),
                order: 1,
                attempts: 2,
                connections: 0,
                retry_at: 105,
                source_retry_at: 131,
                active: false,
                retry_worker: true,
                awaiting_replacement: false,
                browser: false,
                torbox: false,
                pause: false,
                cancel: false,
            };
            assert!(matches!(retry(&settings, &job, 100), Retry::ReturnToQueue));
            assert!(matches!(retry(&settings, &job, 101), Retry::Wait));
            job.attempts = 4;
            assert!(matches!(retry(&settings, &job, 101), Retry::Exhausted));
            job.cancel = true;
            assert!(matches!(retry(&settings, &job, 101), Retry::Run));
        }
    }
}
