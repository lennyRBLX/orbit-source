use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    mem::MaybeUninit,
    os::fd::AsRawFd,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use super::{
    extract::copy_text,
    fs,
    http_response::{Message, Request, Response},
    json::{self, Json},
    queue::job_action_locked,
    queue_storage::{open_directory, partial_name},
    release::text,
    state_lock::{JobSnapshot, OrbitLock},
};

const STALE: &CStr = c"This item changed. Check the list again.";
const START_FAILED: &CStr = c"Orbit couldn't start deleting. Try again.";
const ID_CAP: usize = 112;

type Failure = (c_int, &'static CStr);

#[repr(C)]
struct Drive {
    id: [c_char; 24],
    label: [c_char; 64],
    root: [c_char; 512],
    free: u64,
    total: u64,
    device: u64,
    inode: u64,
}

#[repr(C)]
struct Job {
    id: *const c_char,
    storage: *const c_char,
    status: *const c_char,
    title: *const c_char,
    filename: *const c_char,
    device: u64,
    removing: bool,
    archive_kept: bool,
}

unsafe extern "C" {
    fn orbit_space_drive(id: *const c_char, drive: *mut Drive) -> bool;
    fn orbit_space_pending_locked(drive: *const Drive) -> u64;
    fn orbit_space_job(job: *const c_void) -> Job;
    fn orbit_space_archive_deleted_locked(job: *mut c_void);
    fn orbit_space_max_items() -> usize;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn storage_rebind_locked(job: *mut c_void) -> bool;
    fn state_save_locked() -> c_int;
    fn files_kept_archive_size(job: *const c_void) -> i64;
    fn files_delete_kept_archive(
        job: *const c_void,
        freed: *mut i64,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn packages_space_leftovers(storage: *const c_char) -> *mut Json;
    fn packages_space_delete(
        receipt: *const c_char,
        package: *const c_char,
        freed: *mut i64,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn library_space_games(root: *const c_char) -> *mut Json;
    fn library_action(request: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn library_action_result(request: *const c_char) -> *mut Json;
    fn random_hex(out: *mut c_char, bytes: usize);
    fn cJSON_DetachItemViaPointer(parent: *mut Json, child: *mut Json) -> *mut Json;
}

struct Choice {
    id: CString,
    title: CString,
    size: i64,
}

struct Report {
    state: &'static CStr,
    storage: CString,
    message: CString,
    current: CString,
    total: usize,
    done: usize,
    failed: usize,
    freed: i64,
}

impl Report {
    fn idle() -> Self {
        Self {
            state: c"idle",
            storage: CString::default(),
            message: CString::default(),
            current: CString::default(),
            total: 0,
            done: 0,
            failed: 0,
            freed: 0,
        }
    }
}

struct State {
    report: Option<Report>,
    running: bool,
    worker: Option<JoinHandle<()>>,
}

static STOPPING: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    report: None,
    running: false,
    worker: None,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn write_error(message: &mut Message, detail: &CStr) {
    unsafe { copy_text(message.0.as_mut_ptr(), message.0.len(), detail.to_bytes()) };
}

unsafe fn member(object: *const Json, field: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(object, field.as_ptr()) }
}

fn size(row: *const Json) -> f64 {
    let field = unsafe { member(row, c"sizeBytes") };
    if unsafe { json::cJSON_IsNumber(field) } != 0 {
        unsafe { (*field).number }
    } else {
        0.0
    }
}

fn number(object: *mut Json, key: &CStr, number: f64) {
    unsafe { json::cJSON_AddNumberToObject(object, key.as_ptr(), number) };
}

fn bounded(bytes: &[u8], cap: usize) -> CString {
    CString::new(&bytes[..bytes.len().min(cap - 1)]).expect("bytes from C strings have no NUL")
}

fn item_id(parts: &[&[u8]]) -> CString {
    bounded(&parts.concat(), ID_CAP)
}

fn sort(array: *mut Json) {
    let mut items: Vec<_> = unsafe { json::children(array) }.collect();
    items.sort_by(|a, b| size(*b).total_cmp(&size(*a)));
    for item in items {
        unsafe {
            let item = cJSON_DetachItemViaPointer(array, item.cast_mut());
            json::cJSON_AddItemToArray(array, item);
        }
    }
}

fn add_leftover(list: *mut Json, id: &CStr, kind: &CStr, title: &CStr, name: &CStr, bytes: i64) {
    let item = unsafe { json::cJSON_CreateObject() };
    for (key, value) in [
        (c"id", id),
        (c"kind", kind),
        (c"title", title),
        (c"name", name),
    ] {
        unsafe { json::add_text(item, key, value) };
    }
    number(item, c"sizeBytes", bytes as f64);
    if unsafe { json::cJSON_AddItemToArray(list, item) } == 0 {
        unsafe { json::cJSON_Delete(item) };
    }
}

fn pinned_leftovers(drive: &Drive) -> (u64, Vec<JobSnapshot>) {
    let storage = text(&drive.id);
    let _lock = OrbitLock::acquire();
    let pending = unsafe { orbit_space_pending_locked(drive) };
    let pins = (0..unsafe { orbit_queue_action_count() })
        .filter_map(|index| {
            let slot = unsafe { orbit_queue_action_at(index) };
            let job = unsafe { orbit_space_job(slot) };
            let (id, drive, status) = unsafe {
                (
                    CStr::from_ptr(job.id),
                    CStr::from_ptr(job.storage),
                    CStr::from_ptr(job.status),
                )
            };
            if id.is_empty()
                || drive != storage
                || job.removing
                || !(status == c"cancelled" || (status == c"complete" && job.archive_kept))
            {
                return None;
            }
            unsafe {
                storage_rebind_locked(slot);
                JobSnapshot::copy_locked(slot)
            }
        })
        .collect();
    (pending, pins)
}

fn partial_size(pin: &JobSnapshot, name: &CStr, device: u64) -> i64 {
    let Some(directory) = (unsafe { open_directory(pin.as_ptr()) }) else {
        return 0;
    };
    let Ok(stat) = fs::metadata(directory.as_raw_fd(), Some(&partial_name(name))) else {
        return 0;
    };
    if !stat.is_file() || stat.device != device {
        return 0;
    }
    let blocks = stat.blocks.saturating_mul(512);
    if blocks > 0 && blocks < stat.size {
        blocks
    } else {
        stat.size
    }
}

fn list(storage: &CStr) -> Result<*mut Json, Failure> {
    let mut drive = MaybeUninit::<Drive>::uninit();
    if storage.is_empty() || !unsafe { orbit_space_drive(storage.as_ptr(), drive.as_mut_ptr()) } {
        return Err((404, c"Reconnect the selected drive first."));
    }
    let drive = unsafe { drive.assume_init() };
    let (pending, pins) = pinned_leftovers(&drive);
    let object = unsafe { json::cJSON_CreateObject() };
    let leftovers = unsafe { json::cJSON_AddArrayToObject(object, c"leftovers".as_ptr()) };
    if leftovers.is_null() {
        unsafe { json::cJSON_Delete(object) };
        return Err((503, START_FAILED));
    }
    unsafe {
        json::add_text(object, c"storageId", text(&drive.id));
        json::add_text(object, c"label", text(&drive.label));
    }
    number(object, c"freeBytes", drive.free as f64);
    number(object, c"totalBytes", drive.total as f64);
    number(
        object,
        c"projectedFreeBytes",
        drive.free as f64 - pending as f64,
    );

    let packages = Request(unsafe { packages_space_leftovers(drive.id.as_ptr()) });
    for row in unsafe { json::children(packages.0) } {
        let field = |key| unsafe { json::text(row, key) };
        let id = item_id(&[
            b"package:",
            field(c"receipt").to_bytes(),
            b":",
            field(c"package").to_bytes(),
        ]);
        add_leftover(
            leftovers,
            &id,
            c"package",
            field(c"title"),
            field(c"name"),
            size(row) as i64,
        );
    }
    drop(packages);
    for pin in pins {
        let job = unsafe { orbit_space_job(pin.as_ptr()) };
        let (status, name, id, title) = unsafe {
            (
                CStr::from_ptr(job.status),
                CStr::from_ptr(job.filename),
                CStr::from_ptr(job.id),
                CStr::from_ptr(job.title),
            )
        };
        let (kind, size) = if status == c"cancelled" {
            (c"partial", partial_size(&pin, name, job.device))
        } else {
            (c"archive", unsafe { files_kept_archive_size(pin.as_ptr()) })
        };
        if size > 0 {
            let id = item_id(&[kind.to_bytes(), b":", id.to_bytes()]);
            add_leftover(leftovers, &id, kind, title, name, size);
        }
    }
    sort(leftovers);

    let games = unsafe { library_space_games(drive.root.as_ptr()) };
    for row in unsafe { json::children(games) } {
        let id = unsafe {
            item_id(&[
                b"game:",
                json::text(row, c"titleId").to_bytes(),
                b":",
                json::text(row, c"sourceKey").to_bytes(),
            ])
        };
        unsafe {
            json::add_text(row.cast_mut(), c"id", &id);
            json::add_text(row.cast_mut(), c"kind", c"game");
        }
    }
    sort(games);
    add_owned(object, c"games", games);
    add_owned(object, c"deletion", status());
    Ok(object)
}

fn add_owned(object: *mut Json, key: &CStr, value: *mut Json) {
    if unsafe { json::cJSON_AddItemToObject(object, key.as_ptr(), value) } == 0 {
        unsafe { json::cJSON_Delete(value) };
    }
}

fn status() -> *mut Json {
    let object = unsafe { json::cJSON_CreateObject() };
    let state = state();
    let idle = Report::idle();
    let report = state.report.as_ref().unwrap_or(&idle);
    for (key, value) in [
        (c"state", report.state),
        (c"storageId", report.storage.as_c_str()),
        (c"message", report.message.as_c_str()),
        (c"current", report.current.as_c_str()),
    ] {
        unsafe { json::add_text(object, key, value) };
    }
    number(object, c"total", report.total as f64);
    number(object, c"done", report.done as f64);
    number(object, c"failed", report.failed as f64);
    number(object, c"freedBytes", report.freed as f64);
    object
}

#[unsafe(no_mangle)]
extern "C" fn space_busy() -> bool {
    state().running
}

fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

fn delete_game(id: &[u8], message: &mut Message) -> bool {
    let Some(split) = id.iter().position(|&byte| byte == b':') else {
        write_error(message, STALE);
        return false;
    };
    let (title, key) = (&id[..split], &id[split + 1..]);
    if title.len() >= 16 || key.len() >= 80 {
        write_error(message, STALE);
        return false;
    }
    let mut request_id = [0; 31];
    request_id[..6].copy_from_slice(b"space-");
    unsafe { random_hex(request_id.as_mut_ptr().add(6).cast(), 12) };
    let request_id = CStr::from_bytes_until_nul(&request_id).expect("terminated request ID");
    let request = Request(unsafe { json::cJSON_CreateObject() });
    unsafe {
        json::add_text(request.0, c"action", c"delete");
        json::add_text(request.0, c"requestId", request_id);
        json::add_text(request.0, c"titleId", &bounded(title, 16));
        json::add_text(request.0, c"sourceKey", &bounded(key, 80));
        json::cJSON_AddTrueToObject(request.0, c"confirmed".as_ptr());
    }
    // Library may be finishing an automatic scan before it can accept a delete.
    let mut code = 409;
    for _ in 0..60 {
        if code != 409 || stopping() {
            break;
        }
        code = unsafe { library_action(request.0, message.0.as_mut_ptr(), message.0.len()) };
        if code == 409 {
            thread::sleep(Duration::from_millis(500));
        }
    }
    drop(request);
    if code != 202 {
        return false;
    }
    loop {
        if stopping() {
            write_error(
                message,
                c"Orbit stopped before the game was deleted. Check Library.",
            );
            return false;
        }
        let result = Request(unsafe { library_action_result(request_id.as_ptr()) });
        if result.0.is_null() {
            write_error(message, c"Library started something else. Check Library.");
            return false;
        }
        match result.text(c"state").to_bytes() {
            b"complete" => return true,
            b"error" => {
                write_error(message, result.text(c"message"));
                return false;
            }
            _ => thread::sleep(Duration::from_millis(300)),
        }
    }
}

fn delete_archive(id: &CStr, freed: &mut i64, message: &mut Message) -> bool {
    let pin = {
        let _lock = OrbitLock::acquire();
        let slot = unsafe { job_find(id.as_ptr()) };
        if slot.is_null() {
            None
        } else {
            let job = unsafe { orbit_space_job(slot) };
            if job.removing
                || !job.archive_kept
                || unsafe { CStr::from_ptr(job.status) } != c"complete"
            {
                None
            } else {
                unsafe {
                    storage_rebind_locked(slot);
                    JobSnapshot::copy_locked(slot)
                }
            }
        }
    };
    let Some(pin) = pin else {
        write_error(message, STALE);
        return false;
    };
    if unsafe {
        files_delete_kept_archive(pin.as_ptr(), freed, message.0.as_mut_ptr(), message.0.len())
    } != 0
    {
        return false;
    }
    let _lock = OrbitLock::acquire();
    let slot = unsafe { job_find(id.as_ptr()) };
    if !slot.is_null() {
        unsafe {
            orbit_space_archive_deleted_locked(slot);
            state_save_locked();
        }
    }
    true
}

fn delete_partial(id: &CStr, message: &mut Message) -> bool {
    let _lock = OrbitLock::acquire();
    let slot = unsafe { job_find(id.as_ptr()) };
    if slot.is_null() || unsafe { CStr::from_ptr(orbit_space_job(slot).status) } != c"cancelled" {
        write_error(message, STALE);
        return false;
    }
    let code = unsafe {
        job_action_locked(
            slot,
            c"delete".as_ptr(),
            false,
            message.0.as_mut_ptr(),
            message.0.len(),
        )
    };
    if code >= 400 && message.text().is_empty() {
        write_error(message, STALE);
    }
    code < 400
}

fn delete_one(choice: &Choice, freed: &mut i64, message: &mut Message) -> bool {
    let Some(colon) = choice.id.to_bytes().iter().position(|&byte| byte == b':') else {
        write_error(message, STALE);
        return false;
    };
    let (kind, id) = choice.id.to_bytes_with_nul().split_at(colon);
    let id = CStr::from_bytes_with_nul(&id[1..]).expect("choice ID ends with NUL");
    match kind {
        b"package" => {
            let bytes = id.to_bytes();
            if bytes.len() != 29 || bytes[16] != b':' {
                write_error(message, STALE);
                return false;
            }
            let receipt = bounded(&bytes[..16], 17);
            let package = unsafe { id.as_ptr().add(17) };
            unsafe {
                packages_space_delete(
                    receipt.as_ptr(),
                    package,
                    freed,
                    message.0.as_mut_ptr(),
                    message.0.len(),
                ) == 0
            }
        }
        b"archive" => delete_archive(id, freed, message),
        b"partial" | b"game" => {
            let deleted = if kind == b"partial" {
                delete_partial(id, message)
            } else {
                delete_game(id.to_bytes(), message)
            };
            if deleted {
                *freed = freed.saturating_add(choice.size);
            }
            deleted
        }
        _ => {
            write_error(message, STALE);
            false
        }
    }
}

fn worker(choices: Vec<Choice>) {
    for choice in choices {
        if stopping() {
            break;
        }
        state().report.as_mut().expect("deletion report").current = choice.title.clone();
        let mut message = Message::new();
        let mut freed = 0;
        let done = delete_one(&choice, &mut freed, &mut message);
        let mut state = state();
        let report = state.report.as_mut().expect("deletion report");
        report.done += 1;
        report.freed = report.freed.saturating_add(freed);
        if !done {
            report.failed += 1;
            if report.message.is_empty() {
                let message = message.text();
                report.message = if message.is_empty() {
                    c"An item couldn't be deleted. It was kept."
                } else {
                    message
                }
                .to_owned();
            }
        }
    }
    let mut state = state();
    let report = state.report.as_mut().expect("deletion report");
    if report.done < report.total && report.message.is_empty() {
        report.message =
            c"Orbit stopped before deleting everything. Check the list again.".to_owned();
    }
    report.state = if report.failed > 0 || report.done < report.total {
        c"failed"
    } else {
        c"done"
    };
    report.current = CString::default();
    state.running = false;
}

fn prepare(request: &Request) -> Result<Vec<Choice>, Failure> {
    let invalid = (400, c"Choose what to delete.");
    let ids = request.field(c"ids");
    let count = unsafe { json::cJSON_GetArraySize(ids) };
    if unsafe { json::cJSON_IsArray(ids) } == 0
        || count <= 0
        || count as usize > unsafe { orbit_space_max_items() }
    {
        return Err(invalid);
    }
    let mut requested = Vec::with_capacity(count as usize);
    for id in unsafe { json::children(ids) } {
        let value = unsafe { json::cJSON_GetStringValue(id) };
        if value.is_null() {
            return Err(invalid);
        }
        let id = unsafe { CStr::from_ptr(value) };
        if id.is_empty() || id.count_bytes() >= ID_CAP {
            return Err(invalid);
        }
        requested.push(id);
    }
    let list = Request(list(request.text(c"storageId"))?);
    let mut choices: Vec<Choice> = Vec::with_capacity(requested.len());
    for id in requested {
        if choices.iter().any(|selected| selected.id == id) {
            return Err(invalid);
        }
        let row = [c"leftovers", c"games"]
            .into_iter()
            .flat_map(|group| unsafe { json::children(list.field(group)) })
            .find(|&row| unsafe { json::text(row, c"id") } == id)
            .ok_or((
                409,
                c"Something on this drive changed. Check the list again.",
            ))?;
        choices.push(Choice {
            id: id.to_owned(),
            title: bounded(unsafe { json::text(row, c"title") }.to_bytes(), 256),
            size: size(row) as i64,
        });
    }
    // A set of quick leftovers can free enough space before deleting any games.
    choices.sort_by_key(|choice| choice.id.to_bytes().starts_with(b"game:"));
    Ok(choices)
}

fn delete(request: &Request) -> Result<(), Failure> {
    let choices = prepare(request)?;
    let mut state = state();
    if state.running || stopping() {
        return Err((409, c"Orbit is still deleting. Wait for it to finish."));
    }
    if let Some(worker) = state.worker.take() {
        let _ = worker.join();
    }
    state.report = Some(Report {
        state: c"deleting",
        storage: bounded(request.text(c"storageId").to_bytes(), 24),
        total: choices.len(),
        ..Report::idle()
    });
    match thread::Builder::new()
        .name("Orbit space".into())
        .stack_size(1024 * 1024)
        .spawn(move || worker(choices))
    {
        Ok(worker) => {
            state.running = true;
            state.worker = Some(worker);
            Ok(())
        }
        Err(_) => {
            state.report.as_mut().expect("deletion report").state = c"idle";
            Err((503, START_FAILED))
        }
    }
}

pub(super) fn reply(response: &Response, request: &Request, get: bool) -> c_int {
    let result = if get {
        Ok((200, status()))
    } else {
        match request.text(c"action").to_bytes() {
            b"list" => list(request.text(c"storageId")).map(|list| (200, list)),
            b"delete" => delete(request).map(|()| (202, status())),
            _ => Err((400, c"Expected list or delete.")),
        }
    };
    match result {
        Ok((code, body)) => response.json(code, body),
        Err((code, message)) => response.error(code, message),
    }
}

#[unsafe(no_mangle)]
extern "C" fn space_stop() {
    STOPPING.store(true, Ordering::Release);
    let worker = state().worker.take();
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}
