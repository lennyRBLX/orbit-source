use std::ffi::{CStr, c_char, c_int, c_uint};
use std::mem::MaybeUninit;

use super::{
    download_policy::{Policy, download_policy_json, patch},
    http_response::{Request, Response},
    json::{self, Json},
    state_lock::OrbitLock,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Settings {
    policy: Policy,
    concurrent: c_uint,
    connections: c_uint,
    events: c_uint,
    concurrent_max: c_uint,
    connections_max: c_uint,
    console: bool,
    delete_packages: bool,
    delete_archives: bool,
    extract_archives: bool,
}

unsafe extern "C" {
    fn orbit_http_settings_read_locked(settings: *mut Settings);
    fn orbit_http_settings_write_locked(settings: *const Settings);
    fn orbit_state_wake_workers_locked();
    fn state_save_locked() -> c_int;
    fn notify_event_name(index: c_uint) -> *const c_char;
    fn updates_wake();
}

#[derive(Clone, Copy)]
enum Section {
    Downloads,
    Notifications,
    Installation,
    Extraction,
}

fn boolean(field: *const Json) -> Result<Option<bool>, ()> {
    if field.is_null() {
        Ok(None)
    } else if unsafe { json::cJSON_IsTrue(field) } != 0 {
        Ok(Some(true))
    } else if unsafe { json::cJSON_IsFalse(field) } != 0 {
        Ok(Some(false))
    } else {
        Err(())
    }
}

fn count(field: *const Json, max: c_uint) -> Result<Option<c_uint>, ()> {
    let Some(field) = (unsafe { field.as_ref() }) else {
        return Ok(None);
    };
    if unsafe { json::cJSON_IsNumber(field) } != 0
        && field.number == f64::from(field.integer)
        && let Ok(value) = c_uint::try_from(field.integer)
        && (1..=max).contains(&value)
    {
        Ok(Some(value))
    } else {
        Err(())
    }
}

fn event_names() -> impl Iterator<Item = (c_uint, &'static CStr)> {
    (0..c_uint::BITS).map_while(|index| {
        let name = unsafe { notify_event_name(index) };
        (!name.is_null()).then(|| (1 << index, unsafe { CStr::from_ptr(name) }))
    })
}

fn add_bool(body: *mut Json, key: &CStr, value: bool) {
    unsafe { json::cJSON_AddBoolToObject(body, key.as_ptr(), value.into()) };
}

fn add_events(body: *mut Json, key: &CStr, events: c_uint) {
    let map = unsafe { json::cJSON_CreateObject() };
    if unsafe { json::cJSON_AddItemToObject(body, key.as_ptr(), map) } == 0 {
        unsafe { json::cJSON_Delete(map) };
        return;
    }
    for (mask, name) in event_names() {
        add_bool(map, name, events & mask != 0);
    }
}

impl Settings {
    fn read_locked() -> Self {
        let mut settings = MaybeUninit::<Self>::uninit();
        unsafe {
            orbit_http_settings_read_locked(settings.as_mut_ptr());
            settings.assume_init()
        }
    }

    fn downloads(&self, body: *mut Json) {
        unsafe {
            json::cJSON_AddNumberToObject(
                body,
                c"concurrentDownloads".as_ptr(),
                self.concurrent.into(),
            );
            json::cJSON_AddNumberToObject(
                body,
                c"downloadConnections".as_ptr(),
                self.connections.into(),
            );
            download_policy_json(body, &self.policy);
        }
    }

    fn extraction(&self, body: *mut Json) {
        add_bool(body, c"deleteArchives", self.delete_archives);
        add_bool(body, c"extractArchives", self.extract_archives);
    }

    fn body(&self, section: Section) -> *mut Json {
        let body = unsafe { json::cJSON_CreateObject() };
        if body.is_null() {
            return body;
        }
        match section {
            Section::Downloads => self.downloads(body),
            Section::Notifications => {
                add_bool(body, c"console", self.console);
                add_bool(body, c"downloadNotifications", self.console);
                add_events(body, c"events", self.events);
            }
            Section::Installation => add_bool(body, c"deletePackages", self.delete_packages),
            Section::Extraction => self.extraction(body),
        }
        body
    }

    fn patch(&mut self, request: &Request, section: Section) -> Result<(), &'static CStr> {
        match section {
            Section::Downloads => {
                let concurrent = count(request.field(c"concurrentDownloads"), self.concurrent_max)
                    .map_err(|()| c"Choose a whole number from 1 to 8.")?;
                let connections =
                    count(request.field(c"downloadConnections"), self.connections_max)
                        .map_err(|()| c"Choose 1 to 64 connections per download.")?;
                if unsafe { json::cJSON_IsObject(request.0) } == 0
                    || unsafe { request.0.as_ref() }.is_none_or(|object| object.child.is_null())
                    || !unsafe { patch(request.0, &mut self.policy) }
                {
                    return Err(c"Use retries 0–10, delay 1–300 seconds, timeout 15–600 seconds and minimum speed 1–1024 KiB/s.");
                }
                self.concurrent = concurrent.unwrap_or(self.concurrent);
                self.connections = connections.unwrap_or(self.connections);
            }
            Section::Notifications => {
                let mut console = request.field(c"console");
                if console.is_null() {
                    console = request.field(c"downloadNotifications");
                }
                let invalid = c"Expected console or events.";
                let console = boolean(console).map_err(|()| invalid)?;
                let events = request.field(c"events");
                if (console.is_none() && events.is_null())
                    || (!events.is_null() && unsafe { json::cJSON_IsObject(events) } == 0)
                {
                    return Err(invalid);
                }
                let mut chosen = 0;
                let mut cleared = 0;
                for event in unsafe { json::children(events) } {
                    let key = unsafe { (*event).key };
                    if key.is_null() {
                        return Err(invalid);
                    }
                    let name = unsafe { CStr::from_ptr(key) };
                    let mask = event_names()
                        .find(|(_, candidate)| *candidate == name)
                        .map(|(mask, _)| mask)
                        .ok_or(invalid)?;
                    match boolean(event).map_err(|()| invalid)? {
                        Some(true) => chosen |= mask,
                        _ => cleared |= mask,
                    }
                }
                self.console = console.unwrap_or(self.console);
                self.events = (self.events | chosen) & !cleared;
            }
            Section::Installation => {
                let invalid = c"Expected deletePackages.";
                self.delete_packages = boolean(request.field(c"deletePackages"))
                    .map_err(|()| invalid)?
                    .ok_or(invalid)?;
            }
            Section::Extraction => {
                let invalid = c"Expected deleteArchives or extractArchives.";
                let delete = boolean(request.field(c"deleteArchives")).map_err(|()| invalid)?;
                let extract = boolean(request.field(c"extractArchives")).map_err(|()| invalid)?;
                if delete.is_none() && extract.is_none() {
                    return Err(invalid);
                }
                self.delete_archives = delete.unwrap_or(self.delete_archives);
                self.extract_archives = extract.unwrap_or(self.extract_archives);
            }
        }
        Ok(())
    }
}

