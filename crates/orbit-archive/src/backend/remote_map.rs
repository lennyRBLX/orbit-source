use std::ffi::{CStr, CString};

use crate::pspkg::{fixture_origin_allowed, page_matches};

use super::{
    json::{self, Json, cJSON_GetObjectItemCaseSensitive as field},
    provider_network::public_url,
    release::{Release, set, text},
    remote_catalog::{provider_index, pspkg_platform},
    remote_file::{
        FileError, label_format, multipart_number, set_file_format, token, unsupported_label,
        valid_filename,
    },
    remote_release::{identifier, identify_community, validate_release},
    remote_url::{browser_provider, filename, fixture_path, lower_host, normalize},
    text::valid_text,
};

type Result<T> = std::result::Result<T, FileError>;

#[derive(Clone, Copy)]
pub(super) struct Object(*const Json);

impl Object {
    pub(super) unsafe fn new(raw: *const Json) -> Self {
        Self(raw)
    }

    pub(super) fn valid(self) -> bool {
        unsafe { json::cJSON_IsObject(self.0) != 0 }
    }

    pub(super) fn value(self, key: &CStr) -> *const Json {
        unsafe { field(self.0, key.as_ptr()) }
    }

    pub(super) fn string(&self, key: &CStr) -> &CStr {
        unsafe { json::text(self.0, key) }
    }

    pub(super) fn is_true(self, key: &CStr) -> bool {
        unsafe { json::cJSON_IsTrue(self.value(key)) != 0 }
    }

    pub(super) fn checked(&self, key: &CStr, capacity: usize) -> Result<&CStr> {
        let value = self.value(key);
        if value.is_null() || unsafe { json::cJSON_IsNull(value) != 0 } {
            return Ok(c"");
        }
        let string = unsafe { json::cJSON_GetStringValue(value) };
        if string.is_null() {
            return Err(FileError::Invalid);
        }
        let string = unsafe { CStr::from_ptr(string) };
        if string.count_bytes() >= capacity || !valid_text(string.to_bytes()) {
            return Err(FileError::Invalid);
        }
        Ok(string)
    }

    pub(super) fn integer(self, key: &CStr) -> Result<Option<i64>> {
        let value = self.value(key);
        if value.is_null() || unsafe { json::cJSON_IsNull(value) != 0 } {
            return Ok(None);
        }
        if unsafe { json::cJSON_IsNumber(value) } == 0 {
            return Err(FileError::Invalid);
        }
        let number = unsafe { (*value).number };
        if !(0.0..=9_007_199_254_740_991.0).contains(&number) || number.fract() != 0.0 {
            return Err(FileError::Invalid);
        }
        Ok(Some(number as i64))
    }
}

fn first<'a>(primary: &'a CStr, fallback: impl FnOnce() -> &'a CStr) -> &'a CStr {
    if primary.is_empty() {
        fallback()
    } else {
        primary
    }
}

fn text_from<'a>(
    link: &'a Object,
    entry: &'a Object,
    key: &CStr,
    capacity: usize,
) -> Result<&'a CStr> {
    let value = link.checked(key, capacity)?;
    if value.is_empty() {
        entry.checked(key, capacity)
    } else {
        Ok(value)
    }
}

fn number_from(link: Object, entry: Object, key: &CStr) -> Result<i64> {
    let value = link.integer(key)?.unwrap_or(0);
    if value == 0 {
        Ok(entry.integer(key)?.unwrap_or(0))
    } else {
        Ok(value)
    }
}

fn optional_page(page: &CStr, capacity: usize) -> Option<&[u8]> {
    (page.count_bytes() < capacity && public_url(Some(page), false)).then(|| page.to_bytes())
}

