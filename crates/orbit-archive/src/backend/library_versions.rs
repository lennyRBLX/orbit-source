use std::ffi::{CStr, c_char, c_void};

use super::{
    extract::copy_text,
    json::{self, Json},
    release::{Release, set, text},
    state_lock::OrbitLock,
};
use crate::{
    library_version::{Evidence, matched_version, numeric},
    pspkg::{ContentKind, compare_versions, content_kind},
};

unsafe extern "C" {
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn orbit_library_catalog_at_locked(index: usize) -> *const Release;
    fn orbit_library_catalog_filename_locked(
        release: *const Release,
        request: bool,
    ) -> *const c_char;
    fn orbit_library_catalog_link_missing_locked(release: *const Release) -> bool;
    fn orbit_library_catalog_game_locked(title_id: *const c_char) -> *const Json;
    fn orbit_library_catalog_detail_locked(detail: *mut Json, release: *const Release) -> bool;
}

fn recorded_filename(release: &Release) -> &CStr {
    if release.remote_filename_synthetic {
        c""
    } else if release.remote_filename[0] != 0 {
        text(&release.remote_filename)
    } else {
        text(&release.filename)
    }
}

unsafe fn version<'a>(game: *const Json, release: &'a Release, file: &'a CStr) -> Option<&'a str> {
    let id = unsafe { json::text(game, c"titleId") };
    let platform = text(&release.platform);
    let format = text(&release.format);
    if !numeric(unsafe { json::text(game, c"version") }.to_bytes())
        || id.is_empty()
        || id != text(&release.title_id)
        || platform != unsafe { json::text(game, c"platform") }
        || platform == c"unknown"
        || release.addon_id[0] != 0
        || release.base_game_id[0] != 0
        || matches!(format.to_bytes(), b"" | b"Unknown")
    {
        return None;
    }
    let label = text(&release.remote_label);
    let edition = text(&release.remote_edition);
    let kind = content_kind(label.to_bytes(), file.to_bytes(), b"", edition.to_bytes());
    // An update package alone cannot replace a removed base game.
    if kind == ContentKind::AddOn
        || ((format == c"PKG" || format == c"FPKG") && kind != ContentKind::Game)
    {
        return None;
    }
    matched_version(&Evidence {
        installed_edition: unsafe { json::text(game, c"edition") }.to_bytes(),
        installed_title: unsafe { json::text(game, c"title") }.to_bytes(),
        title_id: id.to_bytes(),
        title: text(&release.title).to_bytes(),
        edition: edition.to_bytes(),
        label: label.to_bytes(),
        filename: file.to_bytes(),
        reported: text(&release.remote_version).to_bytes(),
    })
}

