use std::{
    borrow::Cow,
    ffi::{CStr, CString, c_char, c_int, c_void},
    net::Ipv4Addr,
};

use super::super::extract::copy_text;
use super::{
    Document, Json, Lock, Store, add_bool, add_number, append, array, cJSON_DetachItemViaPointer,
    field, hash_id, immutable_datum, json, leaf_ok, number, orbit_package_job_receipt,
    orbit_packages_persist_locked, package_platform_available, record_by_id, record_by_origin,
    records, relative, remove, set, text, yes,
};

unsafe extern "C" {
    fn orbit_storage_desktop_root() -> *const c_char;
    fn orbit_package_review(
        root: *const c_char,
        storage: *const c_char,
        name: *const c_char,
        origin: *const c_char,
    );
    fn cJSON_ReplaceItemViaPointer(parent: *mut Json, old: *mut Json, new: *mut Json) -> c_int;
}

type ActionResult = Result<(), (c_int, &'static CStr)>;

const SAVE_ERROR: (c_int, &CStr) = (
    503,
    /* i18n */ c"Could not save installation progress. No installation was started.",
);
const PATH_BUSY: (c_int, &CStr) = (
    409,
    /* i18n */ c"This is already being installed. Check its progress in Files.",
);

fn status(result: ActionResult, error: *mut c_char, cap: usize) -> c_int {
    match result {
        Ok(()) => 202,
        Err((code, message)) => {
            unsafe { copy_text(error, cap, message.to_bytes()) };
            code
        }
    }
}

fn ready(state: Store) -> bool {
    state.started && !state.stopping && !state.broken
}

pub(super) fn in_flight(package: *const Json) -> bool {
    matches!(
        text(package, c"state").to_bytes(),
        b"queued" | b"installing" | b"unconfirmed"
    )
}

fn any_active(receipts: *const Json) -> bool {
    records(receipts).any(|record| {
        array(record, c"packages").any(|package| {
            matches!(
                text(package, c"state").to_bytes(),
                b"queued" | b"installing"
            )
        })
    })
}

fn persist(lock: &Lock, record: *mut Json, before: Option<Document>) -> bool {
    lock.dirty();
    if orbit_packages_persist_locked() == 0 {
        lock.wake();
        return true;
    }

    let receipts = lock.state().receipts;
    if let Some(before) = before {
        if unsafe { cJSON_ReplaceItemViaPointer(receipts, record, before.ptr()) } != 0 {
            before.take();
        }
    } else {
        unsafe { json::cJSON_Delete(cJSON_DetachItemViaPointer(receipts, record)) };
    }
    lock.dirty();
    false
}

pub(super) fn reset_number(row: *mut Json, key: &CStr, value: i64) {
    remove(row, key);
    add_number(row, key, value);
}

fn reset_packages(row: *mut Json) {
    remove(row, c"packages");
    unsafe { json::cJSON_AddArrayToObject(row, c"packages".as_ptr()) };
}

pub(super) fn lowercase_hex(value: &CStr, length: usize) -> bool {
    let value = value.to_bytes();
    value.len() == length
        && value
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn visible_leaf(name: &CStr) -> bool {
    leaf_ok(name) && !name.to_bytes().starts_with(b".")
}

fn review_root<'a>(storage: &CStr, desktop: Option<&'a CStr>) -> Option<Cow<'a, CStr>> {
    match (storage.to_bytes(), desktop) {
        (b"desktop", Some(root)) => Some(Cow::Borrowed(root)),
        (b"internal", None) => Some(Cow::Borrowed(c"/data")),
        ([b'u', b's', b'b', b'0'..=b'7'] | [b'e', b'x', b't', b'0'..=b'7'], None) => Some(
            Cow::Owned(CString::new([b"/mnt/".as_slice(), storage.to_bytes()].concat()).ok()?),
        ),
        _ => None,
    }
}

fn desktop_root() -> Option<&'static CStr> {
    let root = unsafe { orbit_storage_desktop_root() };
    (!root.is_null()).then(|| unsafe { CStr::from_ptr(root) })
}

fn review(input: *const Json) -> ActionResult {
    let origin = text(input, c"origin");
    let name = text(input, c"filename");
    let storage = text(input, c"storageId");
    if !visible_leaf(name) || !lowercase_hex(origin, 32) {
        return Err((
            400,
            /* i18n */ c"Choose a completed PS5 transfer to check.",
        ));
    }
    let root = review_root(storage, desktop_root())
        .ok_or((400, /* i18n */ c"Choose a supported PS5 drive."))?;
    unsafe {
        orbit_package_review(
            root.as_ptr(),
            storage.as_ptr(),
            name.as_ptr(),
            origin.as_ptr(),
        )
    };
    let lock = Lock::acquire();
    record_by_origin(lock.state().receipts, origin)
        .map(|_| ())
        .ok_or((
            503,
            /* i18n */
            c"Could not record this completed transfer. Check Orbit's saved data.",
        ))
}

