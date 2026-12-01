use std::{
    ffi::{CStr, c_char, c_int},
    ptr,
};

use super::{
    json::{self, Json},
    library_projection::{Owned, Row, normalize_inventory, preserve_sizes, success},
    library_refresh,
    library_state::Snapshot,
    library_view::{LibraryLock, monotonic_seconds},
    release::text,
    shadowmount_transport::request,
};

const INVENTORY_GAP: i64 = 30;
const PACKAGE_GAP: i64 = 15;
const DRIVE_GAP: i64 = 10;
const SCAN_GAP: i64 = 60;
const MEASURE_GAP: i64 = 60;
const FOLLOW_GAP: i64 = 10;

unsafe extern "C" {
    fn orbit_library_worker_snapshot_locked() -> Snapshot;
    fn orbit_library_worker_wait_locked();
    fn orbit_library_worker_follow_locked(next: i64, until: i64);
    fn orbit_library_worker_measure_seen_locked(seen: i64);
    fn orbit_library_worker_take_command_locked() -> *mut Json;
    fn orbit_library_worker_start_task_locked(task: Claimed, now: i64, next: i64);
    fn orbit_library_worker_finish_storage_locked(can_read: bool, error: *const c_char);
    fn orbit_library_worker_auto_gap(normal: i64) -> i64;
    fn orbit_library_worker_inventory_locked(
        games: *mut Json,
        capabilities: *mut Json,
        version: *const c_char,
        status: *const c_char,
        error: *const c_char,
        job_poll: bool,
        package_install: bool,
        package_stream: bool,
    );
    fn orbit_library_worker_package_flags(install: bool, stream: bool);
    fn orbit_library_worker_execute_command(input: *mut Json);
    fn library_reconcile_replacement(games: *const Json);
    fn library_version_choices(games: *mut Json, request_metadata: bool);
    fn shadowmount_port() -> c_int;

}

/// Ownership flags changed while the worker claims a task.
#[repr(u32)]
#[derive(Clone, Copy)]
pub(super) enum Claimed {
    Inventory,
    Storage,
    Packages,
    Scan,
    Measure,
    Drives,
}

#[derive(Debug, PartialEq, Eq)]
enum Priority {
    Stop,
    Command,
    PollJob,
    Inventory,
    Storage,
    Automatic,
}

enum Task {
    Command(Owned),
    PollJob,
    Inventory,
    Storage { capacity: bool, track_job: bool },
    Packages,
    Scan,
    Measure,
    Drives,
}

impl Snapshot {
    fn follow_due(&self, now: i64) -> bool {
        !self.pending && self.follow_until != 0 && now >= self.follow_next
    }

    fn priority(&self, now: i64) -> Priority {
        if self.stopping {
            Priority::Stop
        } else if self.command {
            Priority::Command
        } else if self.monitor_job && now >= self.job_poll_at {
            Priority::PollJob
        } else if self.pending || self.follow_due(now) {
            Priority::Inventory
        } else if self.storage_pending {
            Priority::Storage
        } else {
            Priority::Automatic
        }
    }

    fn due_automatic(&self, now: i64) -> Option<Task> {
        if !self.started {
            return None;
        }
        if now >= self.attempted + INVENTORY_GAP {
            return Some(Task::Inventory);
        }
        if now >= self.package_check_after {
            return Some(Task::Packages);
        }
        let caps = Row(self.capabilities);
        if self.ready && self.idle {
            if self.scan_wanted && now >= self.scan_after && caps.has(c"rescan") {
                return Some(Task::Scan);
            }
            if now >= self.measure_after
                && self.refreshed != self.measure_seen
                && caps.has(c"list_games")
            {
                unsafe { orbit_library_worker_measure_seen_locked(self.refreshed) };
                if Row(self.games).rows().any(|game| {
                    game.text(c"sizeStatus") == c"unknown"
                        && game.flag(c"onDrive") == Some(true)
                        && !Row(self.measured).has(game.text(c"sourceKey"))
                }) {
                    return Some(Task::Measure);
                }
            }
        }
        (now - self.drives_checked >= DRIVE_GAP).then_some(Task::Drives)
    }