unsafe fn catalog_version(
    game: *const Json,
    release: &Release,
    request: bool,
    output: &mut [c_char; 32],
) -> bool {
    let file = unsafe { CStr::from_ptr(orbit_library_catalog_filename_locked(release, request)) };
    // Preserve the filename capacity used by releases loaded through every other path.
    let mut resolved = Release::empty().remote_filename;
    let file = if file.is_empty() {
        recorded_filename(release)
    } else {
        set(&mut resolved, file.to_bytes());
        text(&resolved)
    };
    output[0] = 0;
    if let Some(version) = unsafe { version(game, release, file) } {
        set(output, version.as_bytes());
        true
    } else {
        false
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_build_version(
    game: *const Json,
    release: *const Release,
    output: *mut c_char,
) -> bool {
    let release = unsafe { &*release };
    let result = unsafe { version(game, release, recorded_filename(release)) };
    unsafe { copy_text(output, 32, result.unwrap_or_default().as_bytes()) };
    result.is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_catalog_version_locked(
    game: *const Json,
    release: *const Release,
    request: bool,
    output: *mut c_char,
) -> bool {
    let mut resolved = [0; 32];
    let found = unsafe { catalog_version(game, &*release, request, &mut resolved) };
    unsafe { copy_text(output, 32, text(&resolved).to_bytes()) };
    found
}

unsafe fn add_choice(game: *const Json, release: &Release, request: bool, choices: *mut Json) {
    if !unsafe { source_enabled_locked(std::ptr::from_ref(release).cast()) }
        || unsafe { orbit_library_catalog_link_missing_locked(release) }
    {
        return;
    }
    let mut version = [0; 32];
    if !unsafe { catalog_version(game, release, request, &mut version) } {
        return;
    }
    let item = unsafe { json::cJSON_CreateObject() };
    if item.is_null() {
        return;
    }
    let provider = text(&release.remote_catalog_id);
    let provider = if provider.is_empty() {
        text(&release.source)
    } else {
        provider
    };
    unsafe {
        json::add_text(item, c"releaseId", release.id());
        json::add_text(item, c"version", text(&version));
        json::add_text(item, c"format", text(&release.format));
        json::add_text(item, c"provider", provider);
        if json::cJSON_AddItemToArray(choices, item) == 0 {
            json::cJSON_Delete(item);
        }
    }
}

unsafe fn add_archive_choices(
    game: *const Json,
    title: &mut Release,
    request: bool,
    choices: *mut Json,
) {
    let record = unsafe { orbit_library_catalog_game_locked(title.title_id.as_ptr()) };
    if record.is_null() {
        return;
    }
    set(
        &mut title.game_id,
        unsafe { json::text(record, c"id") }.to_bytes(),
    );
    let detail = unsafe { json::cJSON_CreateObject() };
    if detail.is_null() {
        return;
    }
    unsafe {
        let rows = json::cJSON_AddArrayToObject(detail, c"releases".as_ptr());
        let indices = json::cJSON_AddArrayToObject(detail, c"pspkg".as_ptr());
        if !rows.is_null()
            && !indices.is_null()
            && orbit_library_catalog_detail_locked(detail, title)
        {
            for row in json::children(rows) {
                let mut selected = Release::empty();
                let release =
                    release_find_into_locked(json::text(row, c"id").as_ptr(), &mut selected);
                if let Some(release) = release.as_ref() {
                    add_choice(game, release, request, choices);
                }
            }
        }
        json::cJSON_Delete(detail);
    }
}

// Provider metadata requests join the existing background queue.
#[unsafe(no_mangle)]
unsafe extern "C" fn library_version_choices(games: *mut Json, request_metadata: bool) {
    for game in unsafe { json::children(games) } {
        let installed = unsafe { json::text(game, c"version") };
        if !numeric(installed.to_bytes()) {
            continue;
        }
        let choices =
            unsafe { json::cJSON_AddArrayToObject(game.cast_mut(), c"versions".as_ptr()) };
        if choices.is_null() {
            continue;
        }
        let mut title = Release::empty();
        for (field, key) in [
            (title.title_id.as_mut_slice(), c"titleId"),
            (title.title.as_mut_slice(), c"title"),
            (title.platform.as_mut_slice(), c"platform"),
        ] {
            set(field, unsafe { json::text(game, key) }.to_bytes());
        }
        {
            let _lock = OrbitLock::acquire();
            for index in 0.. {
                let Some(release) = (unsafe { orbit_library_catalog_at_locked(index).as_ref() })
                else {
                    break;
                };
                if text(&release.title_id) == text(&title.title_id)
                    && text(&release.platform) == text(&title.platform)
                    && release.remote_alias[0] == 0
                {
                    unsafe { add_choice(game, release, request_metadata, choices) };
                }
            }
            unsafe { add_archive_choices(game, &mut title, request_metadata, choices) };
        }
        let mut best = c"";
        for choice in unsafe { json::children(choices) } {
            let version = unsafe { json::text(choice, c"version") };
            if compare_versions(version.to_bytes(), installed.to_bytes()).is_gt()
                && compare_versions(version.to_bytes(), best.to_bytes()).is_gt()
            {
                best = version;
            }
        }
        if !best.is_empty() {
            unsafe { json::add_text(game.cast_mut(), c"availableVersion", best) };
        }
    }
}
