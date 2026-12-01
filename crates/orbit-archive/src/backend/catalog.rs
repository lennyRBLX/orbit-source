use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use crate::title_id::{Platform, filename_matches};

use super::{
    extract::copy_text,
    json::{self, Json},
    release::{Release, set, text},
};

const NETWORK_ID: &CStr = c"orbit-network-check";
const NETWORK_FILE: &CStr = c"Orbit-connection-test.txt";
const NETWORK_URL: &CStr = c"https://raw.githubusercontent.com/DaveGamble/cJSON/v1.7.19/LICENSE";
const NETWORK_SHA: &CStr = c"a36dda207c36db5818729c54e7ad4e8b0c6fba847491ba64f372c1a2037b6d5c";
const NETWORK_SIZE: i64 = 1084;

unsafe extern "C" {
    fn orbit_catalog_install_initial(
        catalog: *mut Json,
        addons: *mut Json,
        diagnostic: *const Release,
    );
    fn orbit_backend_test_mode() -> bool;
    fn link_release_valid(release: *const Release) -> bool;
    fn link_kind(release: *mut Release);
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn provider_url_supported(release: *const c_void) -> bool;
}

fn identifier(value: &[u8]) -> bool {
    !value.is_empty()
        && value
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(byte))
}

unsafe fn member(object: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()) }
}

unsafe fn string<'a>(node: *const Json) -> Option<&'a CStr> {
    let text = unsafe { json::cJSON_GetStringValue(node) };
    (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) })
}

unsafe fn text_field<'a>(
    object: *const Json,
    key: &CStr,
    cap: usize,
    required: bool,
) -> Option<&'a CStr> {
    let node = unsafe { member(object, key) };
    if !required && (node.is_null() || unsafe { json::cJSON_IsNull(node) } != 0) {
        return Some(c"");
    }
    let text = unsafe { string(node) }?;
    let bytes = text.to_bytes();
    (bytes.len() < cap
        && (!required || !bytes.is_empty())
        && bytes.iter().all(|&byte| byte >= 32 && byte != 127))
    .then_some(text)
}

const CONTEXT_FIELDS: [&CStr; 12] = [
    c"title",
    c"titleId",
    c"platform",
    c"gameId",
    c"format",
    c"contentFormat",
    c"assetCompression",
    c"addonId",
    c"baseGameId",
    c"baseGameTitle",
    c"addonType",
    c"contentId",
];

fn content_matches(content: &[u8], title: &[u8]) -> bool {
    (21..=36).contains(&content.len())
        && content[6] == b'-'
        && content[16] == b'_'
        && content[19] == b'-'
        && &content[7..16] == title
        && content
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || b"_-".contains(byte))
}

