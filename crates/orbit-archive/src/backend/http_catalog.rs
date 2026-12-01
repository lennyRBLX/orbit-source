use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use super::{
    catalog_index::catalog_archive_page_locked,
    http::request_catalog_refresh,
    http_response::{NO_MEMORY, Response, catalog_body},
    json::{self, Json},
    release::{Release, text},
    remote_metadata::REQUEST_LIMIT,
    remote_metadata_view::{remote_metadata_json_locked, remote_title_options_locked},
    sources::sources_json_locked,
    state_lock::OrbitLock,
};

unsafe extern "C" {
    fn orbit_http_authorized(connection: *mut c_void) -> bool;
    fn catalog_status() -> *mut Json;
    fn catalog_retry_startup(message: *mut c_char, capacity: usize) -> c_int;
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn catalog_archive_detail_locked(detail: *mut Json, selected: *const Release) -> bool;
}

unsafe fn batch_size(ids: *const c_char) -> (usize, usize) {
    let bytes = if ids.is_null() {
        b"".as_slice()
    } else {
        unsafe { CStr::from_ptr(ids) }.to_bytes()
    };
    let count = usize::from(!bytes.is_empty()) + bytes.iter().filter(|&&byte| byte == b',').count();
    (count, bytes.len())
}

fn metadata(response: &Response, community: bool) -> c_int {
    let ids = response.query(c"ids");
    let (count, bytes) = unsafe { batch_size(ids) };
    if community {
        if count > REQUEST_LIMIT {
            return response.error(400, c"Request at most 32 metadata options at a time.");
        }
    } else if !(1..=32).contains(&count) || bytes >= 32 * 24 {
        return response.error(400, c"Request at most 32 catalogue entries.");
    }
    let body = {
        let _lock = OrbitLock::acquire();
        unsafe {
            if community {
                remote_metadata_json_locked(ids)
            } else {
                catalog_archive_page_locked(ids)
            }
        }
    };
    if body.is_null() {
        response.error(503, NO_MEMORY)
    } else {
        response.json(200, body)
    }
}

fn community_title(response: &Response) -> c_int {
    let id = response.query(c"release");
    let body = {
        let _lock = OrbitLock::acquire();
        title_by_id_locked(id)
    };
    if body.is_null() {
        response.error(404, c"This download option is no longer available.")
    } else {
        response.json(200, body)
    }
}

fn title_by_id_locked(id: *const c_char) -> *mut Json {
    if id.is_null() {
        return ptr::null_mut();
    }
    let mut storage = Release::empty();
    unsafe {
        release_find_into_locked(id, &mut storage)
            .as_ref()
            .map_or(ptr::null_mut(), |selected| title_detail(selected))
    }
}

fn community_titles(response: &Response) -> c_int {
    let ids = response.query(c"ids");
    let (count, bytes) = unsafe { batch_size(ids) };
    if !(1..=32).contains(&count) || bytes >= 32 * 24 {
        return response.error(400, c"Request at most 32 catalogue entries.");
    }
    let ids = unsafe { CStr::from_ptr(ids) }.to_bytes();
    let mut unique = Vec::with_capacity(count);
    for id in ids.split(|&byte| byte == b',') {
        if !(1..24).contains(&id.len()) {
            return response.error(400, c"Request at most 32 catalogue entries.");
        }
        let id = CString::new(id).expect("ID is a slice of a C string");
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    let body = unsafe { json::cJSON_CreateObject() };
    let titles = unsafe { json::cJSON_AddObjectToObject(body, c"titles".as_ptr()) };
    if titles.is_null() {
        unsafe { json::cJSON_Delete(body) };
        return response.error(503, NO_MEMORY);
    }
    {
        let _lock = OrbitLock::acquire();
        for id in unique {
            let detail = title_by_id_locked(id.as_ptr());
            if !detail.is_null()
                && unsafe { json::cJSON_AddItemToObject(titles, id.as_ptr(), detail) } == 0
            {
                unsafe {
                    json::cJSON_Delete(detail);
                    json::cJSON_Delete(body);
                }
                return response.error(503, NO_MEMORY);
            }
        }
    }
    response.json(200, body)
}

unsafe fn title_detail(selected: &Release) -> *mut Json {
    let body = unsafe {
        if selected.addon_id[0] != 0 && text(&selected.remote_catalog_id) == c"protobuf" {
            let body = json::cJSON_CreateObject();
            if json::cJSON_AddArrayToObject(body, c"releases".as_ptr()).is_null()
                || json::cJSON_AddArrayToObject(body, c"pspkg".as_ptr()).is_null()
            {
                json::cJSON_Delete(body);
                return ptr::null_mut();
            }
            body
        } else {
            remote_title_options_locked(selected)
        }
    };
    if !body.is_null() && !unsafe { catalog_archive_detail_locked(body, selected) } {
        unsafe { json::cJSON_Delete(body) };
        return ptr::null_mut();
    }
    body
}

pub(super) unsafe fn endpoint(connection: *mut c_void, url: *const c_char, get: bool) -> c_int {
    let response = Response(connection);
    let path = unsafe { CStr::from_ptr(url) }.to_bytes();
    match (get, path) {
        (true, b"/api/v1/catalog/updates") => response.json(200, unsafe { catalog_status() }),
        // First-run recovery is available before pairing.
        (false, b"/api/v1/catalog/startup") => {
            request_catalog_refresh(connection, catalog_retry_startup)
        }
        (true, b"/api/v1/catalog/metadata") => metadata(&response, false),
        (true, b"/api/v1/catalog" | b"/api/v1/addons") => unsafe {
            catalog_body(
                connection,
                response.header(c"Accept-Encoding"),
                path == b"/api/v1/addons",
            )
        },
        (
            true,
            b"/api/v1/community-title"
            | b"/api/v1/community-titles"
            | b"/api/v1/community-metadata",
        ) => {
            if !unsafe { orbit_http_authorized(connection) } {
                return response.error(401, c"Pair this device first.");
            }
            match path {
                b"/api/v1/community-title" => community_title(&response),
                b"/api/v1/community-titles" => community_titles(&response),
                _ => metadata(&response, true),
            }
        }
        (true, b"/api/v1/sources") => {
            let body = {
                let _lock = OrbitLock::acquire();
                sources_json_locked()
            };
            response.json(200, body)
        }
        (false, b"/api/v1/sources") => response.error(405, c"Method not supported."),
        _ => -1,
    }
}
