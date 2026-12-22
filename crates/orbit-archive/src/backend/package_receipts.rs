use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{self, ErrorKind},
    os::fd::{AsRawFd, RawFd},
    ptr::{self, NonNull},
    sync::atomic::{AtomicU64, Ordering},
};

use sha2::{Digest, Sha256};

use super::{
    extract::leaf_ok,
    fs,
    json::{self, Json},
    release::{Release, text as release_text},
    remote_release::hex,
    state_lock::OrbitLock,
};

#[path = "package_actions.rs"]
mod actions;
#[path = "package_scan.rs"]
mod scan;

#[path = "package_files.rs"]
mod files;
#[path = "package_removal.rs"]
mod removal;
pub(super) use removal::Installing;
#[path = "package_tree.rs"]
mod tree;
#[path = "package_worker.rs"]
mod worker;
#[path = "package_reclaim_install.rs"]
mod reclaim_install;

#[path = "package_installation.rs"]
pub(super) mod installation;

const DATABASE: &CStr = c"installations.json";
const TEMPORARY: &CStr = c"installations.tmp";
const DB_LIMIT: usize = 8 * 1024 * 1024;
const PACKAGE_LIMIT: usize = 64;
const CHAIN_KEY: &CStr = c"installAfter";

#[repr(C)]
#[derive(Clone, Copy)]
struct Store {
    receipts: *mut Json,
    started: bool,
    stopping: bool,
    dirty: bool,
    broken: bool,
}

// Native callers and Rust share one package mutex while reading or changing these fields.
#[unsafe(no_mangle)]
static mut orbit_package_store: Store = Store {
    receipts: ptr::null_mut(),
    started: false,
    stopping: false,
    dirty: false,
    broken: false,
};

#[repr(C)]
struct JobReceipt {
    release: *const Release,
    root: *const c_char,
    storage: *const c_char,
    id: *const c_char,
    status: *const c_char,
    output: *const c_char,
    install_after: *const c_char,
    device: u64,
    inode: u64,
    auto_install: bool,
    replacement: bool,
}

unsafe extern "C" {
    fn orbit_package_lock();
    fn orbit_package_unlock();
    fn orbit_package_wake_locked();
    fn orbit_package_job_receipt(job: *const c_void) -> JobReceipt;
    fn orbit_state_dir() -> RawFd;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn release_download_title(release: *const Release, out: *mut c_char, cap: usize);
    fn package_platform_available(stream: bool) -> bool;
    fn cJSON_DetachItemViaPointer(parent: *mut Json, child: *mut Json) -> *mut Json;
    fn cJSON_CreateNull() -> *mut Json;
    fn json_int(object: *const Json, key: *const c_char) -> i64;
}

struct Lock(std::marker::PhantomData<*mut ()>);

impl Lock {
    fn acquire() -> Self {
        unsafe { orbit_package_lock() };
        Self(std::marker::PhantomData)
    }

    fn state(&self) -> Store {
        unsafe { ptr::addr_of!(orbit_package_store).read() }
    }

    fn dirty(&self) {
        history_changed();
        unsafe { ptr::addr_of_mut!(orbit_package_store.dirty).write(true) };
    }

    fn replace(&self, records: *mut Json) {
        history_changed();
        let previous = self.state().receipts;
        unsafe {
            ptr::addr_of_mut!(orbit_package_store.receipts).write(records);
            json::cJSON_Delete(previous);
        }
    }

    fn wake(&self) {
        unsafe { orbit_package_wake_locked() };
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { orbit_package_unlock() };
    }
}

struct Document(NonNull<Json>);

impl Document {
    fn new(raw: *mut Json) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn copy(raw: *const Json) -> Option<Self> {
        Self::new(unsafe { json::cJSON_Duplicate(raw, 1) })
    }

    fn ptr(&self) -> *mut Json {
        self.0.as_ptr()
    }

    fn take(self) -> *mut Json {
        let raw = self.ptr();
        std::mem::forget(self);
        raw
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.ptr()) };
    }
}

fn field(item: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(item, key.as_ptr()) }
}

fn text<'a>(item: *const Json, key: &CStr) -> &'a CStr {
    unsafe { json::text(item, key) }
}