fn settings(
    request: &Request,
    section: Section,
    get: bool,
) -> Result<*mut Json, (c_int, &'static CStr)> {
    let _lock = OrbitLock::acquire();
    let previous = Settings::read_locked();
    let mut next = previous;
    if !get {
        next.patch(request, section).map_err(|error| (400, error))?;
        unsafe {
            orbit_http_settings_write_locked(&next);
            if state_save_locked() != 0 {
                orbit_http_settings_write_locked(&previous);
                return Err((503, c"Could not save the setting."));
            }
            if matches!(section, Section::Downloads) {
                orbit_state_wake_workers_locked();
            }
        }
    }
    Ok(next.body(section))
}

pub(super) fn endpoint(response: &Response, url: &[u8], get: bool, request: &Request) -> c_int {
    let section = match url {
        b"/api/v1/settings/downloads" => Section::Downloads,
        b"/api/v1/settings/notifications" => Section::Notifications,
        b"/api/v1/settings/installation" => Section::Installation,
        b"/api/v1/settings/extraction" => Section::Extraction,
        _ => return -1,
    };
    match settings(request, section, get) {
        Ok(body) => {
            if !get && matches!(section, Section::Notifications) {
                unsafe { updates_wake() };
            }
            response.json(200, body)
        }
        Err((code, message)) => response.error(code, message),
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_http_system_settings_locked(body: *mut Json) {
    let settings = Settings::read_locked();
    settings.extraction(body);
    add_bool(body, c"downloadNotifications", settings.console);
    add_events(body, c"notificationEvents", settings.events);
    add_bool(body, c"deletePackages", settings.delete_packages);
    settings.downloads(body);
}
