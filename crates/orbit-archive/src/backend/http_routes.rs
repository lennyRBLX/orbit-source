use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr,
};

use super::{
    announcements, bundle, diagnostics, favorites,
    http::{link_endpoint, refresh_catalogue},
    http_catalog, http_favorites, http_files, http_pairing, http_queue, http_receive,
    http_response::{Message, NO_MEMORY, Request, Response},
    http_settings,
    json::{self, Json},
    release::{Release, set},
    remote_metadata::remote_archive_account_changed_locked,
    state_lock::OrbitLock,
    storage, support,
};

type Action = unsafe extern "C" fn(*const Json, *mut c_char, usize) -> c_int;

unsafe extern "C" {
    fn orbit_http_authorized(connection: *mut c_void) -> bool;
    fn orbit_http_local_peer(connection: *mut c_void) -> bool;
    fn orbit_http_system_json(connection: *mut c_void) -> *mut Json;
    fn orbit_is_stopping() -> bool;
    fn zero_companion_status(local: bool) -> *mut Json;
    fn zero_companion_update(
        input: *const Json,
        peer: *const c_char,
        local: bool,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_http_peer_ipv4(connection: *mut c_void, peer: *mut c_char, cap: usize);
    fn storage_prefer(id: *const c_char, error: *mut c_char, cap: usize) -> c_int;
    fn packages_status() -> *mut Json;
    fn packages_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn packages_stream(
        input: *const Json,
        peer: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn packages_remove_files(
        input: *const Json,
        code: *mut c_int,
        error: *mut c_char,
        cap: usize,
    ) -> *mut Json;
    fn power_status() -> *mut Json;
    fn power_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn power_client_work(
        input: *const Json,
        owner: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn game_version_get(
        game: *const c_char,
        platform: *const c_char,
        release: *const c_char,
        request: *const c_char,
        title: *mut c_char,
        version: *mut c_char,
    ) -> c_int;
    fn art_get(
        game: *const c_char,
        kind: *const c_char,
        catalogue_only: bool,
        request: *const c_char,
        data: *mut *mut u8,
        size: *mut usize,
        mime: *mut c_char,
        mime_cap: usize,
    ) -> c_int;
    fn art_get_urls(
        source: *const c_char,
        fallback: *const c_char,
        kind: *const c_char,
        request: *const c_char,
        data: *mut *mut u8,
        size: *mut usize,
        mime: *mut c_char,
        mime_cap: usize,
    ) -> c_int;
    fn debrid_status() -> *mut Json;
    fn debrid_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn archive_account_status() -> *mut Json;
    fn archive_account_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn viking_pass_status() -> *mut Json;
    fn viking_pass_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn ntfy_status() -> *mut Json;
    fn ntfy_configure(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn ntfy_test(message: *const c_char, error: *mut c_char, cap: usize) -> c_int;
    fn notify_ntfy_test() -> *const c_char;
    fn browser_status() -> *mut Json;
    fn browser_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn library_snapshot(refresh: bool) -> *mut Json;
    fn library_storage_snapshot(refresh: bool) -> *mut Json;
    fn library_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn updates_status() -> *mut Json;
    fn updates_action(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn updates_wake();
    fn autoboot_status() -> *mut Json;
    fn autoboot_set(manager: *const c_char, enabled: bool, error: *mut c_char, cap: usize)
    -> c_int;
    fn integration_set(
        manager: *const c_char,
        enabled: bool,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
}

fn run(action: Action, request: &Request, message: &mut Message) -> c_int {
    unsafe { action(request.0, message.0.as_mut_ptr(), message.0.len()) }
}

fn system(response: &Response) -> c_int {
    let body = unsafe { orbit_http_system_json(response.0) };
    let activity = response.query(c"activity");
    if activity.is_null() {
        return response.json(200, body);
    }
    let ready = unsafe {
        let paired = json::cJSON_GetObjectItemCaseSensitive(body, c"paired".as_ptr());
        let lan = json::cJSON_GetObjectItemCaseSensitive(body, c"localNetworkAccess".as_ptr());
        let started = json::cJSON_GetObjectItemCaseSensitive(body, c"startupComplete".as_ptr());
        let startup = json::text(body, c"catalogueStartup").to_bytes();
        (json::cJSON_IsTrue(paired) != 0 || json::cJSON_IsTrue(lan) != 0)
            && json::cJSON_IsTrue(started) != 0
            && !matches!(startup, b"loading" | b"failed")
            && !orbit_is_stopping()
    };
    if ready {
        let include_bundle = unsafe { CStr::from_ptr(activity) } == c"bundle";
        if !append_activity(body, include_bundle) {
            unsafe { json::cJSON_Delete(body) };
            return response.error(503, NO_MEMORY);
        }
    }
    response.json(200, body)
}

fn append_activity(body: *mut Json, include_bundle: bool) -> bool {
    let activity = unsafe { json::cJSON_AddObjectToObject(body, c"activity".as_ptr()) };
    if activity.is_null() {
        return false;
    }
    let add = |key: &CStr, value| unsafe {
        if json::cJSON_AddItemToObject(activity, key.as_ptr(), value) != 0 {
            true
        } else {
            json::cJSON_Delete(value);
            false
        }
    };
    {
        let _lock = OrbitLock::acquire();
        if !add(c"downloads", unsafe { http_queue::jobs_json_locked() })
            || !add(c"favorites", unsafe { favorites::favorites_json_locked() })
        {
            return false;
        }
    }
    add(c"storage", storage::list_json())
        && add(c"browser", unsafe { browser_status() })
        && (!include_bundle || add(c"bundle", unsafe { bundle::status() }))
}

fn accepted(
    response: &Response,
    request: &Request,
    action: Action,
    current: unsafe extern "C" fn() -> *mut Json,
) -> c_int {
    let mut message = Message::new();
    let code = run(action, request, &mut message);
    if code == 202 {
        response.json(202, unsafe { current() })
    } else {
        response.error(code, message.text())
    }
}

fn flag_body(key: &CStr) -> *mut Json {
    let body = unsafe { json::cJSON_CreateObject() };
    unsafe { json::cJSON_AddTrueToObject(body, key.as_ptr()) };
    body
}

fn game_version(response: &Response) -> c_int {
    let mut title = [0; 16];
    let mut version = [0; 32];
    let code = unsafe {
        game_version_get(
            response.query(c"gameId"),
            response.query(c"platform"),
            response.query(c"releaseId"),
            response.query(c"request"),
            title.as_mut_ptr(),
            version.as_mut_ptr(),
        )
    };
    match code {
        200 => {
            let body = unsafe { json::cJSON_CreateObject() };
            unsafe {
                json::cJSON_AddStringToObject(body, c"version".as_ptr(), version.as_ptr());
                json::cJSON_AddStringToObject(body, c"titleId".as_ptr(), title.as_ptr());
            }
            response.json(200, body)
        }
        202 => response.json(202, flag_body(c"pending")),
        404 => response.error(
            404,
            c"This game has no version source for the selected platform.",
        ),
        503 => response.error(503, c"Version lookup is busy. Try again shortly."),
        _ => response.error(code, c"The game version could not be loaded."),
    }
}

fn artwork(response: &Response, path: &CStr) -> c_int {
    let mut data = ptr::null_mut();
    let mut size = 0;
    let mut mime = [0; 16];
    let request = response.query(c"request");
    let code = if let Some(suffix) = path.to_bytes().strip_prefix(b"/api/v1/art/") {
        let mut game = Release::empty().game_id;
        let Some(slash) = suffix.iter().position(|&byte| byte == b'/') else {
            return response.error(404, c"Unknown artwork.");
        };
        if slash == 0 || slash >= game.len() {
            return response.error(404, c"Unknown artwork.");
        }
        set(&mut game, &suffix[..slash]);
        let kind = unsafe { path.as_ptr().add(c"/api/v1/art/".count_bytes() + slash + 1) };
        unsafe {
            art_get(
                game.as_ptr(),
                kind,
                !response.query(c"catalogueOnly").is_null(),
                request,
                &mut data,
                &mut size,
                mime.as_mut_ptr(),
                mime.len(),
            )
        }
    } else {
        unsafe {
            art_get_urls(
                response.query(c"src"),
                response.query(c"fallback"),
                response.query(c"kind"),
                request,
                &mut data,
                &mut size,
                mime.as_mut_ptr(),
                mime.len(),
            )
        }
    };
    match code {
        200 => unsafe { response.artwork(data, size, CStr::from_ptr(mime.as_ptr())) },
        202 => response.json(202, flag_body(c"pending")),
        404 => response.error(404, c"Unknown artwork."),
        503 => response.error(503, c"Artwork is busy. Try again shortly."),
        _ => response.error(code, c"This artwork could not be loaded."),
    }
}

fn preferred_storage(response: &Response, request: &Request) -> c_int {
    let id = unsafe { json::cJSON_GetStringValue(request.field(c"storageId")) };
    let invalid = c"Expected storageId.";
    if id.is_null() || unsafe { CStr::from_ptr(id) }.count_bytes() >= 24 {
        return response.error(400, invalid);
    }
    let mut message = Message::new();
    let code = unsafe { storage_prefer(id, message.0.as_mut_ptr(), message.0.len()) };
    match code {
        200 => {
            let body = unsafe { json::cJSON_CreateObject() };
            unsafe { json::cJSON_AddStringToObject(body, c"preferredStorage".as_ptr(), id) };
            response.json(200, body)
        }
        400 => response.error(400, invalid),
        _ => response.error(code, message.text()),
    }
}

fn protected(response: &Response, path: &CStr, get: bool, request: &mut Request) -> c_int {
    let url = path.to_bytes();
    let files = http_files::endpoint(response, url, get, request);
    if files >= 0 {
        return files;
    }
    let settings = http_settings::endpoint(response, url, get, request);
    if settings >= 0 {
        return settings;
    }
    let downloads = http_queue::endpoint(response, url, get, request);
    if downloads >= 0 {
        return downloads;
    }

    let mut message = Message::new();
    match (get, url) {
        (_, b"/api/v1/installations") => {
            let code = if get {
                200
            } else {
                run(packages_action, request, &mut message)
            };
            if matches!(code, 200 | 202) {
                response.json(code, unsafe { packages_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (false, b"/api/v1/installations/stream") => {
            let mut peer = [0; 16];
            let code = unsafe {
                orbit_http_peer_ipv4(response.0, peer.as_mut_ptr(), peer.len());
                packages_stream(
                    request.0,
                    peer.as_ptr(),
                    message.0.as_mut_ptr(),
                    message.0.len(),
                )
            };
            if code == 202 {
                response.json(202, unsafe { packages_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (false, b"/api/v1/installations/files") => {
            let mut code = 200;
            let body = unsafe {
                packages_remove_files(
                    request.0,
                    &mut code,
                    message.0.as_mut_ptr(),
                    message.0.len(),
                )
            };
            if body.is_null() {
                response.error(code, message.text())
            } else {
                response.json(200, body)
            }
        }
        (true, b"/api/v1/storage") => response.json(200, storage::list_json()),
        (false, b"/api/v1/storage/preferred") => preferred_storage(response, request),
        (true, b"/api/v1/power") => response.json(200, unsafe { power_status() }),
        (false, b"/api/v1/power" | b"/api/v1/power/work") => {
            let code = if url == b"/api/v1/power" {
                run(power_action, request, &mut message)
            } else {
                // Authentication has already checked the Bearer prefix and token length.
                let owner = unsafe { response.header(c"Authorization").add(7) };
                unsafe {
                    power_client_work(request.0, owner, message.0.as_mut_ptr(), message.0.len())
                }
            };
            if code < 300 {
                response.json(200, unsafe { power_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (true, b"/api/v1/game-version") => game_version(response),
        (true, _) if url == b"/api/v1/artwork" || url.starts_with(b"/api/v1/art/") => {
            artwork(response, path)
        }
        (true, b"/api/v1/debrid") => response.json(200, unsafe { debrid_status() }),
        (false, b"/api/v1/debrid") => {
            let code = run(debrid_action, request, &mut message);
            request.scrub(c"apiKey");
            if matches!(code, 200 | 202) {
                response.json(code, unsafe { debrid_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (true, b"/api/v1/archive-account") => {
            response.json(200, unsafe { archive_account_status() })
        }
        (false, b"/api/v1/archive-account") => {
            let code = run(archive_account_action, request, &mut message);
            if code == 200 {
                let _lock = OrbitLock::acquire();
                remote_archive_account_changed_locked();
            }
            request.scrub(c"email");
            request.scrub(c"password");
            if code == 200 {
                response.json(200, unsafe { archive_account_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (true, b"/api/v1/viking-pass") => response.json(200, unsafe { viking_pass_status() }),
        (false, b"/api/v1/viking-pass") => {
            let code = run(viking_pass_action, request, &mut message);
            request.scrub(c"pass");
            if code == 200 {
                response.json(200, unsafe { viking_pass_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (true, b"/api/v1/settings/ntfy") => response.json(200, unsafe { ntfy_status() }),
        (false, b"/api/v1/settings/ntfy") => {
            let code = run(ntfy_configure, request, &mut message);
            request.scrub(c"password");
            if code == 200 {
                unsafe { updates_wake() };
                response.json(200, unsafe { ntfy_status() })
            } else {
                response.error(code, message.text())
            }
        }
        (false, b"/api/v1/settings/ntfy/test") => {
            let code =
                unsafe { ntfy_test(notify_ntfy_test(), message.0.as_mut_ptr(), message.0.len()) };
            if code == 200 {
                response.json(200, flag_body(c"sent"))
            } else {
                response.error(code, message.text())
            }
        }
        (true, b"/api/v1/browser") => response.json(200, unsafe { browser_status() }),
        (false, b"/api/v1/browser") => accepted(response, request, browser_action, browser_status),
        (true, b"/api/v1/bundles") => response.json(200, unsafe { bundle::status() }),
        (false, b"/api/v1/bundles") => accepted(response, request, bundle::action, bundle::status),
        (true, b"/api/v1/support") => response.json(200, support::status()),
        (true, b"/api/v1/announcements") => response.json(200, announcements::status()),
        (true, b"/api/v1/diagnostics") => response.json(200, diagnostics::snapshot()),
        (false, b"/api/v1/diagnostics/export") => match diagnostics::export(request) {
            Ok(report) => response.json(200, report),
            Err((code, message)) => response.error(code, message),
        },
        (_, b"/api/v1/library") => response.json(200, unsafe { library_snapshot(!get) }),
        (_, b"/api/v1/library/storage") => {
            response.json(200, unsafe { library_storage_snapshot(!get) })
        }
        (false, b"/api/v1/library/actions" | b"/api/v1/library/versions") => {
            let version = matches!(
                request.text(c"action").to_bytes(),
                b"preview-version" | b"replace-version" | b"cancel-replacement"
            );
            if version != (url == b"/api/v1/library/versions") {
                return response.error(
                    400,
                    c"Expected a supported action and its current Library identifiers.",
                );
            }
            let code = run(library_action, request, &mut message);
            if code == 202 {
                response.json(202, unsafe { library_snapshot(false) })
            } else {
                response.error(code, message.text())
            }
        }
        (_, b"/api/v1/favorites") => http_favorites::endpoint(response, get, request),
        (false, b"/api/v1/catalog/updates") => refresh_catalogue(response, request),
        (true, b"/api/v1/updates") => response.json(200, unsafe { updates_status() }),
        (false, b"/api/v1/updates") => accepted(response, request, updates_action, updates_status),
        (true, b"/api/v1/autoboot") => response.json(200, unsafe { autoboot_status() }),
        (false, b"/api/v1/autoboot" | b"/api/v1/integrations") => {
            let enabled = request.field(c"enabled");
            let value = unsafe {
                if json::cJSON_IsTrue(enabled) != 0 {
                    true
                } else if json::cJSON_IsFalse(enabled) != 0 {
                    false
                } else {
                    return response.error(400, c"Expected manager and enabled.");
                }
            };
            let apply = if url == b"/api/v1/integrations" {
                integration_set
            } else {
                autoboot_set
            };
            let code = unsafe {
                apply(
                    request.text(c"manager").as_ptr(),
                    value,
                    message.0.as_mut_ptr(),
                    message.0.len(),
                )
            };
            match code {
                200 => response.json(200, unsafe { autoboot_status() }),
                400 => response.error(400, c"Expected manager and enabled."),
                _ => response.error(code, message.text()),
            }
        }
        _ => response.error(404, c"Unknown endpoint."),
    }
}

unsafe fn parse_body(body: *const u8) -> Request {
    if body.is_null() {
        Request(ptr::null_mut())
    } else {
        Request::parse(unsafe { CStr::from_ptr(body.cast()) })
    }
}

unsafe fn companion(response: &Response, get: bool, body: *const u8) -> c_int {
    if !unsafe { orbit_http_authorized(response.0) } {
        return response.error(401, c"Pair this device first.");
    }
    let local = unsafe { orbit_http_local_peer(response.0) };
    if get {
        return response.json(200, unsafe { zero_companion_status(local) });
    }
    let request = unsafe { parse_body(body) };
    let mut peer = [0; 16];
    let mut message = [0; 192];
    let code = unsafe {
        orbit_http_peer_ipv4(response.0, peer.as_mut_ptr(), peer.len());
        zero_companion_update(
            request.0,
            peer.as_ptr(),
            local,
            message.as_mut_ptr(),
            message.len(),
        )
    };
    if code >= 400 {
        response.error(code, unsafe { CStr::from_ptr(message.as_ptr()) })
    } else {
        response.json(200, unsafe { zero_companion_status(false) })
    }
}

fn api(response: &Response, path: &CStr, get: bool, mut request: Request) -> c_int {
    if !get {
        if unsafe { json::cJSON_IsObject(request.0) } == 0 {
            return response.error(400, c"Expected a JSON object.");
        }
        match path.to_bytes() {
            b"/api/v1/session" => return http_pairing::enroll_lan_receiver(response),
            b"/api/v1/pair/show" => return http_pairing::show(response),
            b"/api/v1/pair" => return http_pairing::submit(response, &request),
            _ => {}
        }
    }
    if !path.to_bytes().starts_with(b"/api/") {
        return if get {
            -1
        } else {
            response.error(405, c"Method not supported.")
        };
    }
    if !unsafe { orbit_http_authorized(response.0) } {
        return response.error(401, c"Pair this device with your PS5 to continue.");
    }
    protected(response, path, get, &mut request)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_http_route(
    connection: *mut c_void,
    url: *const c_char,
    get: bool,
    body: *mut *mut u8,
    size: usize,
) -> c_int {
    let response = Response(connection);
    let path = unsafe { CStr::from_ptr(url) };
    let bytes = path.to_bytes();
    // Workers may release their snapshots while the service is stopping.
    if unsafe { orbit_is_stopping() }
        && (!get
            || (bytes.starts_with(b"/api/")
                && !matches!(bytes, b"/api/v1/system" | b"/api/v1/updates")))
    {
        return response.error(
            503,
            c"Orbit is stopping. Wait for shutdown before starting the saved payload.",
        );
    }
    let ticket_prefix = b"/api/v1/files/download/";
    if get && bytes.starts_with(ticket_prefix) {
        return unsafe {
            http_files::download(
                connection,
                url.add(ticket_prefix.len()),
                response.header(c"Range"),
            )
        };
    }
    if bytes == b"/api/v1/zero/companion" {
        return unsafe { companion(&response, get, *body) };
    }
    let links = unsafe { link_endpoint(connection, url, get, (*body).cast()) };
    if links >= 0 {
        return links;
    }
    if let Some(path) = bytes.strip_prefix(b"/api/v1/receive")
        && (path.is_empty() || path.starts_with(b"/"))
    {
        return unsafe { http_receive::endpoint(&response, path, get, body, size) };
    }
    if get && bytes == b"/api/v1/system" {
        return system(&response);
    }
    let catalog = unsafe { http_catalog::endpoint(connection, url, get) };
    if catalog >= 0 {
        return catalog;
    }
    if get && bytes == b"/api/v1/session" {
        return unsafe { http_pairing::session(connection, orbit_http_local_peer(connection)) };
    }
    let request = if get {
        Request(ptr::null_mut())
    } else {
        unsafe { parse_body(*body) }
    };
    api(&response, path, get, request)
}