fn yes(item: *const Json, key: &CStr) -> bool {
    unsafe { json::cJSON_IsTrue(field(item, key)) != 0 }
}

fn number(item: *const Json, key: &CStr) -> i64 {
    unsafe { json_int(item, key.as_ptr()) }
}

fn array(parent: *const Json, key: &CStr) -> impl Iterator<Item = *mut Json> {
    unsafe { json::children(field(parent, key)) }.map(<*const Json>::cast_mut)
}

fn records(parent: *const Json) -> impl Iterator<Item = *mut Json> {
    unsafe { json::children(parent) }.map(<*const Json>::cast_mut)
}

fn remove(item: *mut Json, key: &CStr) {
    unsafe { json::cJSON_DeleteItemFromObjectCaseSensitive(item, key.as_ptr()) };
}

fn set(item: *mut Json, key: &CStr, value: &CStr) {
    remove(item, key);
    unsafe { json::add_text(item, key, value) };
}

fn add_number(item: *mut Json, key: &CStr, value: i64) {
    unsafe { json::cJSON_AddNumberToObject(item, key.as_ptr(), value as f64) };
}

fn add_bool(item: *mut Json, key: &CStr, value: bool) {
    unsafe { json::cJSON_AddBoolToObject(item, key.as_ptr(), value.into()) };
}

fn attach(item: *mut Json, key: &CStr, value: Option<Document>) {
    if let Some(value) = value
        && unsafe { json::cJSON_AddItemToObject(item, key.as_ptr(), value.ptr()) } != 0
    {
        value.take();
    }
}

fn append(list: *mut Json, item: Document) -> bool {
    if unsafe { json::cJSON_AddItemToArray(list, item.ptr()) } == 0 {
        return false;
    }
    item.take();
    true
}

fn copy_field(target: *mut Json, key: &CStr, source: *const Json) {
    remove(target, key);
    attach(target, key, Document::copy(field(source, key)));
}

fn record_by_id(parent: *const Json, id: &CStr) -> Option<*mut Json> {
    records(parent).find(|&record| text(record, c"id") == id)
}

fn record_by_origin(parent: *const Json, origin: &CStr) -> Option<*mut Json> {
    if origin.is_empty() {
        return None;
    }
    records(parent).find(|&record| text(record, c"origin") == origin)
}

fn relative(path: &CStr) -> bool {
    let bytes = path.to_bytes();
    !bytes.is_empty()
        && bytes.len() < 768
        && bytes.split(|&byte| byte == b'/').all(|part| {
            !part.starts_with(b".") && CString::new(part).is_ok_and(|part| leaf_ok(&part))
        })
}

fn hash_id(input: &[u8]) -> CString {
    let digest = Sha256::digest(input);
    let mut hexed = Vec::with_capacity(16);
    hex(&digest[..8], &mut hexed);
    CString::new(hexed).expect("hex is terminated")
}

fn immutable_datum(value: u64) -> CString {
    CString::new(value.to_string()).expect("integer contains no NUL")
}

fn mark_remount(record: *mut Json) {
    if yes(record, c"stream") || !text(record, c"shadowMount").is_empty() {
        return;
    }
    let mut mountable = false;
    for target in array(record, c"mountTargets") {
        set(target, c"state", c"available");
        mountable = true;
    }
    set(
        record,
        c"shadowMount",
        if mountable { c"available" } else { c"none" },
    );
    if mountable
        && text(record, c"state") == c"error"
        && text(record, c"message").to_bytes().starts_with(
            /* i18n */ c"Orbit no longer mounts game images.".to_bytes(),
        )
    {
        set(record, c"state", c"ready");
        set(record, c"message", c"");
    }
}