fn part(entry: Object, link: Object) -> bool {
    if link.is_true(c"multipart") || entry.is_true(c"multipart") {
        return true;
    }
    [c"part", c"volume", c"partNumber", c"volumeNumber"]
        .into_iter()
        .any(|name| {
            let mut value = link.value(name);
            if value.is_null() {
                value = entry.value(name);
            }
            unsafe {
                let string = json::cJSON_GetStringValue(value);
                (json::cJSON_IsNumber(value) != 0 && (*value).number > 0.0)
                    || (!string.is_null() && *string != 0)
            }
        })
}

fn legacy_opaque(url: &CStr) -> bool {
    (fixture_origin_allowed() && url.to_bytes().starts_with(b"http://127.0.0.1:"))
        || lower_host(url).is_some_and(|host| {
            matches!(
                host.as_slice(),
                b"mediafire.com" | b"pixeldrain.com" | b"gofile.io" | b"mega.nz" | b"gamedrive.org"
            )
        })
}

pub(super) fn hosted_page(url: &CStr) -> bool {
    if fixture_path(url.to_bytes()).is_some_and(|path| path.starts_with(b"/metadata/"))
        || !browser_provider(url.to_bytes()).is_empty()
    {
        return true;
    }
    lower_host(url).is_some_and(|host| {
        host.len() < 254
            && if host == b"archive.org" {
                url.to_bytes().starts_with(b"https://archive.org/details/")
            } else {
                provider_index(&host).is_some()
            }
    })
}

fn matching_pspkg_page(description: &CStr, url: &CStr, capacity: usize) -> bool {
    let source = b"\nSource: ";
    let description = description.to_bytes();
    let Some(index) = description
        .windows(source.len())
        .position(|candidate| candidate == source)
    else {
        return false;
    };
    let rest = &description[index + source.len()..];
    let Some(end) = rest.iter().position(|&byte| byte == b'\n') else {
        return false;
    };
    end != 0
        && end < capacity
        && std::str::from_utf8(&rest[..end])
            .ok()
            .zip(url.to_str().ok())
            .is_some_and(|(game, page)| page_matches(game, page))
}

fn choose_format<'a>(
    entry_format: &'a CStr,
    category: &'a CStr,
    hints: [&CStr; 3],
) -> Result<&'static CStr> {
    if let Some(hint) = hints
        .into_iter()
        .map(|text| label_format(text.to_bytes()))
        .find(|hint| !hint.is_empty())
    {
        return Ok(hint);
    }
    let hint = label_format(first(entry_format, || category).to_bytes());
    if !entry_format.is_empty()
        && hint.is_empty()
        && ![b"Unknown".as_slice(), b"Unknown file type"]
            .iter()
            .any(|expected| entry_format.to_bytes().eq_ignore_ascii_case(expected))
    {
        return Err(FileError::Excluded);
    }
    Ok(hint)
}

fn identity(r: &mut Release, entry: Object, pspkg: Option<&CStr>) -> Result<()> {
    let title = entry.checked(c"title", r.title.len())?;
    let title_id = entry.checked(c"titleId", r.title_id.len())?;
    let synthetic;
    let title_id = if title_id.is_empty()
        && let Some(platform) = pspkg
    {
        let Some(id) = entry.string(c"id").to_bytes().strip_prefix(b"pspkg-") else {
            return Err(FileError::Invalid);
        };
        if id.len() != 12
            || !id
                .iter()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        {
            return Err(FileError::Invalid);
        }
        synthetic = [b"P".as_slice(), &platform.to_bytes()[2..3], id].concat();
        &synthetic
    } else {
        title_id.to_bytes()
    };
    let platform = first(entry.string(c"platform"), || pspkg.unwrap_or(c"")).to_bytes();
    let ps4 = platform.eq_ignore_ascii_case(b"PS4");
    let ps5 = platform.eq_ignore_ascii_case(b"PS5");
    if title.is_empty()
        || !identifier(title_id)
        || (!platform.is_empty() && !ps4 && !ps5)
        || (ps4 && title_id.starts_with(b"PPSA"))
        || (ps5 && title_id.starts_with(b"CUSA"))
    {
        return Err(FileError::Invalid);
    }
    set(&mut r.title, title.to_bytes());
    set(&mut r.title_id, title_id);
    set(
        &mut r.platform,
        if ps4 || (platform.is_empty() && title_id.starts_with(b"CUSA")) {
            b"ps4"
        } else {
            b"ps5"
        },
    );
    Ok(())
}

