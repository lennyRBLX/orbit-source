use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use super::{
    extract::copy_text,
    http_response::{Message, Request, Response},
    json::{self, Json},
    queue::job_action_locked,
    state_lock::{JobSnapshot, OrbitLock},
};

const INVALID_IDS: &CStr = c"Choose downloads to remove from history.";
const NOT_READY: &CStr = c"Wait for the download to finish or cancel it before removing its files.";
const NO_MEMORY: &CStr = c"Orbit couldn't prepare file removal. Try again.";
const REMOVE_FAILED: &CStr = c"Downloaded files could not be removed. The history entry was kept.";

static STOPPING: AtomicBool = AtomicBool::new(false);
static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

#[repr(C)]
struct JobView {
    title: *const c_char,
    status: *const c_char,
    replacement: bool,
    removing: bool,
}

impl JobView {
    fn ready(&self) -> bool {
        !self.replacement
            && !self.removing
            && matches!(self.status().to_bytes(), b"complete" | b"cancelled")
    }

    fn status(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.status) }
    }
}

unsafe extern "C" {
    fn orbit_history_capacity() -> usize;
    fn orbit_history_id_capacity() -> usize;
    fn orbit_history_preference_locked() -> *const c_char;
    fn orbit_history_set_preference_locked(preference: *const c_char);
    fn orbit_history_job(job: *const c_void) -> JobView;
    fn storage_rebind_locked(job: *mut c_void) -> bool;
    fn orbit_history_mark_job_locked(job: *mut c_void, removing: bool, error: *const c_char);
    fn job_find(id: *const c_char) -> *mut c_void;
    fn state_save_locked() -> c_int;
    fn files_download_plan(
        job: *const c_void,
        code: *mut c_int,
        error: *mut c_char,
        capacity: usize,
    ) -> *mut Json;
    fn files_delete_download(job: *const c_void, error: *mut c_char, capacity: usize) -> c_int;
}

fn ids(request: &Request) -> Option<Vec<CString>> {
    let array = request.field(c"ids");
    if unsafe { json::cJSON_IsArray(array) } == 0 {
        return None;
    }
    let count = usize::try_from(unsafe { json::cJSON_GetArraySize(array) }).ok()?;
    if count == 0 || count > unsafe { orbit_history_capacity() } {
        return None;
    }
    let limit = unsafe { orbit_history_id_capacity() };
    let mut ids = Vec::with_capacity(count);
    for item in unsafe { json::children(array) } {
        let value = unsafe { json::cJSON_GetStringValue(item) };
        if value.is_null() {
            return None;
        }
        let id = unsafe { CStr::from_ptr(value) };
        if id.is_empty() || id.to_bytes().len() >= limit || ids.iter().any(|other| other == id) {
            return None;
        }
        ids.push(id.to_owned());
    }
    Some(ids)
}

fn status() -> *mut Json {
    let output = unsafe { json::cJSON_CreateObject() };
    let _lock = OrbitLock::acquire();
    let preference = unsafe { CStr::from_ptr(orbit_history_preference_locked()) };
    let preference = if preference.is_empty() {
        c"ask"
    } else {
        preference
    };
    unsafe { json::add_text(output, c"preference", preference) };
    output
}