fn restore_document(document: &Document) -> bool {
    if unsafe { json::cJSON_IsArray(document.ptr()) } == 0 {
        return false;
    }
    for record in records(document.ptr()) {
        remove(record, c"removingFiles");
        let output = text(record, c"output");
        let folder = text(record, c"folder");
        let packages = field(record, c"packages");
        if text(record, c"id").count_bytes() != 16
            || !relative(output)
            || output.to_bytes().contains(&b'/')
            || (!folder.is_empty() && folder != c"." && !relative(folder))
            || unsafe {
                json::cJSON_IsArray(packages) == 0
                    || json::cJSON_GetArraySize(packages) as usize > PACKAGE_LIMIT
            }
        {
            return false;
        }
        for package in array(record, c"packages") {
            if !relative(text(package, c"filename")) || text(package, c"id").count_bytes() != 12 {
                return false;
            }
            // Orbit's own freeing installation stays "installing": its thread
            // is gone, so the worker cleans up after it (reclaim_install::recover).
            let reclaiming = yes(package, c"reclaim") && text(package, c"state") == c"installing";
            if restart_requires_confirmation(text(package, c"state")) && !reclaiming {
                set(package, c"state", c"unconfirmed");
                set(
                    package,
                    c"message",
                    /* i18n */
                    c"Orbit restarted. Check installation status before trying again.",
                );
            }
        }
        mark_remount(record);
    }
    true
}

fn restart_requires_confirmation(state: &CStr) -> bool {
    matches!(state.to_bytes(), b"installing" | b"queued")
}

fn read_database(dir: RawFd) -> io::Result<Option<Vec<u8>>> {
    fs::read_snapshot(dir, DATABASE, 1..=DB_LIMIT, true)
}

fn write_database(dir: RawFd, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > DB_LIMIT {
        return Err(ErrorKind::InvalidData.into());
    }
    let fd = fs::open_at(
        dir,
        TEMPORARY,
        libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0o600,
    )?;
    let stamp = fs::metadata(fd.as_raw_fd(), None)?;
    if !stamp.is_file() || stamp.links != 1 {
        return Err(ErrorKind::InvalidData.into());
    }
    let file = File::from(fd);
    file.set_len(0)?;
    fs::write_and_rename(dir, TEMPORARY, DATABASE, file, bytes)?;
    fs::sync(dir)
}