fn browser_link(
    r: &mut Release,
    entry: Object,
    link: Object,
    name: &CStr,
    url: &CStr,
    hints: [&CStr; 3],
) -> Result<()> {
    if url.count_bytes() >= r.browser_url.len() {
        return Err(FileError::Invalid);
    }
    let [kind, label, format] = hints;
    set(&mut r.browser_url, url.to_bytes());
    r.url.fill(0);
    set(&mut r.remote_filename, name.to_bytes());
    r.remote_filename_synthetic = link.is_true(c"syntheticFilename");
    r.filename.fill(0);
    let archive = first(link.string(c"compression"), || entry.string(c"compression"));
    let archived = [c"7z", c"rar", c"zip"];
    let chosen = if archive.is_empty() {
        archived.into_iter().find(|word| {
            [kind, label]
                .iter()
                .any(|text| token(text.to_bytes(), word.to_bytes()))
        })
    } else {
        archived
            .into_iter()
            .find(|word| archive.to_bytes().eq_ignore_ascii_case(word.to_bytes()))
    };
    if let Some(archive) = chosen {
        set(&mut r.compression, archive.to_bytes());
    }
    r.remote_page = true;
    r.display_size = number_from(link, entry, c"sizeBytes")?;
    set(&mut r.remote_format_hint, format.to_bytes());
    r.remote_compression_hint.copy_from_slice(&r.compression);
    if r.format[0] == 0 {
        set(&mut r.format, b"Unknown");
    }
    Ok(())
}

fn file_link(r: &mut Release, entry: Object, link: Object, name: &CStr) -> Result<()> {
    let file = if !name.is_empty() && link.string(c"filename").is_empty() {
        entry
    } else {
        link
    };
    let mut checksum = file.checked(c"checksum", r.sha256.len())?;
    if checksum.is_empty() {
        checksum = file.checked(c"sha256", r.sha256.len())?;
    }
    set(&mut r.sha256, &checksum.to_bytes().to_ascii_lowercase());
    r.size = file.integer(c"sizeBytes")?.unwrap_or(0);
    r.extracted_size = file.integer(c"extractedBytes")?.unwrap_or(0);
    if r.size == 0 {
        r.display_size = entry.integer(c"sizeBytes")?.unwrap_or(0);
    }
    if let Some(page) = optional_page(entry.string(c"downloadSource"), r.browser_url.len()) {
        set(&mut r.browser_url, page);
    }
    Ok(())
}

