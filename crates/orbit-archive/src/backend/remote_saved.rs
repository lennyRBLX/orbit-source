use std::ffi::{CStr, CString, c_char, c_int, c_void};

use super::{
    catalog_wire::valid_identifier,
    json::{self, Json},
    provider_network::public_url,
    release::{Release, set, text},
    remote_file::{
        FileError, compression, extension, label_format, set_direct_file, set_file_format,
        valid_filename, write_bytes,
    },
    remote_map::{Object, hosted_page},
    remote_release::{
        choice_id, direct_id, identify_archive, identify_community, lower_hash, validate_release,
    },
    remote_url::{browser_provider, filename, fixture_path, lower_host, normalize_archive},
};

unsafe extern "C" {
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    pub(super) fn provider_link_url(release: *const Release) -> *const c_char;
    pub(super) fn provider_torbox_url(
        release: *const Release,
        canonical: *mut c_char,
    ) -> *const c_char;
}

type Result<T> = std::result::Result<T, FileError>;

fn fields<const N: usize>(entry: Object, fields: [(&CStr, &mut [c_char]); N]) -> Result<()> {
    for (key, field) in fields {
        set(field, entry.checked(key, field.len())?.to_bytes());
    }
    Ok(())
}

fn absent_or_true(entry: Object, key: &CStr) -> Result<bool> {
    let value = entry.value(key);
    if value.is_null() {
        Ok(false)
    } else if unsafe { json::cJSON_IsTrue(value) } != 0 {
        Ok(true)
    } else {
        Err(FileError::Invalid)
    }
}