    fn claim(&self, task: &Task, now: i64) {
        let (kind, next) = match task {
            Task::Command(_) | Task::PollJob => return,
            Task::Inventory => (Claimed::Inventory, now + PACKAGE_GAP),
            Task::Storage { .. } => (Claimed::Storage, 0),
            Task::Packages => (Claimed::Packages, now + PACKAGE_GAP),
            Task::Scan => (
                Claimed::Scan,
                now + unsafe { orbit_library_worker_auto_gap(SCAN_GAP) },
            ),
            Task::Measure => (
                Claimed::Measure,
                now + unsafe { orbit_library_worker_auto_gap(MEASURE_GAP) },
            ),
            Task::Drives => (Claimed::Drives, 0),
        };
        unsafe { orbit_library_worker_start_task_locked(kind, now, next) };
    }
}

fn next_task() -> Option<Task> {
    let _lock = LibraryLock::acquire();
    loop {
        let snapshot = unsafe { orbit_library_worker_snapshot_locked() };
        let now = monotonic_seconds();
        let priority = snapshot.priority(now);
        if priority == Priority::Stop {
            return None;
        }
        if snapshot.follow_due(now) {
            let until = if now >= snapshot.follow_until {
                0
            } else {
                snapshot.follow_until
            };
            unsafe { orbit_library_worker_follow_locked(now + FOLLOW_GAP, until) };
        }
        let task = match priority {
            Priority::Stop => return None,
            Priority::Command => {
                Owned::new(unsafe { orbit_library_worker_take_command_locked() }).map(Task::Command)
            }
            Priority::PollJob => Some(Task::PollJob),
            Priority::Inventory => Some(Task::Inventory),
            Priority::Storage => {
                let caps = Row(snapshot.capabilities);
                Some(Task::Storage {
                    capacity: caps.has(c"storage_space"),
                    track_job: caps.has(c"storage_job_status"),
                })
            }
            Priority::Automatic => snapshot.due_automatic(now),
        };
        if let Some(task) = task {
            snapshot.claim(&task, now);
            return Some(task);
        }
        unsafe { orbit_library_worker_wait_locked() };
    }
}

fn version(port: c_int) -> Option<Owned> {
    request(port, c"version", c"{}", None).filter(|row| success(row.row()))
}

fn publish_package_caps(caps: Row) {
    unsafe {
        orbit_library_worker_package_flags(
            caps.has(c"pkg_install"),
            caps.has(c"pkg_browser_stream"),
        )
    };
}

fn refresh_package_caps() {
    let port = unsafe { shadowmount_port() };
    let reply = version(port);
    let caps = reply
        .as_ref()
        .map(Owned::row)
        .filter(|row| {
            row.member(c"api_version")
                .number()
                .is_some_and(|version| version as i64 == 1)
        })
        .map_or(Row(ptr::null()), |row| row.member(c"capabilities"));
    publish_package_caps(caps);
}

fn refresh_storage(capacity: bool, track_job: bool) {
    if capacity {
        library_refresh::read_storage(unsafe { shadowmount_port() });
    }
    if track_job {
        library_refresh::read_job(unsafe { shadowmount_port() });
    }
    let _lock = LibraryLock::acquire();
    const UNSUPPORTED: &CStr = /* i18n */
        c"Storage management needs a compatible ShadowMount version.";
    unsafe { orbit_library_worker_finish_storage_locked(capacity, UNSUPPORTED.as_ptr()) };
}

