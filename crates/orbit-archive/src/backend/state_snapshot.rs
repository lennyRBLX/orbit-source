use std::ffi::{CStr, c_int};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    json::{self, Json},
    state_codec, state_file,
    state_lock::OrbitLock,
};

unsafe extern "C" {
    fn orbit_state_dir() -> c_int;
    fn orbit_state_record_failure(failed: bool);
}

static CAPTURED: AtomicU64 = AtomicU64::new(0);
static RECORDED: AtomicU64 = AtomicU64::new(0);

struct Snapshot {
    document: *mut Json,
    generation: u64,
    directory: c_int,
}

impl Snapshot {
    fn capture() -> Self {
        // The queue mutex ensures that newer generations contain newer state.
        let document = state_codec::document_locked();
        let generation = CAPTURED.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let directory = unsafe { orbit_state_dir() };
        Self {
            document,
            generation,
            directory,
        }
    }

    fn write(&mut self) -> Option<c_int> {
        if state_file::already_durable(self.generation) {
            return Some(0);
        }
        let document = std::mem::replace(&mut self.document, std::ptr::null_mut());
        let printed = unsafe { json::cJSON_PrintUnformatted(document) };
        unsafe { json::cJSON_Delete(document) };
        let printed = NonNull::new(printed)?;
        let bytes = unsafe { CStr::from_ptr(printed.as_ptr()) };
        let status =
            state_file::write_generation(self.directory, self.generation, bytes.to_bytes());
        unsafe { json::cJSON_free(printed.as_ptr().cast()) };
        Some(status)
    }

    fn report_locked(&self, status: c_int) {
        // A late save can finish after a newer snapshot recorded its outcome.
        if self.generation > RECORDED.fetch_max(self.generation, Ordering::Relaxed) {
            unsafe { orbit_state_record_failure(status != 0) };
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.document) };
    }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_state_save() -> c_int {
    let mut snapshot = Snapshot::capture();
    let Some(status) = snapshot.write() else {
        return -1;
    };
    snapshot.report_locked(status);
    status
}

#[unsafe(no_mangle)]
extern "C" fn state_snapshot_locked() -> *mut Snapshot {
    // Retain the recoverable allocation failure path used by the disk writer.
    let raw = unsafe { libc::malloc(std::mem::size_of::<Snapshot>()).cast::<Snapshot>() };
    if !raw.is_null() {
        unsafe { raw.write(Snapshot::capture()) };
    }
    raw
}

#[unsafe(no_mangle)]
unsafe extern "C" fn state_snapshot_save(raw: *mut Snapshot) -> c_int {
    let Some(raw) = NonNull::new(raw) else {
        return -1;
    };
    let mut snapshot = unsafe { raw.as_ptr().read() };
    unsafe { libc::free(raw.as_ptr().cast()) };
    let Some(status) = snapshot.write() else {
        return -1;
    };
    let _state = OrbitLock::acquire();
    snapshot.report_locked(status);
    status
}