fn parse_remote(entry: Object, r: &mut Release) -> Result<()> {
    if !entry.valid() {
        return Err(FileError::Invalid);
    }
    r.remote_page = absent_or_true(entry, c"remotePage")?;
    r.remote_image_suffix_added = absent_or_true(entry, c"addedImageSuffix")?;
    r.remote_filename_synthetic = entry.is_true(c"syntheticFilename");
    fields(
        entry,
        [
            (c"sourceId", &mut r.source[..]),
            (c"remoteCatalogId", &mut r.remote_catalog_id),
            (c"title", &mut r.title),
            (c"mirrorKey", &mut r.mirror_key),
            (c"titleId", &mut r.title_id),
            (c"platform", &mut r.platform),
            (c"format", &mut r.format),
            (c"filename", &mut r.filename),
            (c"url", &mut r.url),
            (c"browserUrl", &mut r.browser_url),
            (c"remoteLabel", &mut r.remote_label),
            (c"providerPage", &mut r.remote_provider_page),
            (c"pspkgMirrors", &mut r.pspkg_mirrors),
            (c"sourceChoice", &mut r.remote_choice),
            (c"version", &mut r.remote_version),
            (c"region", &mut r.remote_region),
            (c"edition", &mut r.remote_edition),
            (c"formatHint", &mut r.remote_format_hint),
            (c"compressionHint", &mut r.remote_compression_hint),
            (c"filenameHint", &mut r.remote_filename),
            (c"sourcePage", &mut r.remote_source_page),
            (c"sha256", &mut r.sha256),
            (c"compression", &mut r.compression),
            (c"archivePassword", &mut r.archive_password),
        ],
    )?;
    r.size = entry.integer(c"sizeBytes")?.unwrap_or(0);
    r.extracted_size = entry.integer(c"extractedBytes")?.unwrap_or(0);
    r.display_size = entry.integer(c"sizeEstimateBytes")?.unwrap_or(0);
    if text(&r.source) != c"remote"
        || (r.mirror_key[0] != 0 && !lower_hash(text(&r.mirror_key).to_bytes()))
        || (r.remote_page && r.browser_url[0] == 0)
        || !validate_release(r)
    {
        return Err(FileError::Invalid);
    }
    if text(&r.remote_catalog_id) == c"protobuf" {
        fields(
            entry,
            [
                (c"gameId", &mut r.game_id[..]),
                (c"addonId", &mut r.addon_id),
                (c"baseGameId", &mut r.base_game_id),
                (c"baseGameTitle", &mut r.base_title),
                (c"addonType", &mut r.addon_type),
            ],
        )?;
        if !valid_identifier(text(&r.game_id).to_bytes()) {
            return Err(FileError::Invalid);
        }
        if r.addon_id[0] != 0 {
            if text(&r.addon_id) != text(&r.game_id)
                || !valid_identifier(text(&r.base_game_id).to_bytes())
                || r.base_title[0] == 0
                || r.addon_type[0] == 0
            {
                return Err(FileError::Invalid);
            }
        } else if r.base_game_id[0] != 0 || r.base_title[0] != 0 || r.addon_type[0] != 0 {
            return Err(FileError::Invalid);
        }
        identify_archive(r);
    } else {
        identify_community(r);
    }
    if r.id() != entry.string(c"id") || text(&r.game_id) != entry.string(c"gameId") {
        return Err(FileError::Invalid);
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_release_parse(
    entry: *const Json,
    release: *mut Release,
) -> c_int {
    let mut r = Release::empty();
    let result = parse_remote(unsafe { Object::new(entry) }, &mut r);
    unsafe { release.write(r) };
    result.map_or_else(|_| -1, |()| 0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_page_pending(release: *const Release) -> bool {
    unsafe { &*release }.pending()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn release_filename_matches(
    release: *const Release,
    name: *const c_char,
) -> bool {
    filename_matches(
        unsafe { &*release },
        unsafe { CStr::from_ptr(name) }.to_bytes(),
    )
}

/// Whether two providers name the same file. Hosts often add or drop a
/// bracketed site tag (`Game [PSPKG.com].pkg` against `Game.pkg`) or change
/// separators; the extension and every other letter and digit must agree.
pub(super) fn same_file_name(expected: &[u8], actual: &[u8]) -> bool {
    fn split(name: &[u8]) -> Option<(&[u8], &[u8])> {
        let dot = name.iter().rposition(|&b| b == b'.')?;
        let extension = &name[dot + 1..];
        (!extension.is_empty() && extension.iter().all(u8::is_ascii_alphanumeric))
            .then(|| (&name[..dot], extension))
    }
    fn letters(stem: &[u8]) -> Vec<u8> {
        let mut depth = 0usize;
        let mut out = Vec::with_capacity(stem.len());
        for &byte in stem {
            match byte {
                b'[' => depth += 1,
                b']' => depth = depth.saturating_sub(1),
                _ if depth == 0 && byte.is_ascii_alphanumeric() => {
                    out.push(byte.to_ascii_lowercase());
                }
                _ => {}
            }
        }
        out
    }
    if expected == actual {
        return true;
    }
    let (Some((left, left_ext)), Some((right, right_ext))) = (split(expected), split(actual))
    else {
        return false;
    };
    if !left_ext.eq_ignore_ascii_case(right_ext) {
        return false;
    }
    let left = letters(left);
    left.len() >= 4 && left == letters(right)
}

pub(super) fn filename_matches(r: &Release, name: &[u8]) -> bool {
    let filename = text(&r.filename).to_bytes();
    same_file_name(filename, name)
        || (r.remote_image_suffix_added
            && extension(filename)
                .is_some_and(|ext| &filename[..filename.len() - ext.len()] == name))
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn job_needs_browser(release: *const Release) -> bool {
    unsafe {
        (&*release).pending()
            || (text(&(&*release).source) == c"link" && (&*release).browser_url[0] != 0)
            || (!provider_supported(release.cast()) && provider_browser_supported(release.cast()))
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_link_host(
    release: *const Release,
    host: *mut c_char,
    cap: usize,
) -> bool {
    let mut canonical = [0; 2048];
    let url = unsafe { CStr::from_ptr(provider_torbox_url(release, canonical.as_mut_ptr())) };
    if let Some(path) =
        fixture_path(url.to_bytes()).and_then(|path| path.strip_prefix(b"/pspkg-provider/"))
    {
        let name = path.split(|&byte| byte == b'/').next().unwrap_or_default();
        return !name.is_empty() && unsafe { write_bytes(host, cap, name) };
    }
    lower_host(url).is_some_and(|name| unsafe { write_bytes(host, cap, &name) })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_metadata_option(release: *const Release) -> bool {
    let url = unsafe { CStr::from_ptr(provider_link_url(release)) };
    public_url(Some(url), false)
}

pub(super) fn identify_pspkg_choice(release: &mut Release, url: &CStr, index: usize) {
    let choice = choice_id(release.id(), url, index);
    set(&mut release.remote_choice, &choice);
    identify_community(release);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_identify_choice(
    release: *mut Release,
    url: *const c_char,
    index: usize,
) {
    let url = unsafe { CStr::from_ptr(url) }.to_owned();
    identify_pspkg_choice(unsafe { &mut *release }, &url, index);
}

fn initialize_direct(r: &mut Release, url: &CStr) -> bool {
    let Some(id) = direct_id(url, r.url.len()) else {
        return false;
    };
    set(&mut r.id, &id);
    set(&mut r.source, b"direct-url");
    set(&mut r.platform, b"ps5");
    set(&mut r.url, url.to_bytes());
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn direct_release_init(release: *mut Release, url: *const c_char) -> bool {
    let mut r = Release::empty();
    let result = !url.is_null() && initialize_direct(&mut r, unsafe { CStr::from_ptr(url) });
    unsafe { release.write(r) };
    result
}

fn parse_direct(entry: Object, r: &mut Release) -> Result<()> {
    if !initialize_direct(r, entry.string(c"url")) {
        return Err(FileError::Invalid);
    }
    set_direct_file(r, entry.string(c"filename"))?;
    r.size = entry.integer(c"sizeBytes")?.unwrap_or(0);
    if r.size < 8
        || r.id() != entry.string(c"id")
        || text(&r.format) != entry.string(c"format")
        || text(&r.compression) != entry.string(c"compression")
    {
        return Err(FileError::Invalid);
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn direct_release_parse(
    entry: *const Json,
    release: *mut Release,
) -> c_int {
    let mut r = Release::empty();
    let result = parse_direct(unsafe { Object::new(entry) }, &mut r);
    unsafe { release.write(r) };
    result.map_or_else(|_| -1, |()| 0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_release_id(release: *mut Release) {
    identify_archive(unsafe { &mut *release });
}

pub(super) fn archive_route(
    r: &mut Release,
    raw_url: &CStr,
    name: &CStr,
    extension: &[u8],
    size: i64,
    estimate: bool,
) -> bool {
    let Some(url) =
        normalize_archive(raw_url, r.url.len()).and_then(|bytes| CString::new(bytes).ok())
    else {
        return false;
    };
    if browser_provider(url.to_bytes()) == c"pspkg"
        || url.as_c_str() == c"https://datanodes.to/download"
    {
        return false;
    }
    let mut direct = *r;
    let file = filename(&url, r.filename.len()).and_then(|name| CString::new(name).ok());
    let classified = file.as_ref().map_or(Err(FileError::Invalid), |file| {
        set_file_format(&mut direct, file, true, None, false)
    });
    match classified {
        Ok(()) if !hosted_page(&url) => {
            *r = direct;
            set(&mut r.url, url.to_bytes());
            if estimate {
                r.display_size = size;
            } else {
                r.size = size;
            }
        }
        Ok(()) | Err(FileError::Invalid) => {
            if url.count_bytes() >= r.browser_url.len() {
                return false;
            }
            let suffix = (!extension.is_empty())
                .then(|| [b".".as_slice(), &extension[..extension.len().min(22)]].concat());
            r.remote_page = true;
            set(&mut r.browser_url, url.to_bytes());
            r.display_size = size;
            if valid_filename(name) {
                if matches!(
                    set_file_format(r, name, true, suffix.as_deref(), false),
                    Err(FileError::Excluded | FileError::Multipart)
                ) {
                    return false;
                }
                set(&mut r.remote_filename, name.to_bytes());
                r.remote_image_suffix_added = false;
                r.filename[0] = 0;
            }
            if !extension.is_empty() && text(&r.format) == c"Unknown" {
                let hint = label_format(extension);
                if !hint.is_empty() {
                    set(&mut r.format, hint.to_bytes());
                }
            }
            if let Some(suffix) = suffix
                && r.compression[0] == 0
            {
                set(&mut r.compression, compression(&suffix).to_bytes());
            }
            if r.compression[0] != 0 {
                r.remote_compression_hint.copy_from_slice(&r.compression);
            }
        }
        Err(FileError::Excluded | FileError::Multipart) => return false,
    }
    if !validate_release(r) {
        return false;
    }
    identify_archive(r);
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_route(
    release: *mut Release,
    url: *const c_char,
    filename: *const c_char,
    extension: *const c_char,
    size: u64,
    estimate: bool,
) -> bool {
    let [url, filename, extension] =
        [url, filename, extension].map(|raw| unsafe { CStr::from_ptr(raw).to_owned() });
    archive_route(
        unsafe { &mut *release },
        &url,
        &filename,
        extension.to_bytes(),
        size as i64,
        estimate,
    )
}

#[cfg(test)]
mod name_tests {
    use super::same_file_name;

    #[test]
    fn matches_the_same_file_across_providers() {
        assert!(same_file_name(
            b"GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes [PSPKG.com].pkg",
            b"GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg"
        ));
        assert!(same_file_name(b"Game Name v1.00.pkg", b"Game.Name.v1.00.PKG"));
        assert!(!same_file_name(b"Game v1.00.pkg", b"Game v1.01.pkg"));
        assert!(!same_file_name(b"Game.pkg", b"Game.rar"));
        assert!(!same_file_name(b"[PSPKG.com].pkg", b".pkg"));
    }
}