fn edit_action(state: Store, record: *mut Json, action: &CStr, package_id: &CStr) -> ActionResult {
    if yes(record, c"stream") && action != c"check" {
        return Err((
            409,
            /* i18n */ c"Manage this streaming installation in Orbit Zero.",
        ));
    }
    if action == c"scan" {
        if text(record, c"shadowMount") == c"none" {
            return Err((
                409,
                /* i18n */
                c"No ShadowMount game image or folder was found in this download.",
            ));
        }
        set(record, c"shadowMount", c"pending");
        set(
            record,
            c"shadowMountMessage",
            /* i18n */ c"Waiting for ShadowMount…",
        );
        reset_number(record, c"scanChecks", 0);
        reset_number(record, c"scanAfter", 0);
        reset_number(
            record,
            c"scanRevision",
            number(record, c"scanRevision").saturating_add(1),
        );
        for target in array(record, c"mountTargets") {
            set(target, c"state", c"pending");
            reset_number(target, c"checks", 0);
            reset_number(target, c"after", 0);
        }
        return Ok(());
    }
    if action == c"inspect" {
        if array(record, c"packages").any(|package| in_flight(package)) {
            return Err((
                409,
                /* i18n */
                c"Check the current installation before checking this download again.",
            ));
        }
        set(record, c"state", c"checking");
        reset_packages(record);
        return Ok(());
    }
    let package = record_by_id(field(record, c"packages"), package_id).ok_or((
        404,
        /* i18n */ c"Choose a package from this completed download.",
    ))?;
    match action.to_bytes() {
        b"check" => {
            if number(package, c"installJob") <= 0 {
                return Err((409, /* i18n */ c"Check the PS5 home screen. The console did not provide an installation ID; Orbit will not submit it twice."));
            }
            if text(package, c"state") != c"unconfirmed" {
                return Err((
                    409,
                    /* i18n */ c"This installation is not awaiting a status check.",
                ));
            }
            set(package, c"state", c"installing");
            reset_number(package, c"pollErrors", 0);
        }
        b"install" => {
            if !unsafe { package_platform_available(false) } {
                return Err((409, /* i18n */ c"Enable the local API on a ShadowMountPlus version that supports package installation."));
            }
            if any_active(state.receipts) {
                return Err((409, /* i18n */ c"Wait for the current installation, or check its status on the PS5 home screen."));
            }
            if !matches!(text(package, c"state").to_bytes(), b"ready" | b"error") {
                return Err((
                    409,
                    /* i18n */ c"This package is not ready to install.",
                ));
            }
            set(package, c"state", c"queued");
            set(package, c"message", /* i18n */ c"Waiting to install…");
        }
        _ => return Err((400, /* i18n */ c"Unknown installation action.")),
    }
    Ok(())
}

