use std::{ffi::c_void, ptr::NonNull};

unsafe extern "C" {
    fn orbit_state_lock();
    fn orbit_state_unlock();
    fn orbit_job_snapshot_locked(job: *const c_void) -> *mut c_void;
    pub(super) fn orbit_job_replace_slot_locked(slot: *mut c_void, snapshot: *const c_void);
}

/// Holds the native backend state mutex on the acquiring thread.
pub(super) struct OrbitLock(std::marker::PhantomData<*mut ()>);

impl OrbitLock {
    pub(super) fn acquire() -> Self {
        unsafe { orbit_state_lock() };
        Self(std::marker::PhantomData)
    }
}

impl Drop for OrbitLock {
    fn drop(&mut self) {
        unsafe { orbit_state_unlock() };
    }
}

pub(super) struct JobSnapshot(NonNull<c_void>);

impl JobSnapshot {
    /// The queue mutex pins the slot, and the job must have stopped writing.
    pub(super) unsafe fn copy_locked(job: *const c_void) -> Option<Self> {
        NonNull::new(unsafe { orbit_job_snapshot_locked(job) }).map(Self)
    }

    pub(super) fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }
}

impl Drop for JobSnapshot {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr()) };
    }
}
