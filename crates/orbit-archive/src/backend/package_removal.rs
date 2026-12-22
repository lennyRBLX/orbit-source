use std::{
    ffi::{CStr, CString, c_char, c_int},
    ptr,
};

use super::super::extract::copy_text;
use super::{
    Document, Json, Lock, array, folder_of, json, receipt_path, receipt_path_with_cap,
    record_by_origin, records, remove, text, yes,
};
use super::{
    actions::{in_flight, lowercase_hex},
    files::ReceiptPin,
    tree::below,
};

unsafe extern "C" {
    fn orbit_package_download_plan(
        pin: *const ReceiptPin,
        error: *mut c_char,
        cap: usize,
    ) -> *mut Json;
    fn orbit_package_delete_download(
        pin: *const ReceiptPin,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_packages_registered_source(
    origin: *const c_char,
    source: *const c_char,
) -> bool {
    let (origin, source) = unsafe { (CStr::from_ptr(origin), CStr::from_ptr(source)) };
    let lock = Lock::acquire();
    record_by_origin(lock.state().receipts, origin).is_some_and(|record| {
        array(record, c"mountTargets").any(|target| {
            text(target, c"state") == c"registered"
                && receipt_path(record, text(target, c"path")).as_c_str() == source
        })
    })
}

fn installing(lock: &Lock) -> impl Iterator<Item = CString> + '_ {
    records(lock.state().receipts).flat_map(|record| {
        array(record, c"packages")
            .filter(|&item| in_flight(item))
            .map(move |item| receipt_path_with_cap(record, text(item, c"filename"), 2400))
    })
}

/// Listings may reuse one snapshot. Actions still check receipts under a live lock.
pub(in crate::backend) struct Installing(Vec<CString>);

impl Installing {
    pub(in crate::backend) fn snapshot() -> Option<Self> {
        let lock = Lock::acquire();
        let mut paths = Vec::new();
        for path in installing(&lock) {
            paths.try_reserve(1).ok()?;
            paths.push(path);
        }
        Some(Self(paths))
    }

    pub(in crate::backend) fn busy(&self, path: &CStr) -> bool {
        self.0
            .iter()
            .any(|target| below(target.to_bytes(), path.to_bytes()))
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_path_busy(path: *const c_char) -> bool {
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    let lock = Lock::acquire();
    installing(&lock).any(|target| below(target.to_bytes(), path))
}

struct Removal<'a> {
    origin: &'a CStr,
    snapshot: Document,
    deleting: bool,
}

impl Drop for Removal<'_> {
    fn drop(&mut self) {
        if self.deleting {
            let lock = Lock::acquire();
            if let Some(record) = record_by_origin(lock.state().receipts, self.origin) {
                remove(record, c"removingFiles");
                super::history_changed();
            }
        }
    }
}

fn claim(origin: &CStr, deleting: bool) -> Option<Removal<'_>> {
    let lock = Lock::acquire();
    let record = record_by_origin(lock.state().receipts, origin)?;
    if yes(record, c"stream")
        || yes(record, c"removingFiles")
        || folder_of(record) != c"homebrew"
        || text(record, c"state") == c"checking"
        || array(record, c"packages").any(|item| in_flight(item))
    {
        return None;
    }
    let snapshot = Document::copy(record)?;
    if deleting {
        remove(record, c"removingFiles");
        super::history_changed();
        let flag = unsafe { json::cJSON_AddBoolToObject(record, c"removingFiles".as_ptr(), 1) };
        if flag.is_null() {
            return None;
        }
    }
    Some(Removal {
        origin,
        snapshot,
        deleting,
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_remove_files(
    input: *const Json,
    code: *mut c_int,
    error: *mut c_char,
    cap: usize,
) -> *mut Json {
    let origin = text(input, c"origin");
    let action = text(input, c"action");
    let deleting = action == c"delete";
    if !lowercase_hex(origin, 32) || (action != c"preview" && !deleting) {
        unsafe {
            code.write(400);
            copy_text(
                error,
                cap,
                (/* i18n */c"Choose a completed PS5 transfer.").to_bytes(),
            );
        }
        return ptr::null_mut();
    }
    let Some(removal) = claim(origin, deleting) else {
        unsafe {
            code.write(409);
            copy_text(error, cap, (/* i18n */ c"Check the completed PS5 transfer before deleting its downloaded files.").to_bytes());
        }
        return ptr::null_mut();
    };

    let pin = ReceiptPin::from_record(removal.snapshot.ptr());
    let plan = unsafe { orbit_package_download_plan(&pin, error, cap) };
    let Some(plan) = Document::new(plan) else {
        unsafe { code.write(409) };
        return ptr::null_mut();
    };
    if deleting && unsafe { orbit_package_delete_download(&pin, error, cap) } != 0 {
        unsafe { code.write(409) };
        return ptr::null_mut();
    }
    let output = unsafe { json::cJSON_CreateObject() };
    super::attach(output, c"files", Some(plan));
    unsafe { code.write(200) };
    output
}