fn action_for(
    lock: &Lock,
    record: Option<*mut Json>,
    action: &CStr,
    package: &CStr,
) -> ActionResult {
    let before = record
        .map(|item| Document::copy(item).ok_or(SAVE_ERROR))
        .transpose()?;
    let state = lock.state();
    if !ready(state) {
        return Err((
            503,
            /* i18n */
            c"The package installer is unavailable. Your downloaded files are safe.",
        ));
    }
    let record = record.ok_or((
        404,
        /* i18n */ c"This completed download has not been checked yet.",
    ))?;
    if yes(record, c"removingFiles") {
        return Err((409, /* i18n */ c"Wait for file removal to finish."));
    }
    edit_action(state, record, action, package)?;
    if !persist(lock, record, before) {
        return Err((
            503,
            /* i18n */
            c"Could not save installation progress. Check console storage and try again.",
        ));
    }
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int {
    let action = text(input, c"action");
    let result = if action == c"review" {
        review(input)
    } else {
        let lock = Lock::acquire();
        let record = record_by_id(lock.state().receipts, text(input, c"downloadId"));
        action_for(&lock, record, action, text(input, c"packageId"))
    };
    status(result, error, cap)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_download_action(
    origin: *const c_char,
    action: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let origin = unsafe { CStr::from_ptr(origin) };
    let action = unsafe { CStr::from_ptr(action) };
    let (verb, offset) = if action.to_bytes().starts_with(b"install-") {
        (c"install", 8)
    } else if action.to_bytes().starts_with(b"check-") && action != c"check-packages" {
        (c"check", 6)
    } else if action == c"scan-library" {
        (c"scan", action.count_bytes())
    } else {
        (c"inspect", action.count_bytes())
    };
    let package = CStr::from_bytes_with_nul(&action.to_bytes_with_nul()[offset..])
        .expect("suffix from C string");
    let lock = Lock::acquire();
    let record = record_by_origin(lock.state().receipts, origin);
    status(action_for(&lock, record, verb, package), error, cap)
}

fn stream_peer(peer: &CStr, desktop: bool) -> Option<Ipv4Addr> {
    let peer = peer.to_str().ok()?.parse::<Ipv4Addr>().ok()?;
    (peer.is_private() || (desktop && peer.is_loopback())).then_some(peer)
}

fn stream_filename(name: &CStr) -> bool {
    visible_leaf(name)
        && name.count_bytes() <= 240
        && [b".pkg".as_slice(), b".fpkg", b".ffpkg"]
            .iter()
            .any(|suffix| {
                name.to_bytes()
                    .get(name.count_bytes().saturating_sub(suffix.len())..)
                    .is_some_and(|end| end.eq_ignore_ascii_case(suffix))
            })
}

fn stream(input: *const Json, peer: &CStr) -> ActionResult {
    const INPUT: (c_int, &CStr) = (
        400,
        /* i18n */ c"Choose a completed package in Orbit Zero.",
    );
    let origin = text(input, c"streamId");
    let token = text(input, c"token");
    let name = text(input, c"filename");
    let peer = stream_peer(peer, desktop_root().is_some()).ok_or(INPUT)?;
    let port = json::integer(field(input, c"port"), 1024, 65535).ok_or(INPUT)?;
    let size =
        json::integer(field(input, c"sizeBytes"), 0x440, 9_007_199_254_740_991).ok_or(INPUT)?;
    if !lowercase_hex(origin, 32) || !lowercase_hex(token, 64) || !stream_filename(name) {
        return Err(INPUT);
    }
    let url = CString::new(format!(
        "http://{peer}:{port}/orbit-package/{}.pkg",
        token.to_string_lossy()
    ))
    .expect("stream URL contains validated ASCII");

    let lock = Lock::acquire();
    let state = lock.state();
    if !ready(state) || !unsafe { package_platform_available(true) } {
        return Err((
            503,
            /* i18n */
            c"The PS5 package installer is unavailable. Check Orbit and your jailbreak.",
        ));
    }
    if let Some(old) = record_by_origin(state.receipts, origin) {
        return if yes(old, c"stream") && text(old, c"streamUrl") == url.as_c_str() {
            Ok(())
        } else {
            Err((
                409,
                /* i18n */ c"This installation belongs to a different computer session.",
            ))
        };
    }
    if any_active(state.receipts) {
        return Err((
            409,
            /* i18n */
            c"Finish the current installation or check its status before starting another.",
        ));
    }

    let receipt = Document::new(unsafe { json::cJSON_CreateObject() }).ok_or(SAVE_ERROR)?;
    let package = Document::new(unsafe { json::cJSON_CreateObject() }).ok_or(SAVE_ERROR)?;
    let row = receipt.ptr();
    for (key, value) in [
        (c"id", hash_id(origin.to_bytes()).as_c_str()),
        (c"origin", origin),
        (c"output", name),
        (c"title", name),
        (c"state", c"ready"),
        (c"shadowMount", c"none"),
        (c"delivery", c"stream"),
        (c"streamUrl", url.as_c_str()),
    ] {
        set(row, key, value);
    }
    add_bool(row, c"stream", true);
    let item = package.ptr();
    set(item, c"id", c"000000000001");
    set(item, c"filename", name);
    add_number(item, c"sizeBytes", size);
    set(item, c"state", c"queued");
    set(
        item,
        c"message",
        /* i18n */ c"Waiting to install from your computer…",
    );
    let packages = unsafe { json::cJSON_AddArrayToObject(row, c"packages".as_ptr()) };
    if append(packages, package) && append(state.receipts, receipt) && persist(&lock, row, None) {
        Ok(())
    } else {
        Err(SAVE_ERROR)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_stream(
    input: *const Json,
    peer: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let peer = unsafe { CStr::from_ptr(peer) };
    status(stream(input, peer), error, cap)
}

fn begin_path(job: *const c_void, folder: &CStr, output: &CStr, origin: &CStr) -> ActionResult {
    if (folder != c"." && !relative(folder)) || !visible_leaf(output) {
        return Err((
            400,
            /* i18n */ c"Choose a PKG file, game image or game folder.",
        ));
    }
    let lock = Lock::acquire();
    let state = lock.state();
    if !ready(state) || state.receipts.is_null() {
        return Err((
            503,
            /* i18n */ c"The package installer is unavailable. Your files are safe.",
        ));
    }
    if let Some(row) = record_by_origin(state.receipts, origin) {
        if array(row, c"packages").any(|package| in_flight(package))
            || text(row, c"state") == c"checking"
            || matches!(
                text(row, c"shadowMount").to_bytes(),
                b"pending" | b"requested"
            )
        {
            return Err(PATH_BUSY);
        }
        let before = Document::copy(row).ok_or(SAVE_ERROR)?;
        set(row, c"state", c"checking");
        set(row, c"message", /* i18n */ c"Checking files…");
        reset_packages(row);
        set(row, c"shadowMount", c"none");
        set(row, c"shadowMountMessage", c"");
        reset_number(row, c"scanChecks", 0);
        reset_number(row, c"scanAfter", 0);
        remove(row, c"autoInstall");
        add_bool(row, c"autoInstall", true);
        return persist(&lock, row, Some(before))
            .then_some(())
            .ok_or(SAVE_ERROR);
    }

    let facts = unsafe { orbit_package_job_receipt(job) };
    let root = unsafe { CStr::from_ptr(facts.root) };
    let storage = unsafe { CStr::from_ptr(facts.storage) };
    let mut identity = [
        root.to_bytes(),
        b"\n",
        folder.to_bytes(),
        b"/",
        output.to_bytes(),
        b"\n",
        origin.to_bytes(),
    ]
    .concat();
    identity.truncate(1899);
    let id = hash_id(&identity);
    if record_by_id(state.receipts, &id).is_some() {
        return Err(PATH_BUSY);
    }
    let receipt = Document::new(unsafe { json::cJSON_CreateObject() }).ok_or(SAVE_ERROR)?;
    let row = receipt.ptr();
    for (key, value) in [
        (c"id", id.as_c_str()),
        (c"origin", origin),
        (c"root", root),
        (c"storageId", storage),
        (c"folder", folder),
        (c"output", output),
        (c"title", output),
        (c"device", immutable_datum(facts.device).as_c_str()),
        (c"inode", immutable_datum(facts.inode).as_c_str()),
        (c"state", c"checking"),
        (c"message", /* i18n */ c"Checking files…"),
        (c"shadowMount", c"none"),
    ] {
        set(row, key, value);
    }
    reset_packages(row);
    add_bool(row, c"autoScan", true);
    add_bool(row, c"autoInstall", true);
    if append(state.receipts, receipt) && persist(&lock, row, None) {
        Ok(())
    } else {
        Err(SAVE_ERROR)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_install_path(
    job: *const c_void,
    folder: *const c_char,
    output: *const c_char,
    origin: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let (folder, output, origin) = unsafe {
        (
            CStr::from_ptr(folder),
            CStr::from_ptr(output),
            CStr::from_ptr(origin),
        )
    };
    status(begin_path(job, folder, output, origin), error, cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_stream_admission_accepts_only_local_ipv4_and_visible_packages() {
        assert!(stream_peer(c"10.0.0.4", false).is_some());
        assert!(stream_peer(c"172.16.0.4", false).is_some());
        assert!(stream_peer(c"172.32.0.4", false).is_none());
        assert!(stream_peer(c"192.168.0.4", false).is_some());
        assert!(stream_peer(c"127.0.0.1", false).is_none());
        assert!(stream_peer(c"127.0.0.1", true).is_some());
        assert!(stream_peer(c"127.00.0.1", true).is_none());
        assert!(stream_peer(c"::ffff:192.168.0.4", true).is_none());
        assert!(stream_filename(c"Game.FFPKG"));
        assert!(!stream_filename(c"../Game.pkg"));
        assert!(!stream_filename(c".pkg"));
        assert!(!lowercase_hex(c"fF", 2));
    }

    #[test]
    fn review_only_accepts_platform_drives() {
        assert_eq!(review_root(c"ext7", None).as_deref(), Some(c"/mnt/ext7"));
        assert_eq!(review_root(c"usb0", None).as_deref(), Some(c"/mnt/usb0"));
        assert_eq!(review_root(c"internal", None).as_deref(), Some(c"/data"));
        assert!(review_root(c"ext8", None).is_none());
        assert!(review_root(c"desktop", None).is_none());
        assert!(review_root(c"internal", Some(c"/desktop")).is_none());
        assert_eq!(
            review_root(c"desktop", Some(c"/desktop")).as_deref(),
            Some(c"/desktop")
        );
    }
}
