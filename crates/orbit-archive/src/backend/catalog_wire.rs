use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr;

use super::json::{self, Json};
use crate::catalog_wire::{self as protocol, Header, Value};

const PARTS: usize = protocol::PART_NAMES.len();

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Wire {
    data: *const u8,
    size: usize,
}

impl Wire {
    pub(super) unsafe fn slice<'a>(self) -> &'a [u8] {
        if self.size == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.data, self.size) }
        }
    }

    pub(super) fn from_slice(value: &[u8]) -> Self {
        Self {
            data: value.as_ptr(),
            size: value.len(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct FileSpec {
    size: usize,
    hash: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Manifest {
    pub(super) revision: u32,
    probe_count: u32,
    source_hash: [u8; 65],
    pub(super) rows: [usize; PARTS],
    pub(super) links: [usize; 2],
    pub(super) pspkg_indexes: usize,
    files: [FileSpec; PARTS],
}

impl Manifest {
    pub(super) fn lengths(&self) -> [usize; PARTS] {
        self.files.map(|file| file.size)
    }
}

struct Object(*mut Json);
impl Drop for Object {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

unsafe extern "C" {
    fn cJSON_ParseWithLengthOpts(
        data: *const c_char,
        len: usize,
        end: *mut *const c_char,
        require_nul: c_int,
    ) -> *mut Json;
}

fn decode_hash(value: &CStr) -> Option<[u8; 32]> {
    let bytes: &[u8; 64] = value.to_bytes().try_into().ok()?;
    let mut hash = [0; 32];
    let digit = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    for (pair, out) in bytes.as_chunks::<2>().0.iter().zip(&mut hash) {
        *out = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(hash)
}

unsafe fn member(object: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()) }
}

unsafe fn number(object: *const Json, key: &CStr, max: usize) -> Option<usize> {
    let item = unsafe { member(object, key) };
    if unsafe { json::cJSON_IsNumber(item) } == 0 {
        return None;
    }
    let value = unsafe { (*item).number };
    ((0.0..=max as f64).contains(&value) && value.trunc() == value).then_some(value as usize)
}

pub(super) fn read_manifest(raw: &[u8]) -> Option<Manifest> {
    if raw.is_empty() || raw.len() > protocol::MANIFEST_LIMIT {
        return None;
    }
    let source = CString::new(raw).ok()?;
    let mut end = ptr::null();
    let object =
        Object(unsafe { cJSON_ParseWithLengthOpts(source.as_ptr(), raw.len() + 1, &mut end, 1) });
    if end != unsafe { source.as_ptr().add(raw.len()) }
        || unsafe { json::cJSON_IsObject(object.0) } == 0
    {
        return None;
    }
    // cJSON is kept at the ABI so numeric and duplicate-key handling matches saved manifests.
    let files = unsafe { member(object.0, c"files") };
    let counts = unsafe { member(object.0, c"counts") };
    if unsafe { json::cJSON_IsObject(files) } == 0
        || unsafe { json::cJSON_IsObject(counts) } == 0
        || unsafe { number(object.0, c"schemaVersion", 1) } != Some(1)
    {
        return None;
    }
    let revision = unsafe { number(object.0, c"packagedAtUnixSeconds", u32::MAX as usize) }? as u32;
    if revision == 0 {
        return None;
    }
    let probe_count = unsafe { number(object.0, c"probeRecords", protocol::LINK_LIMIT) }? as u32;
    let source = unsafe { json::text(object.0, c"sourceManifestSha256") };
    decode_hash(source)?;
    let source_hash = source.to_bytes_with_nul().try_into().ok()?;
    let mut specs = std::array::from_fn(|_| FileSpec::default());
    let mut rows = [0; PARTS];
    for i in 0..PARTS {
        let part = CString::new(protocol::PART_NAMES[i]).ok()?;
        let field = CString::new(protocol::ROW_NAMES[i]).ok()?;
        let spec = unsafe { member(files, &part) };
        if unsafe { json::cJSON_IsObject(spec) } == 0 {
            return None;
        }
        let size = unsafe { number(spec, c"bytes", protocol::COMPRESSED_LIMIT) }?;
        if size == 0 {
            return None;
        }
        let hash = decode_hash(unsafe { json::text(spec, c"sha256") })?;
        specs[i] = FileSpec { size, hash };
        rows[i] = unsafe { number(counts, &field, protocol::ROW_LIMITS[i]) }?;
    }
    let links = [
        unsafe { number(counts, c"releaseLinks", protocol::LINK_LIMIT) }?,
        unsafe { number(counts, c"addonLinks", protocol::LINK_LIMIT) }?,
    ];
    if rows[0] == 0 || links[0] + links[1] > protocol::LINK_LIMIT {
        return None;
    }
    let pspkg_indexes =
        unsafe { number(counts, c"playStationPackageIndexes", protocol::INDEX_LIMIT) }?;
    Some(Manifest {
        revision,
        probe_count,
        source_hash,
        rows,
        links,
        pspkg_indexes,
        files: specs,
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_manifest(raw: Wire, output: *mut Manifest) -> bool {
    let Some(manifest) = read_manifest(unsafe { raw.slice() }) else {
        return false;
    };
    unsafe { output.write(manifest) };
    true
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_catalog_digests(
    files: *const [Wire; PARTS + 1],
    manifest: *const Manifest,
) -> bool {
    let (files, manifest) = unsafe { (&*files, &*manifest) };
    files[1..].iter().zip(&manifest.files).all(|(file, spec)| {
        file.size == spec.size && protocol::digest(unsafe { file.slice() }) == spec.hash
    })
}

pub(super) unsafe fn open_part(
    compressed: Wire,
    part: usize,
    manifest: &Manifest,
    message: *mut *mut u8,
    mut callback: impl FnMut(Wire) -> bool,
) -> bool {
    let compressed = unsafe { compressed.slice() };
    let Ok(size) = protocol::inflated_size(compressed, protocol::PART_LIMITS[part]) else {
        return false;
    };
    let buffer = unsafe { libc::calloc(size, 1).cast::<u8>() };
    if buffer.is_null() {
        return false;
    }
    // The archive owns the buffer even if a row fails. Options borrow
    // strings from it until the entire catalogue snapshot is freed.
    unsafe { message.write(buffer) };
    let output = unsafe { std::slice::from_raw_parts_mut(buffer, size) };
    if protocol::inflate(compressed, output).is_err() {
        return false;
    }
    let Ok(source_hash) = std::str::from_utf8(&manifest.source_hash[..64]) else {
        return false;
    };
    let header = Header {
        revision: manifest.revision,
        probes: manifest.probe_count,
        source_hash,
    };
    protocol::visit_package(output, &header, manifest.rows[part], |row| {
        callback(Wire::from_slice(row))
    })
    .is_ok()
}

pub(super) struct Link {
    pub(super) url: [u8; 2048],
    pub(super) filename: [u8; 160],
    pub(super) version: [u8; 32],
    pub(super) extension: [u8; 16],
    pub(super) title_id: [u8; 10],
    pub(super) size: u64,
    pub(super) estimate: bool,
}

fn read_text(value: Value<'_>, output: &mut [u8]) -> Option<()> {
    let Value::Bytes(bytes) = value else {
        return None;
    };
    if bytes.len() >= output.len() || protocol::text(bytes).is_err() {
        return None;
    }
    output[..bytes.len()].copy_from_slice(bytes);
    output[bytes.len()] = 0;
    Some(())
}

unsafe fn add_number(target: *mut Json, name: &CStr, value: f64) -> bool {
    unsafe {
        member(target, name).is_null()
            && !json::cJSON_AddNumberToObject(target, name.as_ptr(), value).is_null()
    }
}

struct LinkProjection {
    entry: *mut Json,
    sources: *mut Json,
    names: *mut Json,
    versions: *mut Json,
}

impl LinkProjection {
    fn new(entry: *mut Json) -> Option<Self> {
        let array = |name: &CStr| unsafe { json::cJSON_AddArrayToObject(entry, name.as_ptr()) };
        let (sources, names, versions) = (
            array(c"catalogueSources"),
            array(c"alternateFileNames"),
            array(c"alternateGameVersions"),
        );
        if sources.is_null() || names.is_null() || versions.is_null() {
            return None;
        }
        Some(Self {
            entry,
            sources,
            names,
            versions,
        })
    }

    fn add_text(&self, field: u32, data: &[u8]) -> Option<()> {
        let (target, key) = match field {
            2 => (self.entry, Some(c"fileName")),
            4 => (self.entry, Some(c"gameVersion")),
            5 => (self.entry, Some(c"fileExtension")),
            6 => (self.sources, None),
            7 => (self.entry, Some(c"metadataStatus")),
            9 => (self.entry, Some(c"metadataEvidence")),
            10 => (self.names, None),
            11 => (self.versions, None),
            _ => return None,
        };
        unsafe { project_text(target, key, Value::Bytes(data)) }
    }
}

fn link_metadata(mut wire: &[u8], link: &mut Link, entry: Option<LinkProjection>) -> Option<()> {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    while !wire.is_empty() {
        let (field, value) = protocol::field(&mut wire).ok()?;
        match field {
            1 => read_text(value, &mut link.url)?,
            2 => read_text(value, &mut link.filename)?,
            4 => read_text(value, &mut link.version)?,
            5 => read_text(value, &mut link.extension)?,
            13 => read_text(value, &mut link.title_id)?,
            3 | 8 | 12 => {
                let Value::Varint(value) = value else {
                    return None;
                };
                if value > if field == 12 { 1 } else { MAX_SAFE_INTEGER } {
                    return None;
                }
                if field == 3 {
                    link.size = value;
                } else if field == 12 {
                    link.estimate = value != 0;
                } else if let Some(entry) = &entry
                    && !unsafe { add_number(entry.entry, c"probedAt", value as f64) }
                {
                    return None;
                }
            }
            _ => (),
        }
        if matches!(field, 2 | 4..=7 | 9..=11) {
            let Value::Bytes(value) = value else {
                return None;
            };
            if value.len() > 32768 {
                return None;
            }
            if let Some(entry) = &entry {
                entry.add_text(field, value)?;
            }
        }
    }
    if link.url[0] == 0 {
        return None;
    }
    if let Some(entry) = entry
        && link.size != 0
        && !unsafe {
            add_number(entry.entry, c"cataloguedSizeBytes", link.size as f64)
                && !json::cJSON_AddBoolToObject(
                    entry.entry,
                    c"fileSizeIsEstimate".as_ptr(),
                    c_int::from(link.estimate),
                )
                .is_null()
        }
    {
        return None;
    }
    Some(())
}

pub(super) unsafe fn read_link(wire: Wire, entry: *mut Json) -> Option<Link> {
    let projection = if entry.is_null() {
        None
    } else {
        Some(LinkProjection::new(entry)?)
    };
    let mut link = Link {
        url: [0; 2048],
        filename: [0; 160],
        version: [0; 32],
        extension: [0; 16],
        title_id: [0; 10],
        size: 0,
        estimate: false,
    };
    link_metadata(unsafe { wire.slice() }, &mut link, projection)?;
    Some(link)
}

unsafe extern "C" {
    fn remote_https_url(url: *const c_char) -> bool;
}

unsafe fn project_text(target: *mut Json, key: Option<&CStr>, value: Value<'_>) -> Option<()> {
    let Value::Bytes(bytes) = value else {
        return None;
    };
    if bytes.len() > 32768 {
        return None;
    }
    let text = CString::new(protocol::text(bytes).ok()?).ok()?;
    if let Some(key) = key {
        return unsafe {
            (member(target, key).is_null()
                && !json::cJSON_AddStringToObject(target, key.as_ptr(), text.as_ptr()).is_null())
            .then_some(())
        };
    }
    let text = unsafe { json::cJSON_CreateString(text.as_ptr()) };
    if text.is_null() || unsafe { json::cJSON_AddItemToArray(target, text) } == 0 {
        unsafe { json::cJSON_Delete(text) };
        return None;
    }
    Some(())
}

unsafe fn valid_asset(item: *mut Json) -> bool {
    let url = unsafe { json::cJSON_GetStringValue(item) };
    if url.is_null() {
        return true;
    }
    let url = unsafe { CStr::from_ptr(url) };
    if url.is_empty() {
        return true;
    }
    let content = url.to_bytes();
    let space_count = content.iter().filter(|&&byte| byte == b' ').count();
    if content.len() + 2 * space_count >= 2048 {
        return false;
    }
    if space_count == 0 {
        return unsafe { remote_https_url(url.as_ptr()) };
    }
    let mut encoded = Vec::with_capacity(content.len() + 2 * space_count + 1);
    for &byte in content {
        if byte == b' ' {
            encoded.extend_from_slice(b"%20");
        } else {
            encoded.push(byte);
        }
    }
    encoded.push(0);
    let encoded = CStr::from_bytes_with_nul(&encoded).expect("encoded URL from CStr");
    unsafe {
        remote_https_url(encoded.as_ptr())
            && !json::cJSON_SetValuestring(item, encoded.as_ptr()).is_null()
    }
}

unsafe fn project_index(mut wire: &[u8], array: *mut Json) -> Option<u32> {
    let index = unsafe { json::cJSON_CreateObject() };
    if index.is_null() || unsafe { json::cJSON_AddItemToArray(array, index) } == 0 {
        unsafe { json::cJSON_Delete(index) };
        return None;
    }
    while !wire.is_empty() {
        let (field, value) = protocol::field(&mut wire).ok()?;
        let key = match field {
            1 => c"indexId",
            2 => c"platform",
            3 => c"catalogueTitle",
            4 => c"pageUrl",
            5 => {
                let Value::Varint(confidence @ 0..=4) = value else {
                    return None;
                };
                if !unsafe { add_number(index, c"confidence", confidence as f64) } {
                    return None;
                }
                continue;
            }
            _ => continue,
        };
        unsafe { project_text(index, Some(key), value) }?;
    }
    let platform = unsafe { json::text(index, c"platform") }.to_str().ok()?;
    let platform_flag = match platform {
        "ps4" => 1 << 1,
        "ps5" => 1 << 2,
        _ => return None,
    };
    let game = unsafe { json::text(index, c"pageUrl") }.to_str().ok()?;
    let download = crate::pspkg::download_page(game)?;
    let page = crate::pspkg::page_identity(&download)?;
    let id = unsafe { json::text(index, c"indexId") };
    (page.platform == platform && page.game_id.as_bytes() == id.to_bytes()).then_some(platform_flag)
}

fn game_flags(
    mut wire: &[u8],
    game: *mut Json,
    index_count: &mut usize,
    max_indexes: usize,
    title_capacity: usize,
) -> Option<u32> {
    let add_array = |name: &CStr| unsafe { json::cJSON_AddArrayToObject(game, name.as_ptr()) };
    let indices = add_array(c"packageIndexes");
    let ids = add_array(c"titleIds");
    let previews = add_array(c"previewUrls");
    let regions = add_array(c"releaseRegions");
    let countries = add_array(c"playStationStoreCountries");
    if [indices, ids, previews, regions, countries]
        .iter()
        .any(|value| value.is_null())
    {
        return None;
    }
    let mut flags = 0;
    let mut indexes = 0;
    let mut titles = 0;
    let mut preview_count = 0;
    let mut region_count = 0;
    let mut country_count = 0;
    while !wire.is_empty() {
        let (field, value) = protocol::field(&mut wire).ok()?;
        match field {
            4 => {
                let Value::Varint(score @ 0..=100) = value else {
                    return None;
                };
                if !unsafe { add_number(game, c"metacriticScore", score as f64) } {
                    return None;
                }
            }
            5..=7 => {
                let Value::Fixed32(bytes) = value else {
                    return None;
                };
                let hours = f32::from_le_bytes(bytes.try_into().ok()?);
                let key = [
                    c"mainStoryHours",
                    c"mainPlusExtrasHours",
                    c"completionistHours",
                ][(field - 5) as usize];
                if !(0.0..=10000.0).contains(&hours)
                    || !unsafe { add_number(game, key, f64::from(hours)) }
                {
                    return None;
                }
            }
            8 => {
                let Value::Bytes(row) = value else {
                    return None;
                };
                if *index_count >= max_indexes || indexes >= 64 {
                    return None;
                }
                flags |= unsafe { project_index(row, indices) }?;
                *index_count += 1;
                indexes += 1;
            }
            9 => {
                let Value::Bytes(title) = value else {
                    return None;
                };
                if titles >= 64 {
                    return None;
                }
                titles += 1;
                if let Some(platform) = super::catalog_index::title_platform(title) {
                    flags |= 1 << platform;
                    unsafe { project_text(ids, None, value) }?;
                } else {
                    // Some releases include additional four-letter product codes.
                    // Count these against the limit but never infer an owner or platform.
                    let prefix = crate::title_id::Platform::title_prefix(title)?;
                    if !prefix.iter().all(u8::is_ascii_uppercase) {
                        return None;
                    }
                }
            }
            11 => {
                if preview_count >= 64 {
                    return None;
                }
                unsafe { project_text(previews, None, value) }?;
                preview_count += 1;
            }
            16 => {
                let Value::Bytes(color) = value else {
                    return None;
                };
                if color.len() != 7
                    || color[0] != b'#'
                    || !color[1..].iter().all(u8::is_ascii_hexdigit)
                {
                    return None;
                }
                unsafe { project_text(game, Some(c"themeColor"), value) }?;
            }
            21 => {
                let Value::Fixed32(bytes) = value else {
                    return None;
                };
                let rating = f32::from_le_bytes(bytes.try_into().ok()?);
                if !(0.0..=5.0).contains(&rating)
                    || !unsafe { add_number(game, c"playStationRating", f64::from(rating)) }
                {
                    return None;
                }
            }
            22 => {
                let Value::Varint(count @ 1..=4294967295) = value else {
                    return None;
                };
                if !unsafe { add_number(game, c"playStationRatingCount", count as f64) } {
                    return None;
                }
            }
            27 => {
                let Value::Bytes(region) = value else {
                    return None;
                };
                if region_count >= 7
                    || !matches!(
                        region,
                        b"USA" | b"EUR" | b"JPN" | b"ASIA" | b"KOR" | b"CHN" | b"WORLD"
                    )
                {
                    return None;
                }
                unsafe { project_text(regions, None, value) }?;
                region_count += 1;
            }
            28 => {
                let Value::Bytes(country) = value else {
                    return None;
                };
                if country_count >= 64
                    || country.len() != 2
                    || !country.iter().all(u8::is_ascii_uppercase)
                {
                    return None;
                }
                unsafe { project_text(countries, None, value) }?;
                country_count += 1;
            }
            _ => {
                let key = match field {
                    1 => c"id",
                    2 => c"title",
                    3 => c"releaseDate",
                    10 => c"iconUrl",
                    12 => c"iconFallbackUrl",
                    13 => c"metacriticCheckedAt",
                    14 => c"completionHoursCheckedAt",
                    15 => c"textLogo",
                    17 => c"keyArt",
                    18 => c"backgroundUrl",
                    19 => c"developerName",
                    20 => c"maturityLabel",
                    24 => c"metacriticPlatform",
                    25 => c"metacriticUrl",
                    26 => c"howLongToBeatUrl",
                    _ => continue,
                };
                unsafe { project_text(game, Some(key), value) }?;
            }
        }
    }
    let title = unsafe { json::text(game, c"title") };
    let id = unsafe { json::text(game, c"id") }.to_bytes();
    if title.is_empty() || title.to_bytes().len() >= title_capacity || !valid_identifier(id) {
        return None;
    }
    let mut image = unsafe { (*previews).child.cast_mut() };
    while let Some(item) = unsafe { image.as_ref() } {
        if !unsafe { valid_asset(image) } {
            return None;
        }
        image = item.next.cast_mut();
    }
    for key in [
        c"iconUrl",
        c"iconFallbackUrl",
        c"iconAlternateUrl",
        c"textLogo",
        c"keyArt",
        c"backgroundUrl",
    ] {
        if !unsafe { valid_asset(member(game, key).cast_mut()) } {
            return None;
        }
    }
    Some(flags)
}

pub(super) unsafe fn read_game(
    wire: Wire,
    game: *mut Json,
    index_count: &mut usize,
    max_indexes: usize,
    title_capacity: usize,
) -> Option<u32> {
    if game.is_null() {
        return None;
    }
    game_flags(
        unsafe { wire.slice() },
        game,
        index_count,
        max_indexes,
        title_capacity,
    )
}

const GAME_ID_CAPACITY: usize = 96;
pub(super) fn valid_identifier(id: &[u8]) -> bool {
    !id.is_empty()
        && id.len() < GAME_ID_CAPACITY
        && id
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_identifier(id: *const c_char) -> bool {
    valid_identifier(unsafe { CStr::from_ptr(id) }.to_bytes())
}

pub(super) struct Group {
    pub(super) id: [u8; GAME_ID_CAPACITY],
    pub(super) owner: [u8; GAME_ID_CAPACITY],
    pub(super) title: [u8; 128],
    pub(super) kind: u32,
    pub(super) platform: u32,
    pub(super) types: u32,
}

fn string_buffer(buffer: &[u8]) -> &[u8] {
    let end = buffer
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(buffer.len());
    &buffer[..end]
}

fn key(mut wire: &[u8], group: &mut Group) -> Option<()> {
    let mut platform = [0; 8];
    while !wire.is_empty() {
        let (field, value) = protocol::field(&mut wire).ok()?;
        match field {
            1 => {
                let Value::Varint(kind @ 1..=2) = value else {
                    return None;
                };
                group.kind = kind as u32;
            }
            2 => read_text(value, &mut group.id)?,
            3 => read_text(value, &mut platform)?,
            _ => (),
        }
    }
    group.platform = match string_buffer(&platform) {
        b"" => 0,
        b"ps4" => 1,
        b"ps5" => 2,
        _ => return None,
    };
    (group.kind != 0 && valid_identifier(string_buffer(&group.id))).then_some(())
}

fn addon_types(value: Value<'_>, types: &mut u32) -> Option<()> {
    let mut add = |id| {
        if id > 5 {
            return None;
        }
        *types |= 1u32 << id;
        Some(())
    };
    match value {
        Value::Varint(id) => add(id),
        Value::Bytes(mut wire) => {
            while !wire.is_empty() {
                add(protocol::varint(&mut wire).ok()?)?;
            }
            Some(())
        }
        _ => None,
    }
}

pub(super) fn group_metadata(mut wire: &[u8], addon: bool) -> Option<Group> {
    let mut group = Group {
        id: [0; GAME_ID_CAPACITY],
        owner: [0; GAME_ID_CAPACITY],
        title: [0; 128],
        kind: 0,
        platform: 0,
        types: 0,
    };
    while !wire.is_empty() {
        let (field, value) = protocol::field(&mut wire).ok()?;
        match field {
            1 => {
                let Value::Bytes(value) = value else {
                    return None;
                };
                if group.kind != 0 {
                    return None;
                }
                key(value, &mut group)?;
            }
            2 => read_text(value, &mut group.owner)?,
            3 if addon => read_text(value, &mut group.title)?,
            4 if addon => addon_types(value, &mut group.types)?,
            _ => (),
        }
    }
    if group.kind == 0
        || (addon && (!valid_identifier(string_buffer(&group.owner)) || group.title[0] == 0))
    {
        return None;
    }
    Some(group)
}

pub(super) unsafe fn visit_links(
    wire: Wire,
    addon: bool,
    mut callback: impl FnMut(Wire) -> bool,
) -> bool {
    let link_field = if addon { 5 } else { 3 };
    let mut wire = unsafe { wire.slice() };
    while !wire.is_empty() {
        let Ok((field, value)) = protocol::field(&mut wire) else {
            return false;
        };
        if field == link_field
            && !matches!(value, Value::Bytes(value) if callback(Wire::from_slice(value)))
        {
            return false;
        }
    }
    true
}

pub(super) fn franchise(
    mut wire: &[u8],
    mut project: impl FnMut(&CStr, &CStr) -> bool,
) -> Option<()> {
    let mut name = [0; 256];
    let mut fields = wire;
    while !fields.is_empty() {
        let (field, value) = protocol::field(&mut fields).ok()?;
        if field == 1 {
            read_text(value, &mut name)?;
        }
    }
    let name = CStr::from_bytes_until_nul(&name).ok()?;
    if name.is_empty() {
        return None;
    }
    while !wire.is_empty() {
        let (field, value) = protocol::field(&mut wire).ok()?;
        if field == 2 {
            let Value::Bytes(value) = value else {
                return None;
            };
            if value.len() > 32768 {
                return None;
            }
            let title = CString::new(protocol::text(value).ok()?).ok()?;
            if !project(name, &title) {
                return None;
            }
        }
    }
    Some(())
}
