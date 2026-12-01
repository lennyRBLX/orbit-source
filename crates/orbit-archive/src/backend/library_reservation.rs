use std::ffi::{CStr, c_char};

use super::{queue_storage::pending_for_locked, release::text, state_lock::OrbitLock};

const DRIVE_LIMIT: usize = 17;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Drive {
    pub(super) id: [c_char; 24],
    root: [c_char; 512],
    device: u64,
    inode: u64,
}

impl Drive {
    const EMPTY: Self = Self {
        id: [0; 24],
        root: [0; 512],
        device: 0,
        inode: 0,
    };

    fn matches(&self, device: Option<u64>, mount: &[u8]) -> bool {
        device.map_or_else(
            || {
                text(&self.root)
                    .to_bytes()
                    .strip_prefix(mount)
                    .is_some_and(|rest| rest.starts_with(b"/"))
            },
            |device| device == self.device,
        )
    }
}

unsafe extern "C" {
    fn orbit_library_connected_drives(drives: *mut Drive, capacity: usize) -> usize;
    fn orbit_library_target_device(path: *const c_char, device: *mut u64) -> bool;
    fn orbit_library_hold_conflict_locked() -> bool;
    fn orbit_library_claim_hold_locked();
    fn orbit_library_set_hold_gate_locked(active: bool);
    fn orbit_library_hold_paths(writing: *const c_char, removing: *const c_char);
    fn orbit_library_set_hold_capacity_locked(device: u64, bytes: u64);
    fn storage_path_downloading_locked(path: *const c_char) -> bool;
}

pub(super) fn connected_drives() -> Vec<Drive> {
    let mut drives = [Drive::EMPTY; DRIVE_LIMIT];
    let count = unsafe { orbit_library_connected_drives(drives.as_mut_ptr(), drives.len()) };
    drives[..count].to_vec()
}

pub(super) fn acquire() -> bool {
    let _lock = OrbitLock::acquire();
    if unsafe { orbit_library_hold_conflict_locked() } {
        return false;
    }
    unsafe { orbit_library_claim_hold_locked() };
    true
}

pub(super) fn set_gate(active: bool) {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_library_set_hold_gate_locked(active) };
}

pub(super) fn hold_paths(writing: &CStr, removing: &CStr, check: &CStr) -> bool {
    unsafe { orbit_library_hold_paths(writing.as_ptr(), removing.as_ptr()) };
    let _lock = OrbitLock::acquire();
    unsafe { storage_path_downloading_locked(check.as_ptr()) }
}

fn reserve_drives(
    drives: &[Drive],
    device: Option<u64>,
    mount: &[u8],
    mut pending: impl FnMut(&Drive) -> u64,
) -> (u64, u64) {
    let mut reserved = 0u64;
    let mut writing = device.unwrap_or_default();
    for drive in drives.iter().filter(|drive| drive.matches(device, mount)) {
        reserved = reserved.saturating_add(pending(drive));
        if writing == 0 {
            writing = drive.device;
        }
    }
    (reserved, writing)
}

pub(super) fn reserve(target: &CStr, mount: &CStr, size: u64, room: u64) -> bool {
    let drives = connected_drives();
    let mut device = 0;
    let device =
        unsafe { orbit_library_target_device(target.as_ptr(), &mut device) }.then_some(device);
    let _lock = OrbitLock::acquire();
    let (reserved, writing) = reserve_drives(&drives, device, mount.to_bytes(), |drive| {
        pending_for_locked(
            text(&drive.id),
            text(&drive.root),
            drive.device,
            drive.inode,
        )
    });
    let fits = reserved <= room;
    if fits && writing != 0 {
        unsafe { orbit_library_set_hold_capacity_locked(writing, size) };
    }
    fits
}