unsafe fn parse_context(
    object: *const Json,
    fields: [&mut [c_char]; CONTEXT_FIELDS.len()],
    requirements_output: &mut [c_char],
) -> Option<()> {
    if object.is_null() || unsafe { json::cJSON_IsNull(object) } != 0 {
        return Some(());
    }
    if unsafe { json::cJSON_IsObject(object) } == 0 {
        return None;
    }
    let mut values = [c""; CONTEXT_FIELDS.len()];
    for ((key, output), value) in CONTEXT_FIELDS.into_iter().zip(fields).zip(&mut values) {
        *value = unsafe { text_field(object, key, output.len(), false) }?;
        set(output, value.to_bytes());
    }
    let [
        _,
        title_id,
        _,
        game_id,
        format,
        _,
        _,
        addon_id,
        base_game_id,
        base_title,
        addon_type,
        content_id,
    ] = values;
    let requirements = unsafe { member(object, c"requirements") };
    if addon_id.is_empty() {
        return (requirements.is_null()
            && [base_game_id, base_title, addon_type, content_id]
                .iter()
                .all(|value| value.is_empty()))
        .then_some(());
    }
    if !identifier(addon_id.to_bytes())
        || addon_id != game_id
        || !identifier(base_game_id.to_bytes())
        || base_game_id == game_id
        || base_title.is_empty()
        || !matches!(
            addon_type.to_bytes(),
            b"expansion" | b"content-pack" | b"activation" | b"bundle"
        )
        || !matches!(format.to_bytes(), b"PKG" | b"FPKG" | b"Unknown")
        || unsafe { json::cJSON_IsObject(requirements) } == 0
        || (!content_id.is_empty() && !content_matches(content_id.to_bytes(), title_id.to_bytes()))
    {
        return None;
    }
    let ids = unsafe { member(requirements, c"titleIds") };
    if unsafe { json::cJSON_IsArray(ids) } == 0 {
        return None;
    }
    let first = unsafe { (*ids).child.as_ref() }?;
    if !first.next.is_null() || unsafe { string(first) } != Some(title_id) {
        return None;
    }
    for (key, cap) in [(c"edition", 256), (c"minimumVersion", 32), (c"notes", 1024)] {
        unsafe { text_field(requirements, key, cap, false) }?;
    }
    let encoded = unsafe { json::cJSON_PrintUnformatted(requirements) };
    if encoded.is_null() {
        return None;
    }
    let encoded_text = unsafe { CStr::from_ptr(encoded) };
    let fits = encoded_text.count_bytes() < requirements_output.len();
    if fits {
        set(requirements_output, encoded_text.to_bytes());
    }
    unsafe { json::cJSON_free(encoded.cast()) };
    fits.then_some(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn release_context_parse(
    object: *const Json,
    release: *mut Release,
) -> c_int {
    let release = unsafe { &mut *release };
    let fields = [
        &mut release.title[..],
        &mut release.title_id[..],
        &mut release.platform[..],
        &mut release.game_id[..],
        &mut release.format[..],
        &mut release.content_format[..],
        &mut release.asset_compression[..],
        &mut release.addon_id[..],
        &mut release.base_game_id[..],
        &mut release.base_title[..],
        &mut release.addon_type[..],
        &mut release.content_id[..],
    ];
    let requirements = &mut release.requirements;
    if unsafe { parse_context(object, fields, requirements) }.is_some() {
        0
    } else {
        -1
    }
}

unsafe fn exact_size(node: *const Json) -> Option<i64> {
    if unsafe { json::cJSON_IsNumber(node) } == 0 {
        return None;
    }
    let number = unsafe { (*node).number };
    const MAX: f64 = 9_007_199_254_740_991.0;
    ((1.0..=MAX).contains(&number) && number.trunc() == number).then_some(number as i64)
}

fn release_size(object: *const Json, release: &Release) -> Option<i64> {
    let filename = text(&release.filename).to_bytes();
    if !identifier(release.id().to_bytes())
        || filename.iter().any(|byte| matches!(byte, b'/' | b'\\'))
        || filename.windows(2).any(|pair| pair == b"..")
    {
        return None;
    }
    unsafe { exact_size(member(object, c"sizeBytes")) }
}

fn has_suffix(filename: &[u8], suffix: &[u8]) -> bool {
    filename.len() > suffix.len()
        && filename[filename.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

unsafe fn asset_size(object: *const Json, asset: &Release, unverified: &mut bool) -> Option<i64> {
    fn bytes(field: &[c_char]) -> &[u8] {
        text(field).to_bytes()
    }
    let hash = bytes(&asset.sha256);
    if !hash.is_empty() && (hash.len() != 64 || !hash.iter().all(u8::is_ascii_hexdigit)) {
        return None;
    }
    let contents = unsafe { member(object, c"archiveContents") };
    *unverified = unsafe { string(contents) } == Some(c"unverified");
    let format = bytes(&asset.format);
    let compression = bytes(&asset.compression);
    if (!contents.is_null() && !*unverified)
        || *unverified != (format == b"Unknown")
        || (*unverified && compression.is_empty())
    {
        return None;
    }
    let subtype_allowed = bytes(&asset.title_id).starts_with(b"PPSA")
        && asset.addon_id[0] == 0
        && !compression.is_empty()
        && matches!(format, b"Unknown" | b"Game folder");
    let content_format = bytes(&asset.content_format);
    if !content_format.is_empty() && (content_format != b"LZ4" || !subtype_allowed) {
        return None;
    }
    let asset_compression = bytes(&asset.asset_compression);
    if !asset_compression.is_empty()
        && (asset_compression != b"ZSTD" || !content_format.is_empty() || !subtype_allowed)
    {
        return None;
    }

    let extracted = unsafe { member(object, c"extractedBytes") };
    let has_no_estimate = extracted.is_null() || unsafe { json::cJSON_IsNull(extracted) } != 0;
    let filename = bytes(&asset.filename);
    let suffix: &[u8] = match compression {
        b"" => return (has_no_estimate && bytes(&asset.archive_password).is_empty()).then_some(0),
        b"zip" => b".zip",
        b"7z" => b".7z",
        // Keep the provider's .7z name when the actual decoder is RAR.
        b"rar" if has_suffix(filename, b".7z") => b".7z",
        b"rar" => b".rar",
        _ => return None,
    };
    if !has_suffix(filename, suffix) {
        return None;
    }
    if *unverified {
        has_no_estimate.then_some(0)
    } else {
        unsafe { exact_size(extracted) }
    }
}

fn release_platform(release: &Release) -> Option<&'static CStr> {
    let title_id = text(&release.title_id).to_bytes();
    let platform = text(&release.platform).to_bytes();
    let format = text(&release.format).to_bytes();
    let compressed = release.compression[0] != 0;
    let unverified = release.archive_unverified;
    let addon = release.addon_id[0] != 0;
    let valid_format = matches!(format, b"FFPFSC" | b"exFAT" | b"FPKG" | b"PKG")
        || (format == b"Game folder" && compressed)
        || unverified;
    if !identifier(text(&release.game_id).to_bytes()) || !valid_format {
        return None;
    }
    let expected = match Platform::from_title_id(title_id)? {
        Platform::Ps4 if matches!(format, b"FPKG" | b"PKG") || unverified => c"ps4",
        Platform::Ps5 if format != b"PKG" || addon => c"ps5",
        _ => return None,
    };
    (platform.is_empty() || platform == expected.to_bytes()).then_some(expected)
}

fn read_field(
    object: *const Json,
    key: &CStr,
    output: &mut [c_char],
    required: bool,
) -> Option<()> {
    let value = unsafe { text_field(object, key, output.len(), required) }?;
    set(output, value.to_bytes());
    Some(())
}

fn parse_release(object: *const Json, release: &mut Release, diagnostic: bool) -> Option<()> {
    *release = Release::empty();
    if unsafe { json::cJSON_IsObject(object) } == 0 {
        return None;
    }
    for (key, field) in [
        (c"id", &mut release.id[..]),
        (c"title", &mut release.title[..]),
    ] {
        read_field(object, key, field, true)?;
    }
    // Unusable optional display metadata disqualifies version matching only.
    for (key, field) in [
        (c"version", &mut release.remote_version[..]),
        (c"edition", &mut release.remote_edition[..]),
    ] {
        if read_field(object, key, field, false).is_none() {
            set(field, b"?");
        }
    }
    for (key, field, required) in [
        (c"titleId", &mut release.title_id[..], false),
        (c"platform", &mut release.platform[..], false),
        (c"gameId", &mut release.game_id[..], false),
        (c"filename", &mut release.filename[..], true),
        (c"url", &mut release.url[..], true),
        (c"sha256", &mut release.sha256[..], false),
        (c"sourceId", &mut release.source[..], false),
        (c"format", &mut release.format[..], false),
        (c"contentFormat", &mut release.content_format[..], false),
        (
            c"assetCompression",
            &mut release.asset_compression[..],
            false,
        ),
        (c"browserUrl", &mut release.browser_url[..], false),
        (c"compression", &mut release.compression[..], false),
        (c"archivePassword", &mut release.archive_password[..], false),
        (c"addonId", &mut release.addon_id[..], false),
        (c"baseGameId", &mut release.base_game_id[..], false),
        (c"baseGameTitle", &mut release.base_title[..], false),
        (c"addonType", &mut release.addon_type[..], false),
        (c"contentId", &mut release.content_id[..], false),
    ] {
        read_field(object, key, field, required)?;
    }
    release.size = release_size(object, release).unwrap_or(-1);
    if release.size < 0 {
        return None;
    }
    if text(&release.source) == c"link" {
        let contents = unsafe { member(object, c"archiveContents") };
        let extracted = unsafe { member(object, c"extractedBytes") };
        release.archive_unverified = unsafe { string(contents) } == Some(c"unverified");
        if (!contents.is_null() && !release.archive_unverified)
            || (!extracted.is_null() && unsafe { json::cJSON_IsNull(extracted) } == 0)
            || !unsafe { member(object, c"requirements") }.is_null()
            || !diagnostic
            || !unsafe { link_release_valid(release) }
        {
            return None;
        }
        unsafe { link_kind(release) };
        return Some(());
    }
    let mut unverified = false;
    release.extracted_size = unsafe { asset_size(object, release, &mut unverified) }.unwrap_or(-1);
    release.archive_unverified = unverified;
    if release.extracted_size < 0 {
        return None;
    }
    if release.id() == NETWORK_ID {
        return (diagnostic
            && release.size == NETWORK_SIZE
            && text(&release.filename) == NETWORK_FILE
            && text(&release.url) == NETWORK_URL
            && text(&release.sha256) == NETWORK_SHA)
            .then_some(());
    }
    let platform = release_platform(release)?;
    set(&mut release.platform, platform.to_bytes());
    if unsafe { release_context_parse(object, release) } != 0
        || !filename_matches(
            text(&release.filename).to_bytes(),
            text(&release.title_id).to_bytes(),
        )
    {
        return None;
    }
    let raw = ptr::from_ref(release).cast();
    if unsafe { orbit_backend_test_mode() && provider_supported(raw) } {
        return Some(());
    }
    (unsafe { provider_url_supported(raw) || provider_browser_supported(raw) }
        && (release.browser_url[0] == 0 || unsafe { provider_browser_supported(raw) }))
    .then_some(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn release_parse(
    object: *const Json,
    release: *mut Release,
    diagnostic: bool,
) -> c_int {
    if parse_release(object, unsafe { &mut *release }, diagnostic).is_some() {
        0
    } else {
        -1
    }
}

fn add(output: *mut Json, values: &[(&CStr, &CStr)]) {
    for &(key, value) in values {
        unsafe { json::add_text(output, key, value) };
    }
}

fn add_optional(output: *mut Json, values: &[(&CStr, &CStr)]) {
    for &(key, value) in values {
        if !value.is_empty() {
            unsafe { json::add_text(output, key, value) };
        }
    }
}

fn display_context(output: *mut Json, release: &Release, always_content_id: bool) {
    add_optional(
        output,
        &[
            (c"contentFormat", text(&release.content_format)),
            (c"assetCompression", text(&release.asset_compression)),
        ],
    );
    if release.addon_id[0] == 0 {
        return;
    }
    add(
        output,
        &[
            (c"addonId", text(&release.addon_id)),
            (c"baseGameId", text(&release.base_game_id)),
            (c"baseGameTitle", text(&release.base_title)),
            (c"addonType", text(&release.addon_type)),
        ],
    );
    let content = text(&release.content_id);
    if always_content_id || !content.is_empty() {
        unsafe { json::add_text(output, c"contentId", content) };
    }
    let text = text(&release.requirements);
    let requirements =
        unsafe { json::cJSON_ParseWithLength(text.as_ptr(), text.to_bytes_with_nul().len()) };
    if !requirements.is_null()
        && unsafe { json::cJSON_AddItemToObject(output, c"requirements".as_ptr(), requirements) }
            == 0
    {
        unsafe { json::cJSON_Delete(requirements) };
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn release_context_json(release: *const Release) -> *mut Json {
    let release = unsafe { &*release };
    let output = unsafe { json::cJSON_CreateObject() };
    add(
        output,
        &[
            (c"title", text(&release.title)),
            (c"titleId", text(&release.title_id)),
            (c"platform", text(&release.platform)),
            (c"gameId", text(&release.game_id)),
            (c"format", text(&release.format)),
        ],
    );
    display_context(output, release, true);
    output
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn release_json(release: *const Release) -> *mut Json {
    let release = unsafe { &*release };
    let output = unsafe { json::cJSON_CreateObject() };
    add(
        output,
        &[
            (c"id", release.id()),
            (c"title", text(&release.title)),
            (c"titleId", text(&release.title_id)),
            (c"gameId", text(&release.game_id)),
            (c"filename", text(&release.filename)),
            (c"url", text(&release.url)),
            (c"platform", text(&release.platform)),
            (c"sha256", text(&release.sha256)),
            (c"sourceId", text(&release.source)),
            (c"format", text(&release.format)),
        ],
    );
    display_context(output, release, false);
    add_optional(
        output,
        &[
            (c"browserUrl", text(&release.browser_url)),
            (c"remoteCatalogId", text(&release.remote_catalog_id)),
            (c"remoteLabel", text(&release.remote_label)),
            (c"sourceChoice", text(&release.remote_choice)),
            (c"providerPage", text(&release.remote_provider_page)),
            (c"pspkgMirrors", text(&release.pspkg_mirrors)),
            (c"edition", text(&release.remote_edition)),
            (c"version", text(&release.remote_version)),
            (c"region", text(&release.remote_region)),
            (c"sourcePage", text(&release.remote_source_page)),
            (c"formatHint", text(&release.remote_format_hint)),
            (c"compressionHint", text(&release.remote_compression_hint)),
            (c"filenameHint", text(&release.remote_filename)),
        ],
    );
    for (key, enabled) in [
        (c"syntheticFilename", release.remote_filename_synthetic),
        (c"addedImageSuffix", release.remote_image_suffix_added),
        (c"remotePage", release.remote_page),
    ] {
        if enabled {
            unsafe { json::cJSON_AddTrueToObject(output, key.as_ptr()) };
        }
    }
    let compression = text(&release.compression);
    add_optional(
        output,
        &[
            (c"mirrorKey", text(&release.mirror_key)),
            (c"archivePassword", text(&release.archive_password)),
            (c"compression", compression),
        ],
    );
    if !compression.is_empty() {
        if release.archive_unverified {
            unsafe { json::add_text(output, c"archiveContents", c"unverified") };
        } else {
            unsafe {
                json::cJSON_AddNumberToObject(
                    output,
                    c"extractedBytes".as_ptr(),
                    release.extracted_size as f64,
                )
            };
        }
    }
    unsafe {
        json::cJSON_AddNumberToObject(output, c"sizeBytes".as_ptr(), release.size as f64);
        if release.display_size > 0 {
            json::cJSON_AddNumberToObject(
                output,
                c"sizeEstimateBytes".as_ptr(),
                release.display_size as f64,
            );
        }
    }
    output
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn release_download_title(
    release: *const Release,
    out: *mut c_char,
    cap: usize,
) {
    let release = unsafe { &*release };
    let title = text(&release.title).to_bytes();
    if release.addon_id[0] == 0 {
        unsafe { copy_text(out, cap, title) };
        return;
    }
    let base = text(&release.base_title).to_bytes();
    let title = [base, " · ".as_bytes(), title, " · DLC".as_bytes()].concat();
    unsafe { copy_text(out, cap, &title) };
}

fn network_release() -> Release {
    let mut release = Release::empty();
    set(&mut release.id, NETWORK_ID.to_bytes());
    set(
        &mut release.title,
        /* i18n */ c"Orbit connection test".to_bytes(),
    );
    set(&mut release.filename, NETWORK_FILE.to_bytes());
    set(&mut release.url, NETWORK_URL.to_bytes());
    set(&mut release.sha256, NETWORK_SHA.to_bytes());
    release.size = NETWORK_SIZE;
    release
}

#[unsafe(no_mangle)]
extern "C" fn catalog_init() -> c_int {
    let catalog = unsafe { json::cJSON_CreateArray() };
    let addons = unsafe { json::cJSON_CreateArray() };
    if catalog.is_null() || addons.is_null() {
        unsafe {
            json::cJSON_Delete(catalog);
            json::cJSON_Delete(addons);
        }
        return -1;
    }
    unsafe { orbit_catalog_install_initial(catalog, addons, &network_release()) };
    0
}
