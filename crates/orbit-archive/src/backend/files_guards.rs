//! Paths held by active Files operations, downloads, installations and Library.
use std::ffi::{CStr, CString, c_char};

use super::super::{
    library_view::guarded_game_paths,
    package_receipts::Installing,
    queue_storage::{jobs, partial_name},
    state_lock::OrbitLock,
};
use super::{absolute, admission, related, removal::Job};

unsafe extern "C" {
    fn orbit_files_guard_state_path_locked() -> *const c_char;
    fn packages_path_busy(path: *const c_char) -> bool;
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

pub(super) struct Guards {
    paths: Vec<(CString, Reason)>,
    installs: Option<Installing>,
    inventory_failed: bool,
}

impl Guards {
    fn push(&mut self, path: CString, reason: Reason) {
        if !path.is_empty() {
            self.paths.push((path, reason));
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

    pub(super) fn listing() -> Self {
        let mut guards = Self::collect();
        guards.installs = Installing::snapshot();
        guards
    }

    pub(super) fn collect() -> Self {
        let mut guards = Self {
            paths: Vec::new(),
            installs: None,
            inventory_failed: false,
        };
        for path in admission::guard_paths().into_iter().flatten() {
            guards.push(path, Reason::Busy);
        }
        guards.downloads();
        // Scheduling a refresh can acquire the queue lock. Release it first.
        if let Some(paths) = guarded_game_paths()
            && guards.paths.try_reserve(paths.len()).is_ok()
        {
            guards
                .paths
                .extend(paths.into_iter().map(|path| (path, Reason::Game)));
        } else {
            guards.inventory_failed = true;
        }
        guards
    }

    pub(super) fn locked(&self, path: &CStr) -> &'static CStr {
        let found = self
            .paths
            .iter()
            .filter(|(guard, _)| related(guard.to_bytes(), path.to_bytes()))
            .map(|&(_, reason)| reason)
            .chain(self.inventory_failed.then_some(Reason::Game))
            .min();
        if found.is_none_or(|reason| reason >= Reason::Install)
            && self.installs.as_ref().map_or_else(
                || unsafe { packages_path_busy(path.as_ptr()) },
                |snapshot| snapshot.busy(path),
            )
        {
            Reason::Install.key()
        } else {
            found.map_or(c"", Reason::key)
        }
    }
}
