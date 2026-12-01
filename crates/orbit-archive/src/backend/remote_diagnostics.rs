use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use super::{
    json::{self, Json},
    release::Release,
    remote_catalog::source_package,
    remote_map::{Object, map_link},
    remote_saved::remote_metadata_option,
    remote_url::{browser_provider, lower_host, normalize},
};

unsafe extern "C" {
    fn release_find(id: *const c_char) -> *const Release;
    fn remote_source_enabled_locked(release: *const Release) -> bool;
    fn remote_link_missing_locked(release: *const c_void) -> bool;
    fn remote_mirror_group_locked(release: *const c_void) -> *const c_char;
    fn remote_next_mirror_locked(
        release: *const Release,
        after: *const c_char,
        mirror: *mut Release,
    ) -> bool;
}

unsafe fn diagnostic_url(row: *mut Json, field: &CStr, url: &CStr) {
    if url.is_empty() {
        return;
    }
    if !browser_provider(url.to_bytes()).is_empty() {
        unsafe { json::add_text(row, field, url) };
        return;
    }
    let host = lower_host(url)
        .filter(|host| host.len() < 254)
        .and_then(|host| CString::new(host).ok());
    unsafe { json::add_text(row, field, host.as_deref().unwrap_or(c"[invalid URL]")) };
}

unsafe fn diagnostics(root: *mut Json, entry: *const Json, source: &CStr) {
    unsafe {
        json::add_text(root, c"source", source);
        json::add_text(
            root,
            c"discovery",
            if entry.is_null() {
                c"not-in-cached-index"
            } else {
                c"discovered"
            },
        );
    }
    let entry_object = unsafe { Object::new(entry) };
    let rows = unsafe { json::cJSON_AddArrayToObject(root, c"links".as_ptr()) };
    let links = unsafe { json::children(entry_object.value(c"downloadLinks")) };
    let selected = unsafe { source_package(entry, source) };
    for (index, link) in links.enumerate() {
        if index == 64 {
            unsafe { json::cJSON_AddTrueToObject(root, c"truncated".as_ptr()) };
            break;
        }
        let row = unsafe { json::cJSON_CreateObject() };
        if row.is_null() {
            break;
        }
        let item = unsafe { Object::new(link) };
        let url = item.string(c"url");
        let normalized = normalize(url, 2048).and_then(|value| CString::new(value).ok());
        unsafe {
            diagnostic_url(row, c"rawUrl", url);
            json::cJSON_AddBoolToObject(
                row,
                c"normalized".as_ptr(),
                c_int::from(normalized.is_some()),
            );
            if let Some(url) = &normalized {
                diagnostic_url(row, c"normalizedUrl", url);
            }
            for key in [
                c"name",
                c"label",
                c"format",
                c"compression",
                c"assetCompression",
                c"part",
                c"volume",
                c"multipart",
                c"version",
                c"region",
                c"filename",
                c"sizeEstimateBytes",
            ] {
                let value = item.value(key);
                let string = json::cJSON_GetStringValue(value);
                if json::cJSON_IsNumber(value) != 0
                    || json::cJSON_IsTrue(value) != 0
                    || json::cJSON_IsFalse(value) != 0
                    || (!string.is_null() && CStr::from_ptr(string).count_bytes() < 256)
                {
                    let copy = json::cJSON_Duplicate(value, 1);
                    if json::cJSON_AddItemToObject(row, key.as_ptr(), copy) == 0 {
                        json::cJSON_Delete(copy);
                    }
                }
            }
        }
        let mut mapped = Release::empty();
        let result = if selected {
            map_link(&mut mapped, entry_object, item, source)
                .map_or_else(|error| error as c_int, |()| 0)
        } else {
            3
        };
        let installed = if result == 0 {
            unsafe { release_find(mapped.id.as_ptr()) }
        } else {
            ptr::null()
        };
        let enabled = !installed.is_null() && unsafe { remote_source_enabled_locked(installed) };
        let mut visible = enabled
            && unsafe {
                (*installed).remote_alias[0] == 0 && !remote_link_missing_locked(installed.cast())
            };
        let group = if installed.is_null() {
            c""
        } else {
            unsafe { CStr::from_ptr(remote_mirror_group_locked(installed.cast())) }
        };
        if visible && !group.is_empty() {
            let mut first = Release::empty();
            if unsafe {
                remote_next_mirror_locked(installed, c"".as_ptr(), &mut first)
                    && first.id() < (*installed).id()
            } {
                visible = false;
            }
        }
        let reason = match result {
            2 => c"multipart",
            1 => c"unsupported-format",
            3 => c"wrong-platform-or-section",
            0 => c"",
            _ => c"invalid-url-or-fields",
        };
        let status = if result != 0 {
            c"rejected"
        } else if installed.is_null() {
            c"not-retained"
        } else {
            c"retained"
        };
        unsafe {
            json::add_text(row, c"importResult", c"in-cache");
            json::add_text(row, c"filterReason", reason);
            json::add_text(row, c"mapResult", status);
            if !installed.is_null() {
                json::add_text(row, c"releaseId", (*installed).id());
                json::add_text(row, c"mirrorGroup", group);
            }
            json::cJSON_AddBoolToObject(row, c"visible".as_ptr(), c_int::from(visible));
            json::cJSON_AddBoolToObject(
                row,
                c"metadataEligible".as_ptr(),
                c_int::from(enabled && remote_metadata_option(installed)),
            );
            if json::cJSON_AddItemToArray(rows, row) == 0 {
                json::cJSON_Delete(row);
            }
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_catalog_diagnostics_locked(
    entry: *const Json,
    source: *const c_char,
) -> *mut Json {
    let root = unsafe { json::cJSON_CreateObject() };
    if !root.is_null() {
        unsafe { diagnostics(root, entry, CStr::from_ptr(source)) };
    }
    root
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pegasus_entry_to_release(
    entry: *const Json,
    source: *const c_char,
    release: *mut Release,
) -> c_int {
    let entry = unsafe { Object::new(entry) };
    let links = entry.value(c"downloadLinks");
    if unsafe { json::cJSON_IsArray(links) } == 0 {
        return -1;
    }
    let source = unsafe { CStr::from_ptr(source) };
    let mut unsupported = false;
    for link in unsafe { json::children(links) } {
        let mut candidate = Release::empty();
        let result = map_link(&mut candidate, entry, unsafe { Object::new(link) }, source);
        unsafe { release.write(candidate) };
        match result {
            Ok(()) => return 0,
            Err(error) => unsupported |= error as c_int > 0,
        }
    }
    if unsupported { 1 } else { -1 }
}
