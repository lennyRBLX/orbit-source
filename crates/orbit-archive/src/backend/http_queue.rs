use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use super::{
    debrid_resolve::{AutoDelivery, plan_auto},
    http_response::{Message, Request, Response},
    json::{self, Json},
    queue::{history_clear_locked, job_password_locked},
    state_lock::OrbitLock,
};

unsafe extern "C" {
    pub(super) fn jobs_json_locked() -> *mut Json;
    fn job_create_delivery_locked(
        release: *const c_char,
        drive: *const c_char,
        delivery: *const c_char,
        error: *mut c_char,
        capacity: usize,
        created: *mut *mut c_void,
    ) -> c_int;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn orbit_job_set_stream_install_locked(job: *mut c_void);
    fn orbit_job_clear_stream_install_locked(job: *mut c_void);
    fn release_find_into_locked(
        id: *const c_char,
        out: *mut super::release::Release,
    ) -> *const super::release::Release;
    fn package_platform_available(stream: bool) -> bool;
    fn job_action_locked(
        job: *mut c_void,
        action: *const c_char,
        remove: bool,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
    fn orbit_http_download_complete(id: *const c_char) -> bool;
    fn orbit_http_download_id(job: *const c_void) -> *const c_char;
    fn packages_download_action(
        id: *const c_char,
        action: *const c_char,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
    fn links_replace_request(
        id: *const c_char,
        input: *const Json,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
    fn links_status() -> *mut Json;
    fn browser_action(input: *const Json, error: *mut c_char, capacity: usize) -> c_int;
}

impl Response {
    fn jobs(&self) -> c_int {
        let jobs = {
            let _state = OrbitLock::acquire();
            unsafe { jobs_json_locked() }
        };
        self.json(200, jobs)
    }
}

/// Only a single PKG file can be fed to the PS5 installer as it downloads.
fn streamable(release: &super::release::Release) -> bool {
    use super::release::text;
    matches!(text(&release.format).to_bytes(), b"PKG" | b"FPKG") && release.compression[0] == 0
}

fn create(response: &Response, input: &Request) -> c_int {
    let (stream, keep) = match input.text(c"install").to_bytes() {
        b"" => (false, false),
        b"download" => (false, true),
        b"stream" => (true, false),
        _ => {
            return response.error(
                400,
                /* i18n */ c"Choose download or stream installation.",
            );
        }
    };
    if stream && !unsafe { package_platform_available(true) } {
        return response.error(
            409,
            /* i18n */ c"Enable the local API on a ShadowMountPlus version that supports installing from a link.",
        );
    }
    let delivery = input.field(c"delivery");
    if !delivery.is_null() && unsafe { json::cJSON_GetStringValue(delivery) }.is_null() {
        return response.error(400, c"Choose direct or torbox delivery.");
    }
    let requested = input.text(c"delivery");
    // No explicit choice: TorBox cached -> TorBox; TorBox can fetch the host ->
    // ask it to cache, download directly now; otherwise download directly.
    let mut auto =
        matches!(requested.to_bytes(), b"" | b"auto").then(|| plan_auto(input.text(c"releaseId")));
    let delivery = auto.as_ref().map_or(requested, |plan| plan.delivery());
    let mut message = Message::new();
    let (status, output) = {
        let _state = OrbitLock::acquire();
        if stream {
            let mut scratch = super::release::Release::empty();
            let release = unsafe {
                release_find_into_locked(input.text(c"releaseId").as_ptr(), &mut scratch)
            };
            if unsafe { release.as_ref() }.is_some_and(|release| !streamable(release)) {
                return response.error(
                    409,
                    /* i18n */ c"Only a single PKG file can be installed from its link.",
                );
            }
        }
        let mut job = ptr::null_mut();
        let attempt = |delivery: &CStr, message: &mut Message, job: &mut *mut c_void| unsafe {
            job_create_delivery_locked(
                input.text(c"releaseId").as_ptr(),
                input.text(c"storageId").as_ptr(),
                delivery.as_ptr(),
                message.0.as_mut_ptr(),
                message.0.len(),
                job,
            )
        };
        let mut status = attempt(delivery, &mut message, &mut job);
        // A file TorBox can fetch but the console cannot download directly
        // (no direct or browser route) still downloads through TorBox, which
        // then waits for the cache.
        if status == 409
            && let Some(plan) = auto.as_mut()
            && plan.choice == AutoDelivery::CacheThenDirect
        {
            let mut retry = Message::new();
            let torbox = attempt(c"torbox", &mut retry, &mut job);
            if torbox == 201 {
                status = torbox;
                plan.choice = AutoDelivery::Cached;
            }
        }
        if status == 201 && stream {
            unsafe { orbit_job_set_stream_install_locked(job) };
        } else if status == 201 && keep {
            unsafe { orbit_job_clear_stream_install_locked(job) };
        }
        let output = if status == 201 {
            let object = unsafe { json::cJSON_CreateObject() };
            let id = unsafe { CStr::from_ptr(orbit_http_download_id(job)) };
            unsafe { json::add_text(object, c"id", id) };
            object
        } else {
            ptr::null_mut()
        };
        (status, output)
    };
    if status == 201
        && let Some(plan) = auto
    {
        plan.request_cache();
    }
    if output.is_null() {
        response.error(status, message.text())
    } else {
        response.json(status, output)
    }
}

fn clear_history(response: &Response, input: &Request) -> c_int {
    let mut message = Message::new();
    let (status, jobs) = {
        let _state = OrbitLock::acquire();
        let status =
            unsafe { history_clear_locked(input.0, message.0.as_mut_ptr(), message.0.len()) };
        let jobs = if status == 200 {
            unsafe { jobs_json_locked() }
        } else {
            ptr::null_mut()
        };
        (status, jobs)
    };
    if jobs.is_null() {
        response.error(status, message.text())
    } else {
        response.json(status, jobs)
    }
}

fn action_path(path: &[u8]) -> Option<(CString, CString)> {
    let mut components = path.split(|&byte| byte == b'/');
    let id = components.next()?;
    let action = components.next()?;
    if !(1..=23).contains(&id.len())
        || !(1..=23).contains(&action.len())
        || components.next().is_some()
    {
        return None;
    }
    Some((CString::new(id).ok()?, CString::new(action).ok()?))
}

fn action(response: &Response, input: &Request, path: &[u8]) -> c_int {
    let Some((id, action)) = action_path(path) else {
        return response.error(404, c"Unknown download action.");
    };
    let mut message = Message::new();
    let action_name = action.to_bytes();
    if action_name.starts_with(b"install-")
        || action_name.starts_with(b"check-")
        || action_name == b"scan-library"
    {
        let complete = {
            let _state = OrbitLock::acquire();
            unsafe { orbit_http_download_complete(id.as_ptr()) }
        };
        if !complete {
            return response.error(
                409,
                c"Finish downloading before installing or scanning the game.",
            );
        }
        let status = unsafe {
            packages_download_action(
                id.as_ptr(),
                action.as_ptr(),
                message.0.as_mut_ptr(),
                message.0.len(),
            )
        };
        return if status == 202 {
            response.jobs()
        } else {
            response.error(status, message.text())
        };
    }
    if action_name == b"replace-link" {
        let status = unsafe {
            links_replace_request(
                id.as_ptr(),
                input.0,
                message.0.as_mut_ptr(),
                message.0.len(),
            )
        };
        return if status == 202 {
            response.json(202, unsafe { links_status() })
        } else {
            response.error(status, message.text())
        };
    }
    if action_name == b"refresh-link" {
        let request = Request(unsafe { json::cJSON_CreateObject() });
        unsafe {
            json::add_text(request.0, c"action", c"refresh");
            json::add_text(request.0, c"jobId", &id);
        }
        let status = unsafe { browser_action(request.0, message.0.as_mut_ptr(), message.0.len()) };
        drop(request);
        return if status == 202 {
            response.jobs()
        } else {
            response.error(status, message.text())
        };
    }
    let (status, jobs) = {
        let _state = OrbitLock::acquire();
        let job = unsafe { job_find(id.as_ptr()) };
        if job.is_null() {
            (404, ptr::null_mut())
        } else {
            let status = if action_name == b"archive-password" {
                unsafe {
                    job_password_locked(
                        job,
                        input.text(c"password").as_ptr(),
                        message.0.as_mut_ptr(),
                        message.0.len(),
                    )
                }
            } else {
                let remove = unsafe { json::cJSON_IsTrue(input.field(c"deletePartial")) } != 0;
                unsafe {
                    job_action_locked(
                        job,
                        action.as_ptr(),
                        remove,
                        message.0.as_mut_ptr(),
                        message.0.len(),
                    )
                }
            };
            let jobs = if status == 200 {
                unsafe { jobs_json_locked() }
            } else {
                ptr::null_mut()
            };
            (status, jobs)
        }
    };
    if !jobs.is_null() {
        response.json(200, jobs)
    } else if status == 404 && message.text().is_empty() {
        response.error(404, c"Unknown download.")
    } else {
        response.error(status, message.text())
    }
}

pub(super) fn endpoint(response: &Response, url: &[u8], get: bool, input: &Request) -> c_int {
    if url == b"/api/v1/downloads" {
        if get {
            response.jobs()
        } else {
            create(response, input)
        }
    } else if !get && url == b"/api/v1/downloads/clear-history" {
        clear_history(response, input)
    } else if !get && let Some(path) = url.strip_prefix(b"/api/v1/downloads/") {
        action(response, input, path)
    } else {
        -1
    }
}

#[cfg(test)]
mod tests {
    use super::action_path;

    #[test]
    fn download_action_requires_two_bounded_components() {
        assert!(action_path(b"abcdef/move-up").is_some());
        for invalid in [
            b"".as_slice(),
            b"abcdef/",
            b"/retry",
            b"abcdef/retry/",
            b"abcdefghijklmnopqrstuvwx/retry",
        ] {
            assert!(action_path(invalid).is_none());
        }
    }
}
