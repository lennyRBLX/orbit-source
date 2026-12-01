//! Drive identity and signed-link storage shared by pasted-link downloads.
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};

unsafe extern "C" {
    fn orbit_link_visit_drive_locked(
        id: *const c_char,
        context: *mut c_void,
        visit: unsafe extern "C" fn(*mut c_void, *const c_void, u64, u64),
    );
    fn OPENSSL_cleanse(data: *mut c_void, length: usize);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DriveIdentity {
    device: u64,
    inode: u64,
}

/// Visits the named drive while the caller holds orbit.mutex.
pub(super) fn with_drive_locked<F, Result>(id: &CStr, visit: F) -> Option<Result>
where
    F: FnOnce(*const c_void, DriveIdentity) -> Result,
{
    unsafe extern "C" fn receive<F, Result>(
        context: *mut c_void,
        storage: *const c_void,
        device: u64,
        inode: u64,
    ) where
        F: FnOnce(*const c_void, DriveIdentity) -> Result,
    {
        let (visit, result) = unsafe { &mut *context.cast::<(Option<F>, Option<Result>)>() };
        if let Some(visit) = visit.take() {
            *result = Some(visit(storage, DriveIdentity { device, inode }));
        }
    }
    let mut context = (Some(visit), None::<Result>);
    unsafe {
        orbit_link_visit_drive_locked(
            id.as_ptr(),
            ptr::from_mut(&mut context).cast(),
            receive::<F, Result>,
        )
    };
    context.1
}

/// A private download link, cleansed when dropped.
pub(super) struct SignedUrl(pub(super) [c_char; 2048]);

impl Drop for SignedUrl {
    fn drop(&mut self) {
        unsafe { OPENSSL_cleanse(self.0.as_mut_ptr().cast(), self.0.len()) };
    }
}