type Failure = (c_int, &'static CStr);

fn preview_item(id: &CStr) -> Result<*mut Json, Failure> {
    let pin = {
        let _lock = OrbitLock::acquire();
        let job = unsafe { job_find(id.as_ptr()) };
        if job.is_null() || !unsafe { orbit_history_job(job) }.ready() {
            return Err((409, NOT_READY));
        }
        unsafe { storage_rebind_locked(job) };
        unsafe { JobSnapshot::copy_locked(job) }.ok_or((503, NO_MEMORY))?
    };
    let item = unsafe { json::cJSON_CreateObject() };
    if item.is_null() {
        return Err((503, NO_MEMORY));
    }
    let title = unsafe { orbit_history_job(pin.as_ptr()).title };
    let mut message = Message::new();
    let mut code = 200;
    unsafe {
        let files = files_download_plan(
            pin.as_ptr(),
            &mut code,
            message.0.as_mut_ptr(),
            message.0.len(),
        );
        json::add_text(item, c"id", id);
        json::add_text(item, c"title", CStr::from_ptr(title));
        json::cJSON_AddBoolToObject(item, c"deleteAllowed".as_ptr(), (!files.is_null()).into());
        json::add_text(item, c"error", message.text());
        let files = if files.is_null() {
            json::cJSON_CreateArray()
        } else {
            files
        };
        if json::cJSON_AddItemToObject(item, c"files".as_ptr(), files) == 0 {
            json::cJSON_Delete(files);
            json::cJSON_Delete(item);
            return Err((503, NO_MEMORY));
        }
    }
    Ok(item)
}

fn preview(request: &Request) -> Result<*mut Json, Failure> {
    let ids = ids(request).ok_or((400, INVALID_IDS))?;
    let output = status();
    let list = unsafe { json::cJSON_AddArrayToObject(output, c"downloads".as_ptr()) };
    if list.is_null() {
        unsafe { json::cJSON_Delete(output) };
        return Err((503, NO_MEMORY));
    }
    for id in ids {
        let item = match preview_item(&id) {
            Ok(item) => item,
            Err(error) => {
                unsafe { json::cJSON_Delete(output) };
                return Err(error);
            }
        };
        if unsafe { json::cJSON_AddItemToArray(list, item) } == 0 {
            unsafe {
                json::cJSON_Delete(item);
                json::cJSON_Delete(output);
            }
            return Err((503, NO_MEMORY));
        }
    }
    Ok(output)
}

#[unsafe(no_mangle)]
extern "C" fn history_stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

fn queue_action(job: *mut c_void, keep: bool, message: &mut Message) -> c_int {
    let view = unsafe { orbit_history_job(job) };
    let action = match (view.status() == c"cancelled", keep) {
        (true, true) => c"forget",
        (true, false) => c"delete",
        (false, _) => c"remove",
    };
    unsafe {
        job_action_locked(
            job,
            action.as_ptr(),
            false,
            message.0.as_mut_ptr(),
            message.0.len(),
        )
    }
}

fn fail(message: &mut Message, code: c_int, detail: &CStr) -> c_int {
    unsafe { copy_text(message.0.as_mut_ptr(), message.0.len(), detail.to_bytes()) };
    code
}

fn remove_files(ids: Vec<CString>) {
    for id in ids {
        let pin = {
            let _lock = OrbitLock::acquire();
            let job = unsafe { job_find(id.as_ptr()) };
            if job.is_null() {
                continue;
            }
            unsafe { JobSnapshot::copy_locked(job) }
        };
        let mut message = Message::new();
        let failed = if history_stopping() {
            fail(
                &mut message,
                -1,
                c"File removal was interrupted. Check the files and try again.",
            );
            true
        } else if let Some(pin) = pin {
            let view = unsafe { orbit_history_job(pin.as_ptr()) };
            view.status() == c"complete"
                && unsafe {
                    files_delete_download(pin.as_ptr(), message.0.as_mut_ptr(), message.0.len())
                } != 0
        } else {
            fail(&mut message, -1, NO_MEMORY);
            true
        };
        let _lock = OrbitLock::acquire();
        let job = unsafe { job_find(id.as_ptr()) };
        if job.is_null() {
            continue;
        }
        unsafe { orbit_history_mark_job_locked(job, false, ptr::null()) };
        if failed || queue_action(job, false, &mut message) >= 400 {
            let job = unsafe { job_find(id.as_ptr()) };
            if !job.is_null() {
                let error = message.text();
                let error = if error.is_empty() {
                    REMOVE_FAILED
                } else {
                    error
                };
                unsafe {
                    orbit_history_mark_job_locked(job, false, error.as_ptr());
                    state_save_locked();
                }
            }
        }
    }
}

fn action(request: &Request, message: &mut Message) -> c_int {
    let action = request.text(c"action");
    let choice = request.text(c"choice");
    let settings = action == c"settings";
    if !matches!(action.to_bytes(), b"settings" | b"remove")
        || !matches!(choice.to_bytes(), b"ask" | b"keep" | b"delete")
        || (!settings && choice == c"ask")
    {
        return fail(
            message,
            400,
            c"Choose whether to keep or delete downloaded files.",
        );
    }
    let ids = if settings {
        Vec::new()
    } else {
        let Some(ids) = ids(request) else {
            return fail(message, 400, INVALID_IDS);
        };
        ids
    };
    let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if worker.as_ref().is_some_and(JoinHandle::is_finished) {
        let _ = worker.take().unwrap().join();
    }
    if worker.is_some() || history_stopping() {
        return fail(message, 409, c"Wait for file removal to finish.");
    }
    let _lock = OrbitLock::acquire();
    let mut jobs = Vec::with_capacity(ids.len());
    for id in &ids {
        let job = unsafe { job_find(id.as_ptr()) };
        if job.is_null() || !unsafe { orbit_history_job(job) }.ready() {
            return fail(message, 409, NOT_READY);
        }
        jobs.push(job);
    }
    let previous = unsafe { CStr::from_ptr(orbit_history_preference_locked()) }.to_owned();
    if settings || unsafe { json::cJSON_IsTrue(request.field(c"remember")) } != 0 {
        unsafe { orbit_history_set_preference_locked(choice.as_ptr()) };
    }
    if unsafe { state_save_locked() } != 0 {
        unsafe { orbit_history_set_preference_locked(previous.as_ptr()) };
        return fail(message, 503, c"Could not save the setting.");
    }
    if settings {
        return 200;
    }
    if choice == c"keep" {
        for job in jobs {
            let code = queue_action(job, true, message);
            if code >= 400 {
                return code;
            }
        }
        return 200;
    }
    for &job in &jobs {
        unsafe { orbit_history_mark_job_locked(job, true, c"".as_ptr()) };
    }
    match thread::Builder::new()
        .name("Orbit history".into())
        .stack_size(1024 * 1024)
        .spawn(move || remove_files(ids))
    {
        Ok(handle) => {
            *worker = Some(handle);
            202
        }
        Err(_) => {
            for job in jobs {
                unsafe { orbit_history_mark_job_locked(job, false, ptr::null()) };
            }
            fail(
                message,
                503,
                c"Orbit couldn't start file removal. Try again.",
            )
        }
    }
}

pub(super) fn reply(response: &Response, request: &Request, get: bool) -> c_int {
    if !get && request.text(c"action") == c"preview" {
        return match preview(request) {
            Ok(body) => response.json(200, body),
            Err((code, message)) => response.error(code, message),
        };
    }
    let mut message = Message::new();
    let code = if get {
        200
    } else {
        action(request, &mut message)
    };
    if code >= 300 {
        return response.error(code, message.text());
    }
    let body = status();
    if body.is_null() {
        response.error(503, NO_MEMORY)
    } else {
        response.json(code, body)
    }
}

#[unsafe(no_mangle)]
extern "C" fn history_stop() {
    STOPPING.store(true, Ordering::Release);
    let worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}