fn load(lock: &Lock) -> io::Result<()> {
    let Some(text) = read_database(unsafe { orbit_state_dir() })? else {
        return Ok(());
    };
    let parsed = Document::new(unsafe {
        json::cJSON_ParseWithLengthOpts(text.as_ptr().cast(), text.len(), ptr::null_mut(), 1)
    })
    .ok_or(ErrorKind::InvalidData)?;
    if !restore_document(&parsed) {
        return Err(ErrorKind::InvalidData.into());
    }
    lock.replace(parsed.take());
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn packages_init() {
    let lock = Lock::acquire();
    lock.replace(unsafe { json::cJSON_CreateArray() });
    if load(&lock).is_err() {
        unsafe { ptr::addr_of_mut!(orbit_package_store.broken).write(true) };
    }
}

/// The native caller holds the package mutex. A failed replacement leaves the dirty flag set
/// by its caller, which can restore the prior in-memory receipt before retrying.
#[unsafe(no_mangle)]
extern "C" fn orbit_packages_persist_locked() -> c_int {
    let snapshot = unsafe { ptr::addr_of!(orbit_package_store).read() };
    if snapshot.broken {
        return -1;
    }
    let encoded = unsafe { json::cJSON_PrintUnformatted(snapshot.receipts) };
    if encoded.is_null() {
        return -1;
    }
    let bytes = unsafe { CStr::from_ptr(encoded) }.to_bytes();
    let saved = write_database(unsafe { orbit_state_dir() }, bytes);
    unsafe { json::cJSON_free(encoded.cast()) };
    if saved.is_ok() {
        unsafe { ptr::addr_of_mut!(orbit_package_store.dirty).write(false) };
        0
    } else {
        -1
    }
}

fn packages_finished(record: *const Json) -> bool {
    array(record, c"packages").all(|package| {
        matches!(
            text(package, c"state").to_bytes(),
            b"ready" | b"installed" | b"error" | b"blocked"
        )
    })
}

pub(super) fn blocks_shutdown() -> bool {
    let lock = Lock::acquire();
    let state = lock.state();
    if state.broken || state.receipts.is_null() {
        return true;
    }
    records(state.receipts).any(|record| {
        // Checking, pending mounts, unconfirmed installs and unknown states
        // all block shutdown. A concluded mount check can be unconfirmed.
        yes(record, c"removingFiles")
            || !matches!(text(record, c"state").to_bytes(), b"ready" | b"error")
            || !matches!(
                text(record, c"shadowMount").to_bytes(),
                b"none" | b"available" | b"registered" | b"unavailable" | b"unconfirmed"
            )
            || unsafe { json::cJSON_IsArray(field(record, c"packages")) == 0 }
            || !packages_finished(record)
    })
}

fn settled_receipt(record: *const Json) -> bool {
    matches!(text(record, c"state").to_bytes(), b"ready" | b"error")
        && !yes(record, c"removingFiles")
        && !yes(record, c"autoInstall")
        && matches!(
            text(record, c"shadowMount").to_bytes(),
            b"none" | b"available" | b"registered" | b"unavailable"
        )
        && packages_finished(record)
        && array(record, c"mountTargets").all(|target| {
            matches!(
                text(target, c"state").to_bytes(),
                b"registered" | b"available" | b"unavailable"
            )
        })
}

fn queue_origin(origin: &CStr) -> bool {
    origin.count_bytes() == 16
        && origin
            .to_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

// Both queue membership and receipt eligibility affect the same projection.
// Producers hold one of the two locks. Only a completed pass under both locks
// can acknowledge changes, including those made by pruning itself.
static HISTORY: AtomicU64 = AtomicU64::new(1);

pub(super) fn history_changed() {
    HISTORY.fetch_add(1, Ordering::Release);
}

fn prune_history(checked: &mut u64) {
    if *checked == HISTORY.load(Ordering::Acquire) {
        return;
    }
    // Queue serialization calls packages_for_download with orbit.mutex already held.
    let _orbit = OrbitLock::acquire();
    let lock = Lock::acquire();
    let state = lock.state();
    if state.receipts.is_null() || state.broken || state.stopping {
        return;
    }
    let mut before = None;
    let mut cursor = unsafe { (*state.receipts).child.cast_mut() };
    while !cursor.is_null() {
        let next = unsafe { (*cursor).next.cast_mut() };
        let origin = text(cursor, c"origin");
        if !yes(cursor, c"stream")
            && queue_origin(origin)
            && settled_receipt(cursor)
            && unsafe { job_find(origin.as_ptr()).is_null() }
        {
            if before.is_none() {
                before = Document::copy(state.receipts);
                if before.is_none() {
                    return;
                }
            }
            unsafe { json::cJSON_Delete(cJSON_DetachItemViaPointer(state.receipts, cursor)) };
            lock.dirty();
        }
        cursor = next;
    }
    if let Some(before) = before
        && orbit_packages_persist_locked() != 0
    {
        lock.replace(before.take());
        // The replacement may have reached disk before its directory sync failed.
        lock.dirty();
        return;
    }
    *checked = HISTORY.load(Ordering::Acquire);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_completed(
    job: *const c_void,
    origin: *const c_char,
    output: *const c_char,
    scan: bool,
) {
    if output.is_null() {
        return;
    }
    let output = unsafe { CStr::from_ptr(output) };
    if !leaf_ok(output) || output.to_bytes().starts_with(b".") {
        return;
    }
    let lock = Lock::acquire();
    let state = lock.state();
    let origin = unsafe { CStr::from_ptr(origin) };
    if state.receipts.is_null()
        || state.stopping
        || state.broken
        || record_by_origin(state.receipts, origin).is_some()
    {
        return;
    }
    let facts = unsafe { orbit_package_job_receipt(job) };
    let root = unsafe { CStr::from_ptr(facts.root) };
    let mut identity = root.to_bytes().to_vec();
    identity.push(b'\n');
    identity.extend_from_slice(output.to_bytes());
    identity.push(b'\n');
    identity.extend_from_slice(origin.to_bytes());
    identity.truncate(1099);
    let id = hash_id(&identity);
    if record_by_id(state.receipts, &id).is_some() {
        return;
    }
    let Some(record) = Document::new(unsafe { json::cJSON_CreateObject() }) else {
        return;
    };
    let release = unsafe { &*facts.release };
    let row = record.ptr();
    for (key, value) in [
        (c"id", &*id),
        (c"origin", origin),
        (c"root", root),
        (c"storageId", unsafe { CStr::from_ptr(facts.storage) }),
        (c"output", output),
    ] {
        unsafe { json::add_text(row, key, value) };
    }
    let mut display = [0; 512];
    unsafe { release_download_title(facts.release, display.as_mut_ptr(), display.len()) };
    let display = release_text(&display);
    unsafe {
        json::add_text(
            row,
            c"title",
            if display.is_empty() { output } else { display },
        )
    };
    if !release_text(&release.addon_id).is_empty() {
        for (key, value) in [
            (c"addonId", release_text(&release.addon_id)),
            (c"baseGameId", release_text(&release.base_game_id)),
            (c"addonType", release_text(&release.addon_type)),
            (c"baseGameTitle", release_text(&release.base_title)),
            (c"contentId", release_text(&release.content_id)),
        ] {
            unsafe { json::add_text(row, key, value) };
        }
        let requirements = release_text(&release.requirements);
        attach(
            row,
            c"requirements",
            Document::new(unsafe {
                json::cJSON_ParseWithLength(
                    requirements.as_ptr(),
                    requirements.to_bytes_with_nul().len(),
                )
            }),
        );
    }
    unsafe {
        json::add_text(row, c"device", &immutable_datum(facts.device));
        json::add_text(row, c"inode", &immutable_datum(facts.inode));
        json::add_text(row, c"state", c"checking");
        json::add_text(row, c"message", c"Checking downloaded files…");
        json::cJSON_AddArrayToObject(row, c"packages".as_ptr());
    }
    add_bool(row, c"autoScan", scan || facts.auto_install);
    let package = matches!(release_text(&release.format).to_bytes(), b"PKG" | b"FPKG");
    if facts.replacement {
        unsafe {
            json::add_text(row, c"replacementTitleId", release_text(&release.title_id));
            json::add_text(row, c"replacementPlatform", release_text(&release.platform));
        }
        add_bool(row, c"replacementPackage", package);
    }
    if facts.auto_install {
        add_bool(row, c"autoInstall", true);
        let after = unsafe { CStr::from_ptr(facts.install_after) };
        if !after.is_empty() {
            unsafe { json::add_text(row, CHAIN_KEY, after) };
        }
    }
    if release.remote_page && release_text(&release.compression).is_empty() && package {
        add_bool(row, c"packageOutput", true);
    }
    unsafe { json::add_text(row, c"shadowMount", c"none") };
    if !append(state.receipts, record) {
        return;
    }
    lock.dirty();
    if orbit_packages_persist_locked() != 0 {
        unsafe { json::cJSON_Delete(cJSON_DetachItemViaPointer(state.receipts, row)) };
        lock.dirty();
    } else {
        lock.wake();
    }
}

fn folder_of<'a>(record: *const Json) -> &'a CStr {
    let folder = text(record, c"folder");
    match folder.to_bytes() {
        b"" => c"homebrew",
        b"." => c"",
        _ => folder,
    }
}

fn receipt_path(record: *const Json, name: &CStr) -> CString {
    receipt_path_with_cap(record, name, 1900)
}

fn receipt_path_with_cap(record: *const Json, name: &CStr, capacity: usize) -> CString {
    let folder = folder_of(record).to_bytes();
    let mut path = text(record, c"root").to_bytes().to_vec();
    if !folder.is_empty() {
        path.push(b'/');
        path.extend_from_slice(folder);
    }
    path.push(b'/');
    path.extend_from_slice(name.to_bytes());
    path.truncate(capacity - 1);
    CString::new(path).expect("receipt path from C strings")
}

fn public_record(record: *const Json, state: Store) -> Option<Document> {
    let public = Document::new(unsafe { json::cJSON_CreateObject() })?;
    let out = public.ptr();
    for name in [
        c"id",
        c"origin",
        c"state",
        c"message",
        c"shadowMount",
        c"shadowMountMessage",
        c"storageId",
        c"output",
        c"title",
        c"addonId",
        c"baseGameId",
        c"baseGameTitle",
        c"addonType",
        c"contentId",
        c"delivery",
        CHAIN_KEY,
        c"chain",
        c"chainTitle",
    ] {
        unsafe { json::add_text(out, name, text(record, name)) };
    }
    add_bool(out, c"autoInstall", yes(record, c"autoInstall"));
    for name in [c"requirements", c"verifications"] {
        attach(out, name, Document::copy(field(record, name)));
    }
    let stream = yes(record, c"stream");
    let path = if stream {
        c"".to_owned()
    } else {
        receipt_path(record, text(record, c"output"))
    };
    unsafe { json::add_text(out, c"path", &path) };
    add_bool(
        out,
        c"available",
        state.started && !state.broken && unsafe { package_platform_available(stream) },
    );
    let packages = unsafe { json::cJSON_AddArrayToObject(out, c"packages".as_ptr()) };
    for package in array(record, c"packages") {
        let item = Document::new(unsafe { json::cJSON_CreateObject() })?;
        for name in [
            c"id",
            c"filename",
            c"state",
            c"message",
            c"platform",
            c"contentId",
        ] {
            unsafe { json::add_text(item.ptr(), name, text(package, name)) };
        }
        add_number(item.ptr(), c"received", number(package, c"received"));
        add_number(item.ptr(), c"total", number(package, c"total"));
        append(packages, item);
    }
    Some(public)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_packages_for_download(origin: *const c_char) -> *mut Json {
    let origin = unsafe { CStr::from_ptr(origin) };
    let lock = Lock::acquire();
    let state = lock.state();
    record_by_origin(state.receipts, origin)
        .and_then(|row| public_record(row, state))
        .map_or_else(|| unsafe { cJSON_CreateNull() }, Document::take)
}

#[unsafe(no_mangle)]
extern "C" fn packages_status() -> *mut Json {
    let lock = Lock::acquire();
    let state = lock.state();
    let body = unsafe { json::cJSON_CreateObject() };
    let downloads = unsafe { json::cJSON_AddArrayToObject(body, c"downloads".as_ptr()) };
    add_bool(
        body,
        c"available",
        state.started && !state.broken && unsafe { package_platform_available(false) },
    );
    let message = if state.broken {
        /* i18n */
        c"Installation history could not be read. Your downloads are safe; check Orbit's saved data before installing."
    } else {
        c""
    };
    unsafe { json::add_text(body, c"message", message) };
    for row in records(state.receipts) {
        if let Some(record) = public_record(row, state) {
            append(downloads, record);
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_classify_interruptions_and_refuse_unsafe_staging() {
        // retired origins and interrupted installations are classified conservatively
        {
            assert!(queue_origin(c"12345678abcdefab"));
            for value in [
                c"12345678ABCDEFAB",
                c"files-a100203040",
                c"12345678abcdefab12345678abcdefab",
            ] {
                assert!(!queue_origin(value));
            }
            assert!(restart_requires_confirmation(c"installing"));
            assert!(restart_requires_confirmation(c"queued"));
            assert!(!restart_requires_confirmation(c"unconfirmed"));
            assert!(!restart_requires_confirmation(c"installed"));
            assert!(relative(c"games/Example.pkg"));
            assert!(!relative(c"games//Example.pkg"));
            assert!(!relative(c"games/../Example.pkg"));
            assert!(!relative(c".staging/Example.pkg"));
            assert!(!relative(c"games/Example.pkg/"));
        }
        // receipt replacement refuses shared or symlinked staging without losing the database
        {
            use std::os::unix::fs::{PermissionsExt, symlink};

            let root = tempfile::tempdir().unwrap();
            let dir = File::open(root.path()).unwrap();
            let fd = dir.as_raw_fd();
            write_database(fd, b"[]").unwrap();
            let file = root.path().join("installations.json");
            let pending = root.path().join("installations.tmp");
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            std::fs::hard_link(&file, &pending).unwrap();
            assert!(write_database(fd, b"invalid").is_err());
            std::fs::remove_file(&pending).unwrap();
            symlink(&file, &pending).unwrap();
            assert!(write_database(fd, b"invalid").is_err());
            assert_eq!(read_database(fd).unwrap().unwrap(), b"[]\0");
            std::fs::remove_file(pending).unwrap();
            write_database(fd, b"[{}]").unwrap();
            assert_eq!(read_database(fd).unwrap().unwrap(), b"[{}]\0");
        }
    }
}
