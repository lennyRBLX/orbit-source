//! Files worker checkpoints, progress accounting and terminal state transitions.
use std::{
    ffi::{CStr, CString, c_char, c_int},
    marker::PhantomData,
    ptr,
};

use super::super::{
    private_state::{Secret, scrub},
    release::{set, text},
};
use super::{admission::Lock, orbit_files_storage_release};

#[repr(C)]
#[derive(Default)]
struct Progress {
    processed: i64,
    total: i64,
    size: i64,
    sampled: i64,
    speed: f64,
    sampled_at: f64,
}

impl Progress {
    /// Update the transfer rate over at least half a second and return unwritten bytes.
    fn advance(&mut self, bytes: i64, absolute: bool, now: f64) -> u64 {
        self.processed = if absolute {
            bytes
        } else {
            self.processed.saturating_add(bytes)
        };
        if self.sampled_at <= 0.0 {
            self.sampled_at = now;
            self.sampled = self.processed;
        } else if now - self.sampled_at >= 0.5 {
            let rate =
                (self.processed.saturating_sub(self.sampled)) as f64 / (now - self.sampled_at);
            self.speed = if self.speed > 0.0 {
                self.speed * 0.6 + rate * 0.4
            } else {
                rate
            };
            self.sampled_at = now;
            self.sampled = self.processed;
        }
        self.total.saturating_sub(self.processed).max(0) as u64
    }

    fn pause(&mut self) {
        self.speed = 0.0;
    }

    fn resume(&mut self) {
        self.sampled_at = 0.0;
    }

    fn finish(&mut self, completed: bool) {
        if completed {
            self.processed = self.processed.max(self.total);
        }
        self.speed = 0.0;
    }
}

#[repr(C)]
struct Fields {
    progress: *mut Progress,
    state: *mut [c_char; 16],
    error: *mut [c_char; 256],
    password: *mut [u8; 129],
    password_given: *mut bool,
    paused: bool,
    cancelled: bool,
    stopping: bool,
}

unsafe extern "C" {
    fn orbit_files_runtime_locked() -> Fields;
    fn orbit_files_runtime_wait_locked();
    fn orbit_files_runtime_interrupted() -> bool;
    fn orbit_files_runtime_hold_left(bytes: u64);
    fn orbit_is_stopping() -> bool;
    fn orbit_backend_test_mode() -> bool;
}

struct Runtime<'lock> {
    fields: Fields,
    _lock: PhantomData<&'lock mut Lock>,
}

impl Lock {
    fn runtime(&mut self) -> Runtime<'_> {
        Runtime {
            fields: unsafe { orbit_files_runtime_locked() },
            _lock: PhantomData,
        }
    }

    fn wait(&mut self) {
        unsafe { orbit_files_runtime_wait_locked() };
    }
}

impl Runtime<'_> {
    fn progress(&mut self) -> &mut Progress {
        unsafe { &mut *self.fields.progress }
    }

    fn status(&self) -> &CStr {
        unsafe { text(&*self.fields.state) }
    }

    fn set_status(&mut self, state: &CStr) {
        unsafe { set(&mut *self.fields.state, state.to_bytes()) };
    }

    fn set_error(&mut self, error: &CStr) {
        unsafe { set(&mut *self.fields.error, error.to_bytes()) };
    }

    fn password_given(&self) -> bool {
        unsafe { *self.fields.password_given }
    }

    fn clear_password(&mut self) {
        unsafe {
            scrub(&mut *self.fields.password);
            *self.fields.password_given = false;
        }
    }

    fn interrupted(&self) -> bool {
        self.fields.cancelled || self.fields.stopping
    }
}

fn monotonic() -> f64 {
    let mut now = std::mem::MaybeUninit::<libc::timespec>::zeroed();
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) };
    let now = unsafe { now.assume_init() };
    now.tv_sec as f64 + now.tv_nsec as f64 / 1e9
}

fn update(bytes: i64, absolute: bool) {
    let left = {
        let mut lock = Lock::acquire();
        lock.runtime()
            .progress()
            .advance(bytes, absolute, monotonic())
    };
    unsafe { orbit_files_runtime_hold_left(left) };
}

pub(in crate::backend) fn advance(bytes: i64) {
    update(bytes, false);
}

pub(in crate::backend) fn processed(bytes: i64) {
    update(bytes, true);
}

pub(in crate::backend) fn total(bytes: i64) {
    let mut lock = Lock::acquire();
    lock.runtime().progress().total = bytes;
}

pub(super) fn measured(bytes: i64) {
    let mut lock = Lock::acquire();
    let mut runtime = lock.runtime();
    let progress = runtime.progress();
    progress.size = bytes;
    progress.total = bytes;
    progress.processed = bytes;
}

pub(in crate::backend) fn stopped() -> bool {
    unsafe { orbit_files_runtime_interrupted() || orbit_is_stopping() }
}

fn fixture_delay() {
    if unsafe { orbit_backend_test_mode() }
        && let Some(value) = std::env::var_os("ORBIT_TEST_FILES_DELAY_MS")
        && let Ok(value) = CString::new(value.as_encoded_bytes())
    {
        let ms = unsafe { libc::strtol(value.as_ptr(), ptr::null_mut(), 10) };
        if ms > 0 {
            let wait = libc::timespec {
                tv_sec: ms / 1000,
                tv_nsec: ms % 1000 * 1_000_000,
            };
            unsafe { libc::nanosleep(&wait, ptr::null_mut()) };
        }
    }
}

pub(in crate::backend) fn checkpoint() -> bool {
    fixture_delay();
    let mut lock = Lock::acquire();
    loop {
        let mut runtime = lock.runtime();
        if !runtime.fields.paused || runtime.interrupted() {
            if runtime.status() == c"paused" {
                runtime.set_status(c"running");
                runtime.progress().resume();
            }
            break;
        }
        runtime.set_status(c"paused");
        runtime.progress().pause();
        lock.wait();
    }
    drop(lock);
    stopped()
}

pub(super) fn password() -> Secret<129> {
    let mut lock = Lock::acquire();
    let runtime = lock.runtime();
    let mut password = Secret::EMPTY;
    if runtime.password_given() {
        password
            .0
            .copy_from_slice(unsafe { &*runtime.fields.password });
    }
    password
}

pub(super) fn wait_password(message: &CStr) -> bool {
    let mut lock = Lock::acquire();
    {
        let mut runtime = lock.runtime();
        runtime.set_status(c"password");
        runtime.set_error(message);
        runtime.clear_password();
        runtime.progress().pause();
    }
    loop {
        let mut runtime = lock.runtime();
        if runtime.password_given() {
            runtime.set_status(c"running");
            runtime.set_error(c"");
            return true;
        }
        if runtime.interrupted() {
            return false;
        }
        lock.wait();
    }
}

fn completion(result: c_int, error: &CStr) -> (&CStr, &CStr) {
    match result {
        0 => (c"complete", c""),
        1 => (c"cancelled", c""),
        -1 => (c"failed", error),
        _ => (c"failed", c""),
    }
}

pub(super) fn finish(action: &CStr, result: c_int, error: &CStr) {
    let mut lock = Lock::acquire();
    let mut runtime = lock.runtime();
    let (state, message) = completion(result, error);
    runtime.set_status(state);
    runtime.set_error(message);
    runtime.progress().finish(result == 0);
    runtime.clear_password();
    if action != c"measure" {
        // Finish the hold before a new worker can enter through admission.
        unsafe { orbit_files_storage_release() };
    }
}
