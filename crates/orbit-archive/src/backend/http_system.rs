use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};

use super::{
    http_pairing::{orbit_http_has_bearer, orbit_http_lan_peer},
    json::{self, Json},
    public_feed::running_version,
    state_lock::OrbitLock,
};

#[repr(C)]
struct System {
    instance_id: *const c_char,
    preferred_storage: *const c_char,
    history_files: *const c_char,
    launcher_status: *const c_char,
    launcher_error: *const c_char,
    registration_method: *const c_char,
    firmware: u32,
    catalogue_revision: c_uint,
    port: c_int,
    state_healthy: bool,
    startup_complete: bool,
    desktop: bool,
}

unsafe extern "C" {
    fn orbit_http_system_state_locked() -> System;
    fn orbit_backend_test_mode() -> bool;
    fn power_status() -> *mut Json;
    fn receive_available() -> bool;
    fn orbit_http_local_peer(connection: *mut c_void) -> bool;
    fn firmware_text(raw: u32, output: *mut c_char, capacity: usize);
    fn firmware_package_limit() -> *const c_char;
    fn catalog_startup_json_locked(body: *mut Json);
    fn remote_sources_generation_locked() -> c_ulong;
    fn ntfy_enabled() -> bool;
}

fn text(body: *mut Json, key: &CStr, value: &CStr) {
    unsafe { json::add_text(body, key, value) };
}

fn number(body: *mut Json, key: &CStr, value: f64) {
    unsafe { json::cJSON_AddNumberToObject(body, key.as_ptr(), value) };
}

fn flag(body: *mut Json, key: &CStr, value: bool) {
    unsafe { json::cJSON_AddBoolToObject(body, key.as_ptr(), value.into()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_http_system_json(connection: *mut c_void) -> *mut Json {
    let body = unsafe { json::cJSON_CreateObject() };
    let power = unsafe { power_status() };
    if unsafe { json::cJSON_AddItemToObject(body, c"power".as_ptr(), power) } == 0 {
        unsafe { json::cJSON_Delete(power) };
    }
    text(body, c"name", /* i18n */ c"Orbit Store");
    text(body, c"version", running_version());
    flag(body, c"stopping", super::service::orbit_is_stopping());
    for key in [
        c"receiveProtocol",
        c"zeroLinkProtocol",
        c"linksProtocol",
        c"spaceProtocol",
        c"packageInstallProtocol",
        c"packageStreamProtocol",
        c"receiveFolders",
        c"receivePairingRecovery",
        c"bundleProtocol",
    ] {
        number(body, key, 1.0);
    }
    number(
        body,
        c"receiveSocketBuffer",
        f64::from(super::http_listener::orbit_http_listener_receive_buffer()),
    );
    flag(body, c"receiveAvailable", unsafe { receive_available() });
    flag(body, c"paired", unsafe {
        orbit_http_has_bearer(connection)
    });
    flag(body, c"localNetworkAccess", unsafe {
        orbit_http_lan_peer(connection)
    });
    flag(body, c"localSessionAvailable", unsafe {
        orbit_http_local_peer(connection)
    });
    flag(body, c"consoleValidated", false);
    text(body, c"targetFirmware", c"12.60 / Relapse");
    text(body, c"ps5PackageFirmware", unsafe {
        CStr::from_ptr(firmware_package_limit())
    });

    let _lock = OrbitLock::acquire();
    let state = unsafe { orbit_http_system_state_locked() };
    let fixture = unsafe { orbit_backend_test_mode() };
    let platform = if fixture {
        c"fixture"
    } else if state.desktop {
        c"desktop"
    } else {
        c"ps5"
    };
    text(body, c"platform", platform);
    flag(
        body,
        c"pairNotificationAvailable",
        fixture || !state.desktop,
    );
    let mut firmware = [0; 16];
    unsafe { firmware_text(state.firmware, firmware.as_mut_ptr(), firmware.len()) };
    let firmware = unsafe { CStr::from_ptr(firmware.as_ptr()) };
    if !firmware.is_empty() {
        text(body, c"firmware", firmware);
    }
    flag(body, c"stateHealthy", state.state_healthy);
    flag(body, c"startupComplete", state.startup_complete);
    unsafe { catalog_startup_json_locked(body) };
    number(
        body,
        c"catalogueRevision",
        f64::from(state.catalogue_revision),
    );
    number(
        body,
        c"remoteGeneration",
        unsafe { remote_sources_generation_locked() } as f64,
    );
    super::http_settings::orbit_http_system_settings_locked(body);
    let history = unsafe { CStr::from_ptr(state.history_files) };
    text(
        body,
        c"historyFiles",
        if history.is_empty() { c"ask" } else { history },
    );
    flag(body, c"historyRemovalAvailable", true);
    flag(body, c"ntfyEnabled", unsafe { ntfy_enabled() });
    number(body, c"httpPort", f64::from(state.port));
    for (key, value) in [
        (c"instanceId", state.instance_id),
        (c"preferredStorage", state.preferred_storage),
        (c"launcherStatus", state.launcher_status),
        (c"launcherError", state.launcher_error),
        (c"launcherRegistrationMethod", state.registration_method),
    ] {
        text(body, key, unsafe { CStr::from_ptr(value) });
    }
    body
}
