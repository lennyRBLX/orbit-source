//! Paths held by active Files operations, downloads, installations and Library.
use std::ffi::{CStr, CString, c_char};

use super::super::{
    http_response::Request,
    json::{self, Json},
    queue_storage::{jobs, partial_name},
    state_lock::OrbitLock,
};
use super::{absolute, admission, related, removal::Job};

unsafe extern "C" {
    fn orbit_files_guard_state_path_locked() -> *const c_char;
    fn packages_path_busy(path: *const c_char) -> bool;
    fn library_snapshot(refresh: bool) -> *mut Json;
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Busy,
    Download,
    Install,
    Game,
    Orbit,
}

impl Reason {
    fn key(self) -> &'static CStr {
        match self {
            Self::Busy => c"busy",
            Self::Download => c"download",
            Self::Install => c"install",
            Self::Game => c"game",
            Self::Orbit => c"orbit",
        }
    }
}

pub(super) struct Guards(Vec<(CString, Reason)>);

impl Guards {
    fn push(&mut self, path: CString, reason: Reason) {
        if !path.is_empty() {
            self.0.push((path, reason));
        }
    }

    fn downloads(&mut self) {
        let _lock = OrbitLock::acquire();
        let state = unsafe { CStr::from_ptr(orbit_files_guard_state_path_locked()) };
        self.push(state.to_owned(), Reason::Orbit);
        for job in jobs() {
            let job = unsafe { Job::from_raw(job) };
            if matches!(
                job.status().to_bytes(),
                b"complete" | b"failed" | b"cancelled"
            ) {
                continue;
            }
            let root = job.root();
            let filename = job.filename();
            self.push(absolute(root, c"homebrew", filename), Reason::Download);
            self.push(
                absolute(root, c"homebrew", &partial_name(filename)),
                Reason::Download,
            );
            if !job.output().is_empty() {
                self.push(absolute(root, c"homebrew", job.output()), Reason::Download);
            }
        }
    }

    fn library(&mut self) {
        // Library snapshots can acquire the queue lock. Collect after releasing it.
        let inventory = Request(unsafe { library_snapshot(false) });
        for game in unsafe { json::children(inventory.field(c"games")) } {
            let flag = |key: &CStr| unsafe {
                json::cJSON_IsTrue(json::cJSON_GetObjectItemCaseSensitive(game, key.as_ptr())) != 0
            };
            if flag(c"installed") || flag(c"mounted") {
                let path = unsafe { json::text(game, c"path") };
                self.push(path.to_owned(), Reason::Game);
            }
        }
    }

    pub(super) fn collect() -> Self {
        let mut guards = Self(Vec::new());
        for path in admission::guard_paths().into_iter().flatten() {
            guards.push(path, Reason::Busy);
        }
        guards.downloads();
        guards.library();
        guards
    }

    pub(super) fn locked(&self, path: &CStr) -> &'static CStr {
        let found = self
            .0
            .iter()
            .filter(|(guard, _)| related(guard.to_bytes(), path.to_bytes()))
            .map(|&(_, reason)| reason)
            .min();
        if found.is_none_or(|reason| reason >= Reason::Install)
            && unsafe { packages_path_busy(path.as_ptr()) }
        {
            Reason::Install.key()
        } else {
            found.map_or(c"", Reason::key)
        }
    }
}
