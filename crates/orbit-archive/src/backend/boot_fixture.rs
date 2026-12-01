//! Native host fixtures replace catalogue fields before starting service threads.
use std::{ffi::CStr, ptr, slice};

use super::{
    json::{self, Json},
    release::{Release, set, text},
    sources,
};

#[repr(C)]
struct Fixture {
    releases: *mut Release,
    count: usize,
    catalogue: *mut Json,
    addons: *mut Json,
    firmware: *mut u32,
}

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
    fn orbit_boot_fixture() -> Fixture;
}

fn environment(key: &CStr) -> Option<&'static CStr> {
    // Startup reads the test environment before spawning workers.
    let value = unsafe { libc::getenv(key.as_ptr()) };
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
}

fn length(value: &CStr) -> i64 {
    unsafe { libc::strtoll(value.as_ptr(), ptr::null_mut(), 10) }
}

fn replace(row: *mut Json, key: &CStr, value: &CStr) {
    let field = unsafe { json::cJSON_GetObjectItemCaseSensitive(row, key.as_ptr()) };
    unsafe { json::cJSON_SetValuestring(field.cast_mut(), value.as_ptr()) };
}

fn source_bytes(release: &mut Release, url: &CStr, size: i64, sha: &CStr, source: Option<&CStr>) {
    set(&mut release.url, url.to_bytes());
    release.size = size;
    set(&mut release.sha256, sha.to_bytes());
    if let Some(source) = source {
        set(&mut release.source, source.to_bytes());
    }
}

fn archive(release: &mut Release, row: *mut Json, compression: &CStr) -> Option<()> {
    let filename = text(&release.filename).to_bytes();
    let stem_end = filename.iter().rposition(|&byte| byte == b'.')?;
    let extracted = environment(c"ORBIT_TEST_EXTRACTED_SIZE")?;
    if compression.count_bytes() >= release.compression.len() {
        return None;
    }
    let filename = [&filename[..stem_end], b".", compression.to_bytes()].concat();
    set(&mut release.filename, &filename);
    set(&mut release.compression, compression.to_bytes());
    release.extracted_size = length(extracted);

    if environment(c"ORBIT_TEST_UNVERIFIED").is_some() {
        release.archive_unverified = true;
        release.extracted_size = 0;
        set(&mut release.format, b"Unknown");
        replace(row, c"format", c"Unknown");
        unsafe { json::add_text(row, c"archiveContents", c"unverified") };
    }

    if let Some(asset) = environment(c"ORBIT_TEST_ASSET_COMPRESSION") {
        if asset != c"ZSTD" || release.archive_unverified {
            return None;
        }
        set(&mut release.format, b"Game folder");
        release.content_format[0] = 0;
        set(&mut release.asset_compression, asset.to_bytes());
        replace(row, c"format", text(&release.format));
        unsafe {
            json::cJSON_DeleteItemFromObjectCaseSensitive(row, c"contentFormat".as_ptr());
            json::add_text(row, c"assetCompression", asset);
        }
    }
    replace(row, c"filename", text(&release.filename));
    unsafe { json::add_text(row, c"compression", compression) };
    if !release.archive_unverified {
        unsafe {
            json::cJSON_AddNumberToObject(
                row,
                c"extractedBytes".as_ptr(),
                release.extracted_size as f64,
            )
        };
    }
    if let Some(password) = environment(c"ORBIT_TEST_ARCHIVE_PASSWORD") {
        set(&mut release.archive_password, password.to_bytes());
        unsafe { json::add_text(row, c"archivePassword", password) };
    }
    Some(())
}

fn install(fixture: Fixture, url: &CStr, size: i64) -> Option<()> {
    let releases = unsafe { slice::from_raw_parts_mut(fixture.releases, fixture.count) };
    if let Some(version) = environment(c"ORBIT_TEST_FIRMWARE") {
        // The SDK encodes 13.60 as 0x13600000.
        unsafe { *fixture.firmware = libc::strtoul(version.as_ptr(), ptr::null_mut(), 16) as u32 };
    }
    let (selected, row) = if let Some(addon) = environment(c"ORBIT_TEST_ADDON") {
        let index = releases
            .iter()
            .position(|release| release.id() == addon && release.addon_id[0] != 0)?;
        let row = unsafe { json::children(fixture.addons) }
            .find(|&row| unsafe { json::text(row, c"id") == addon })?;
        (index, row)
    } else {
        (
            0,
            unsafe { json::children(fixture.catalogue) }
                .next()
                .unwrap_or(ptr::null()),
        )
    };
    let row = row.cast_mut();
    releases.swap(0, selected);
    let (release, others) = releases.split_first_mut()?;
    let sha = environment(c"ORBIT_TEST_SHA256").unwrap_or(c"");
    let source = environment(c"ORBIT_TEST_SOURCE");
    if source.is_some_and(|source| !sources::known(source)) {
        return None;
    }
    source_bytes(release, url, size, sha, source);
    if let Some(browser) = environment(c"ORBIT_TEST_BROWSER_URL") {
        set(&mut release.browser_url, browser.to_bytes());
    }
    if let Some(also) = environment(c"ORBIT_TEST_ALSO").filter(|value| !value.is_empty()) {
        let ids = also.to_bytes();
        let ids = ids.strip_suffix(b",").unwrap_or(ids);
        for id in ids.split(|&byte| byte == b',') {
            let other = others
                .iter_mut()
                .find(|release| release.id().to_bytes() == id)?;
            source_bytes(other, url, size, sha, source);
            other.browser_url[0] = 0;
        }
    }
    if let Some(compression) = environment(c"ORBIT_TEST_COMPRESSION") {
        archive(release, row, compression)?;
    }
    if let Some(source) = source {
        replace(row, c"sourceId", source);
    }
    let title = c"Orbit local test file";
    set(&mut release.title, title.to_bytes());
    for (key, value) in [
        (c"title", title),
        (c"description", c"A disposable local HTTP fixture for testing the download controls. No PS5 is connected."),
        (c"provider", c"Local test server"),
        (c"cover", c"/orbit.svg"),
    ] {
        replace(row, key, value);
    }
    let size_field = unsafe { json::cJSON_GetObjectItemCaseSensitive(row, c"sizeBytes".as_ptr()) };
    if !size_field.is_null() {
        unsafe { json::cJSON_SetNumberHelper(size_field.cast_mut(), size as f64) };
    }
    Some(())
}

pub(super) fn apply() -> bool {
    if !unsafe { orbit_backend_test_mode() } {
        return true;
    }
    let url = environment(c"ORBIT_TEST_URL");
    let size = environment(c"ORBIT_TEST_SIZE");
    match (url, size) {
        (Some(url), Some(size)) if url.to_bytes().starts_with(b"http://127.0.0.1:") => {
            install(unsafe { orbit_boot_fixture() }, url, length(size)).is_some()
        }
        _ => {
            eprintln!("Tests require a loopback fixture URL and size.");
            false
        }
    }
}