pub(super) fn map_link(r: &mut Release, entry: Object, link: Object, source: &CStr) -> Result<()> {
    *r = Release::empty();
    if !entry.valid()
        || !link.valid()
        || !identifier(source.to_bytes())
        || source.count_bytes() >= r.remote_catalog_id.len()
    {
        return Err(FileError::Invalid);
    }
    set(&mut r.remote_catalog_id, source.to_bytes());
    set(&mut r.source, b"remote");
    let provider = link.string(c"name");
    let label = first(link.string(c"label"), || provider);
    let edition = first(link.string(c"edition"), || entry.string(c"edition"));
    let kind = link.string(c"format");
    let format = entry.string(c"format");
    let category = entry.string(c"category");
    if part(entry, link)
        || [label, edition, provider]
            .iter()
            .any(|field| multipart_number(field.to_bytes()).is_some())
    {
        return Err(FileError::Multipart);
    }
    let unsupported = [
        label,
        kind,
        edition,
        format,
        category,
        provider,
        link.string(c"compression"),
        link.string(c"assetCompression"),
        entry.string(c"compression"),
        entry.string(c"assetCompression"),
    ];
    if unsupported
        .iter()
        .any(|field| unsupported_label(field.to_bytes()))
    {
        return Err(FileError::Excluded);
    }
    let hint = choose_format(format, category, [kind, label, edition])?;
    set(&mut r.format, hint.to_bytes());
    if label.count_bytes() < r.remote_label.len() && valid_text(label.to_bytes()) {
        set(&mut r.remote_label, label.to_bytes());
    }
    if valid_text(edition.to_bytes()) {
        set(&mut r.remote_edition, edition.to_bytes());
    }
    let version = text_from(&link, &entry, c"version", r.remote_version.len())?;
    let region = text_from(&link, &entry, c"region", r.remote_region.len())?;
    set(&mut r.remote_version, version.to_bytes());
    set(&mut r.remote_region, region.to_bytes());
    let source_page = first(link.string(c"sourcePage"), || {
        entry.string(c"downloadSource")
    });
    if !source_page.to_bytes().contains(&b'?')
        && let Some(page) = optional_page(source_page, r.remote_source_page.len())
    {
        set(&mut r.remote_source_page, page);
    }
    let name = text_from(&link, &entry, c"filename", r.filename.len())?;
    if !name.is_empty() && !valid_filename(name) {
        return Err(FileError::Invalid);
    }
    let pspkg = pspkg_platform(source);
    identity(r, entry, pspkg)?;
    if unsupported_label(name.to_bytes()) {
        return Err(FileError::Excluded);
    }
    if multipart_number(name.to_bytes()).is_some() {
        return Err(FileError::Multipart);
    }
    let raw_url = link.string(c"url");
    if raw_url.to_bytes().contains(&b'#') {
        return Err(FileError::Excluded);
    }
    let url = normalize(raw_url, r.url.len())
        .and_then(|url| CString::new(url).ok())
        .ok_or(FileError::Invalid)?;
    let path = filename(&url, r.filename.len()).and_then(|name| CString::new(name).ok());
    if let Some(path) = &path {
        if unsupported_label(path.to_bytes()) {
            return Err(FileError::Excluded);
        }
        if multipart_number(path.to_bytes()).is_some() {
            return Err(FileError::Multipart);
        }
    }
    if url.as_c_str() == c"https://datanodes.to/download" {
        return Err(FileError::Excluded);
    }
    set(&mut r.url, url.to_bytes());
    let provider = browser_provider(url.to_bytes());
    let gated = pspkg.is_some() && provider == c"pspkg";
    if gated && !matching_pspkg_page(entry.string(c"description"), &url, r.browser_url.len()) {
        return Err(FileError::Invalid);
    }
    let explicit = link.is_true(c"page");
    let result = set_file_format(
        r,
        first(name, || path.as_deref().unwrap_or(c"")),
        true,
        None,
        false,
    );
    let hosted =
        gated || !provider.is_empty() || ((explicit || path.is_none()) && hosted_page(&url));
    if (!hosted && explicit) || (!gated && provider == c"pspkg") {
        return Err(FileError::Invalid);
    }
    match result {
        Err(FileError::Invalid) if hosted || legacy_opaque(&url) => {
            browser_link(r, entry, link, name, &url, [kind, label, hint])?
        }
        Err(error) => return Err(error),
        Ok(()) if hosted => browser_link(r, entry, link, name, &url, [kind, label, hint])?,
        Ok(()) => file_link(r, entry, link, name)?,
    }
    if let Some(size) = link.integer(c"sizeEstimateBytes")? {
        r.display_size = size;
    }
    if r.remote_page || r.compression[0] != 0 {
        let password = link.checked(c"archivePassword", r.archive_password.len())?;
        set(&mut r.archive_password, password.to_bytes());
    }
    if r.display_size == 0 && text(&r.browser_url) == c"https://buzzheavier.com/srowhmpdsdnb" {
        r.display_size = 118_400_000_000;
    }
    if !validate_release(r) {
        return Err(FileError::Invalid);
    }
    identify_community(r);
    Ok(())
}