fn inventory(boot_versions_requested: &mut bool) {
    const DISABLED: &CStr = /* i18n */
        c"Run ShadowMount with its local HTTP API enabled to see installed games and games on your drives.";
    const UNSUPPORTED: &CStr = /* i18n */
        c"This ShadowMount API version is not supported. Library needs the v1 games API with installed-game status.";
    const INCOMPLETE: &CStr = /* i18n */
        c"ShadowMount did not return a complete, supported inventory. Try again in a moment.";
    let mut status = c"unavailable";
    let mut error = DISABLED;
    let mut version_text = c"";
    let mut games = None;
    let mut capabilities = None;
    let mut detail = [0; 256];
    let port = unsafe { shadowmount_port() };
    let version = version(port);
    let version_row = version.as_ref().map(Owned::row);
    if let Some(version_row) = version_row.as_ref() {
        if version_row.member(c"api_version").number() == Some(1.0) {
            let caps = version_row.member(c"capabilities");
            capabilities = if unsafe {
                json::cJSON_IsArray(caps.0) != 0 && json::cJSON_GetArraySize(caps.0) <= 64
            } {
                caps.duplicate()
            } else {
                Owned::array()
            };
            version_text = version_row.text(c"shadowmount_version");
            let response = request(
                port,
                c"games",
                c"{\"include_size\":false}",
                Some(&mut detail),
            );
            games = response.and_then(|reply| {
                normalize_inventory(reply.row(), detail.as_mut_ptr(), detail.len())
            });
            if let Some(games) = &games {
                let caps = capabilities.as_ref().map_or(ptr::null(), |row| row.row().0);
                super::library_installed::add_installed_packages(games.ptr(), Row(caps));
                unsafe {
                    library_reconcile_replacement(games.ptr());
                    library_version_choices(games.ptr(), !*boot_versions_requested);
                }
                *boot_versions_requested = true;
                status = c"ready";
                error = c"";
            } else {
                status = c"error";
                let detail = text(&detail);
                error = if detail.is_empty() {
                    INCOMPLETE
                } else {
                    detail
                };
            }
        } else {
            status = c"unsupported";
            error = UNSUPPORTED;
        }
    }

    let _lock = LibraryLock::acquire();
    let snapshot = unsafe { orbit_library_worker_snapshot_locked() };
    if let Some(next) = &games {
        preserve_sizes(next.row(), Row(snapshot.games));
    }
    let caps = capabilities.as_ref().map_or(Row(ptr::null()), Owned::row);
    let job_poll =
        games.is_some() && snapshot.storage_attempted == 0 && caps.has(c"storage_job_status");
    unsafe {
        orbit_library_worker_inventory_locked(
            games.map_or(ptr::null_mut(), Owned::into_raw),
            capabilities.map_or(ptr::null_mut(), Owned::into_raw),
            version_text.as_ptr(),
            status.as_ptr(),
            error.as_ptr(),
            job_poll,
            caps.has(c"pkg_install"),
            caps.has(c"pkg_browser_stream"),
        );
    }
}

pub(super) fn run() {
    let mut boot_versions_requested = false;
    while let Some(task) = next_task() {
        match task {
            Task::Command(input) => unsafe { orbit_library_worker_execute_command(input.ptr()) },
            Task::PollJob => library_refresh::read_job(unsafe { shadowmount_port() }),
            Task::Inventory => inventory(&mut boot_versions_requested),
            Task::Storage {
                capacity,
                track_job,
            } => refresh_storage(capacity, track_job),
            Task::Packages => refresh_package_caps(),
            Task::Scan => library_refresh::scan(),
            Task::Measure => library_refresh::measure(),
            Task::Drives => library_refresh::check_drives(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_refresh_follows_commands_and_due_storage_jobs() {
        // Null pointers, false flags, and zero deadlines form a valid idle snapshot.
        let mut state: Snapshot = unsafe { std::mem::zeroed() };
        state.started = true;
        state.follow_until = 90;
        state.follow_next = 20;
        state.storage_pending = true;
        state.monitor_job = true;
        state.job_poll_at = 25;
        assert_eq!(state.priority(19), Priority::Storage);
        assert_eq!(state.priority(20), Priority::Inventory);
        assert_eq!(state.priority(25), Priority::PollJob);
        state.command = true;
        assert_eq!(state.priority(25), Priority::Command);
        state.stopping = true;
        assert_eq!(state.priority(25), Priority::Stop);
    }
}
