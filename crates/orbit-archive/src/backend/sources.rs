use std::ffi::{CStr, c_char, c_void};

use super::{
    json::{self, Json},
    release::{Release, text},
    remote_metadata::remote_sources_generation_locked,
    remote_routes,
};

const PROVIDERS: [(&CStr, &CStr); 5] = [
    (c"vikingfile", c"Vikingfile"),
    (c"archive", c"Archive.org"),
    (c"akirabox", c"AkiraBox"),
    (c"datanodes", c"DataNodes"),
    (c"remote", c"Community catalogues"),
];

unsafe extern "C" {
    fn orbit_curated_count_locked() -> usize;
    fn orbit_curated_release_locked(index: usize) -> *const Release;
    fn orbit_community_count_locked() -> usize;
}

pub(super) fn known(source: &CStr) -> bool {
    source == c"1fichier" || PROVIDERS.iter().any(|(id, _)| *id == source)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalogue_source_known(source: *const c_char) -> bool {
    !source.is_null() && known(unsafe { CStr::from_ptr(source) })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn source_enabled_locked(release: *const c_void) -> bool {
    let Some(release) = (unsafe { release.cast::<Release>().as_ref() }) else {
        return false;
    };
    let source = text(&release.source);
    if release.id() == c"orbit-network-check" || source == c"direct-url" || source == c"link" {
        return true;
    }
    if source == c"remote" {
        remote_routes::enabled(release)
    } else {
        known(source)
    }
}

/// Older clients use this read-only response to open the catalogue.
#[unsafe(no_mangle)]
pub(super) extern "C" fn sources_json_locked() -> *mut Json {
    let mut counts = [(0, 0); PROVIDERS.len()];
    for index in 0..unsafe { orbit_curated_count_locked() } {
        let release = unsafe { &*orbit_curated_release_locked(index) };
        let source = text(&release.source);
        if let Some(position) = PROVIDERS.iter().position(|(id, _)| *id == source) {
            let (bases, addons) = &mut counts[position];
            if release.addon_id[0] == 0 {
                *bases += 1;
            } else {
                *addons += 1;
            }
        }
    }

    let object = unsafe { json::cJSON_CreateObject() };
    if object.is_null() {
        return object;
    }
    let enabled = unsafe { json::cJSON_AddArrayToObject(object, c"enabled".as_ptr()) };
    let options = unsafe { json::cJSON_AddArrayToObject(object, c"options".as_ptr()) };
    unsafe {
        json::cJSON_AddTrueToObject(object, c"acknowledged".as_ptr());
        json::cJSON_AddNumberToObject(object, c"noticeVersion".as_ptr(), 1.0);
        json::cJSON_AddNumberToObject(
            object,
            c"remoteGeneration".as_ptr(),
            remote_sources_generation_locked() as f64,
        );
    }
    for ((id, label), (bases, addons)) in PROVIDERS.into_iter().zip(counts) {
        let bases = if id == c"remote" {
            unsafe { orbit_community_count_locked() }
        } else {
            bases
        };
        let item = unsafe { json::cJSON_CreateObject() };
        let name = unsafe { json::cJSON_CreateString(id.as_ptr()) };
        unsafe {
            if json::cJSON_AddItemToArray(enabled, name) == 0 {
                json::cJSON_Delete(name);
            }
            json::add_text(item, c"id", id);
            json::add_text(item, c"label", label);
            json::cJSON_AddNumberToObject(item, c"releaseCount".as_ptr(), bases as f64);
            json::cJSON_AddNumberToObject(item, c"addonReleaseCount".as_ptr(), addons as f64);
            json::cJSON_AddTrueToObject(item, c"downloadReady".as_ptr());
            if json::cJSON_AddItemToArray(options, item) == 0 {
                json::cJSON_Delete(item);
            }
        }
    }
    object
}
