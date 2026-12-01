use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr::{self, NonNull};

use sha2::{Digest, Sha256};

use super::{
    extract::copy_text,
    json::{self, Json},
    remote_release::hex,
    state_lock::OrbitLock,
};

pub(super) const LIBRARY_GAMES: usize = 4096;
const SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

unsafe extern "C" {
    fn orbit_catalog_view_curated_locked() -> *const Json;
    fn catalog_archive_game_for_title_locked(title: *const c_char) -> *const Json;
    fn cJSON_CreateBool(flag: c_int) -> *mut Json;
    fn cJSON_CreateNull() -> *mut Json;
    fn cJSON_AddNullToObject(object: *mut Json, key: *const c_char) -> *mut Json;
}

#[derive(Clone, Copy)]
pub(super) struct Row(pub(super) *const Json);

impl Row {
    pub(super) fn member(self, key: &CStr) -> Self {
        Self(unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()) })
    }

    pub(super) fn text(&self, key: &CStr) -> &CStr {
        unsafe { json::text(self.0, key) }
    }

    fn string(&self) -> Option<&CStr> {
        let value = unsafe { json::cJSON_GetStringValue(self.0) };
        (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
    }

    pub(super) fn flag(self, key: &CStr) -> Option<bool> {
        let field = self.member(key).0;
        if unsafe { json::cJSON_IsTrue(field) } != 0 {
            Some(true)
        } else if unsafe { json::cJSON_IsFalse(field) } != 0 {
            Some(false)
        } else {
            None
        }
    }

    pub(super) fn number(self) -> Option<f64> {
        if unsafe { json::cJSON_IsNumber(self.0) } == 0 {
            return None;
        }
        Some(unsafe { (*self.0).number })
    }

    pub(super) fn integer(self, key: &CStr) -> Option<f64> {
        let value = self.member(key).number()?;
        ((0.0..=SAFE_INTEGER).contains(&value) && value.trunc() == value).then_some(value)
    }

    pub(super) fn rows(self) -> impl Iterator<Item = Self> {
        unsafe { json::children(self.0) }.map(Self)
    }

    pub(super) fn has(self, value: &CStr) -> bool {
        self.rows().any(|item| item.string() == Some(value))
    }

    fn array_count(self) -> Option<usize> {
        (unsafe { json::cJSON_IsArray(self.0) } != 0)
            .then(|| unsafe { json::cJSON_GetArraySize(self.0) } as usize)
    }

    pub(super) fn text_field(self, key: &CStr, limit: usize) -> bool {
        self.member(key).string().is_some_and(|value| {
            let bytes = value.to_bytes();
            bytes.len() <= limit && bytes.iter().all(|&byte| byte >= 32 && byte != 127)
        })
    }

    pub(super) fn duplicate(self) -> Option<Owned> {
        Owned::new(unsafe { json::cJSON_Duplicate(self.0, 1) })
    }
}

pub(super) struct Owned(NonNull<Json>);

impl Owned {
    pub(super) fn new(raw: *mut Json) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    pub(super) fn object() -> Option<Self> {
        Self::new(unsafe { json::cJSON_CreateObject() })
    }

    pub(super) fn array() -> Option<Self> {
        Self::new(unsafe { json::cJSON_CreateArray() })
    }

    pub(super) fn null() -> Option<Self> {
        Self::new(unsafe { cJSON_CreateNull() })
    }

    pub(super) fn ptr(&self) -> *mut Json {
        self.0.as_ptr()
    }

    pub(super) fn row(&self) -> Row {
        Row(self.ptr())
    }

    pub(super) fn into_raw(self) -> *mut Json {
        let raw = self.ptr();
        std::mem::forget(self);
        raw
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.ptr()) };
    }
}

pub(super) fn add(object: *mut Json, key: &CStr, value: Owned) -> Option<()> {
    if unsafe { json::cJSON_AddItemToObject(object, key.as_ptr(), value.ptr()) } == 0 {
        return None;
    }
    value.into_raw();
    Some(())
}

pub(super) fn push(array: *mut Json, item: Owned) -> Option<()> {
    if unsafe { json::cJSON_AddItemToArray(array, item.ptr()) } == 0 {
        return None;
    }
    item.into_raw();
    Some(())
}

pub(super) fn flag(object: *mut Json, key: &CStr, value: bool) {
    unsafe { json::cJSON_AddBoolToObject(object, key.as_ptr(), c_int::from(value)) };
}

pub(super) fn number(object: *mut Json, key: &CStr, value: f64) {
    unsafe { json::cJSON_AddNumberToObject(object, key.as_ptr(), value) };
}

pub(super) fn add_text(object: *mut Json, fields: &[(&CStr, &CStr)]) {
    for &(key, value) in fields {
        unsafe { json::add_text(object, key, value) };
    }
}

pub(super) fn success(row: Row) -> bool {
    (unsafe { json::cJSON_IsObject(row.0) }) != 0 && row.member(c"status").number() == Some(0.0)
}

pub(super) fn valid_title_id(id: &[u8]) -> bool {
    id.len() == 9
        && id[..4].iter().all(u8::is_ascii_uppercase)
        && id[4..].iter().all(u8::is_ascii_digit)
}

pub(super) unsafe fn current_title_id<'a>(id: *const c_char) -> Option<&'a CStr> {
    if id.is_null() {
        return None;
    }
    let id = unsafe { CStr::from_ptr(id) };
    valid_title_id(id.to_bytes()).then_some(id)
}

fn valid_path(path: &[u8]) -> bool {
    (2..4096).contains(&path.len())
        && path.starts_with(b"/")
        && !path.windows(2).any(|pair| pair == b"//")
        && !path
            .split(|&byte| byte == b'/')
            .any(|part| matches!(part, b"." | b".."))
}

fn visible_drive(path: &[u8]) -> bool {
    path == b"/user"
        || [b"/mnt/usb".as_slice(), b"/mnt/ext"]
            .into_iter()
            .any(|prefix| {
                path.strip_prefix(prefix)
                    .is_some_and(|rest| rest.len() == 1 && rest[0].is_ascii_digit())
            })
}

fn game_format(game: Row) -> &'static CStr {
    match (
        game.text(c"source_type").to_bytes(),
        game.text(c"image_type").to_bytes(),
    ) {
        (b"pkg", _) => c"PKG",
        (b"folder", _) => c"Folder",
        (_, b"exfatfs") => c"exFAT",
        (_, b"pfsc") => c"FFPFSC",
        (_, b"pfs") => c"FFPFS",
        (_, b"ufs") => c"FFPKG",
        _ => c"Image",
    }
}

pub(super) fn identity(a: &CStr, b: &CStr, c: &CStr) -> CString {
    let mut parts = [a.to_bytes(), b"\n", b.to_bytes(), b"\n", c.to_bytes()].concat();
    parts.truncate(12_299);
    let mut encoded = Vec::with_capacity(64);
    hex(Sha256::digest(parts), &mut encoded);
    CString::new(encoded).expect("hex string has no NUL")
}

pub(super) fn location(path: &[u8]) -> CString {
    if path.starts_with(b"/mnt/ext1/") {
        return c"M.2 SSD".to_owned();
    }
    for (prefix, label) in [
        (b"/mnt/usb".as_slice(), c"USB"),
        (b"/mnt/ext", /* i18n */ c"Extended storage"),
    ] {
        if let Some([drive, b'/', ..]) = path.strip_prefix(prefix)
            && drive.is_ascii_digit()
        {
            return CString::new([label.to_bytes(), b" ", std::slice::from_ref(drive)].concat())
                .expect("drive name has no NUL");
        }
    }
    if path.starts_with(b"/data/") || path.starts_with(b"/user/") {
        (/* i18n */c"Console storage").to_owned()
    } else if path.starts_with(b"/mnt/shadowmnt/") {
        c"ShadowMount".to_owned()
    } else {
        (/* i18n */c"Other location").to_owned()
    }
}

fn inventory_fields(game: Row) -> Result<(), &'static str> {
    if unsafe { json::cJSON_IsObject(game.0) } == 0
        || !valid_title_id(game.text(c"title_id").to_bytes())
    {
        return Err("title ID");
    }
    for (key, label, limit) in [
        (c"title_name", "title_name", 512),
        (c"path", "path", 4096),
        (c"runtime_path", "runtime_path", 4096),
        (c"image_type", "image_type", 32),
    ] {
        if !game.text_field(key, limit) {
            return Err(label);
        }
    }
    for (key, label) in [(c"path", "source path"), (c"runtime_path", "runtime path")] {
        let path = game.text(key).to_bytes();
        if !path.is_empty() && !path.starts_with(b"/") {
            return Err(label);
        }
    }
    if !matches!(
        game.text(c"platform").to_bytes(),
        b"ps5" | b"ps4" | b"unknown"
    ) {
        return Err("platform");
    }
    if !matches!(
        game.text(c"source_type").to_bytes(),
        b"folder" | b"image" | b"pkg"
    ) {
        return Err("source type");
    }
    for (key, label) in [
        (c"installed", "installed"),
        (c"mounted", "mounted"),
        (c"source_available", "source_available"),
    ] {
        if game.flag(key).is_none() {
            return Err(label);
        }
    }
    Ok(())
}

fn route(prefix: &[u8], id: &CStr, suffix: &[u8]) -> CString {
    CString::new([prefix, id.to_bytes(), suffix].concat()).expect("artwork route has no NUL")
}

fn library_icon(item: *mut Json, game: Row, id: &CStr) {
    let expected = route(b"/api/v1/games/icon?title_id=", id, b"");
    let url = game.text(c"icon_url");
    let matching = url
        .to_bytes()
        .strip_prefix(expected.to_bytes())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"&"));
    if !matching || !game.text_field(c"icon_url", 512) {
        return;
    }
    let revision = identity(url, c"", c"");
    let suffix = [b"/icon?v=".as_slice(), &revision.to_bytes()[..16]].concat();
    add_text(item, &[(c"icon", &route(b"/api/v1/art/", id, &suffix))]);
}

pub(super) fn artwork(item: *mut Json, id: &CStr, title: *mut c_char, capacity: usize) {
    let entry = Row(item);
    let icon = entry.text(c"icon");
    let _orbit = OrbitLock::acquire();
    let release = unsafe { Row(orbit_catalog_view_curated_locked()) }
        .rows()
        .find(|release| release.text(c"titleId") == id)
        .unwrap_or(Row(ptr::null()));
    let game = Row(unsafe { catalog_archive_game_for_title_locked(id.as_ptr()) });
    let mut cover = release.text(c"cover");
    let mut fallback = release.text(c"coverFallback");
    let game_id = game.text(c"id");
    let artwork_route;
    if !game_id.is_empty()
        && (!game.text(c"iconUrl").is_empty() || !game.text(c"iconFallbackUrl").is_empty())
    {
        artwork_route = route(b"/api/v1/art/", game_id, b"/cover");
        cover = &artwork_route;
        fallback = icon;
    }
    if !title.is_null() && unsafe { *title } == 0 {
        let name = if game.0.is_null() { release } else { game };
        unsafe { copy_text(title, capacity, name.text(c"title").to_bytes()) };
    }
    if cover.is_empty() {
        cover = fallback;
        fallback = c"";
    }
    if cover.is_empty() {
        cover = if icon.is_empty() { c"/orbit.svg" } else { icon };
    } else if fallback.is_empty() {
        fallback = icon;
    }
    unsafe {
        json::add_text(item, c"cover", cover);
        if !fallback.is_empty() {
            json::add_text(item, c"coverFallback", fallback);
        }
    }
}

fn project_game(game: Row) -> Option<Owned> {
    let item = Owned::object()?;
    let row = item.ptr();
    let id = game.text(c"title_id");
    let title = game.text(c"title_name");
    let path = game.text(c"path");
    let format = game_format(game);
    let package = game.text(c"source_type") == c"pkg";
    let key = identity(id, path, format);
    add_text(
        row,
        &[
            (c"titleId", id),
            (c"title", if title.is_empty() { id } else { title }),
            (c"platform", game.text(c"platform")),
            (c"format", format),
            (c"path", path),
            (c"runtimePath", game.text(c"runtime_path")),
            (c"sourceKey", &key),
        ],
    );
    flag(
        row,
        c"managed",
        !package && game.flag(c"managed") == Some(true),
    );
    flag(
        row,
        c"canManageSource",
        !package && game.flag(c"can_manage_source") == Some(true),
    );
    let bytes = (game.integer(c"size_status") == Some(0.0))
        .then(|| game.integer(c"size_bytes"))
        .flatten();
    let size_status = if let Some(bytes) = bytes {
        number(row, c"sizeBytes", bytes);
        c"ready"
    } else {
        unsafe { cJSON_AddNullToObject(row, c"sizeBytes".as_ptr()) };
        if game.member(c"size_status").0.is_null() {
            c"unknown"
        } else {
            c"unavailable"
        }
    };
    add_text(
        row,
        &[
            (c"sizeStatus", size_status),
            (c"location", &location(path.to_bytes())),
        ],
    );
    for (part, source) in [
        (c"installed", c"installed"),
        (c"mounted", c"mounted"),
        (c"onDrive", c"source_available"),
    ] {
        flag(row, part, game.flag(source) == Some(true));
    }
    if let Some(size) = game
        .member(c"app_db_size_bytes")
        .number()
        .filter(|&size| size > 0.0 && size <= SAFE_INTEGER)
    {
        number(row, c"installedSizeBytes", size);
    } else {
        unsafe { cJSON_AddNullToObject(row, c"installedSizeBytes".as_ptr()) };
    }
    super::library_installed::add_build_identity(row, game);
    library_icon(row, game, id);
    artwork(row, id, ptr::null_mut(), 0);
    Some(item)
}

pub(super) fn normalize_inventory(response: Row, error: *mut c_char, cap: usize) -> Option<Owned> {
    let games = response.member(c"games");
    let count = games.array_count();
    if !success(response)
        || !count.is_some_and(|n| {
            n <= LIBRARY_GAMES && response.member(c"count").number() == Some(n as f64)
        })
    {
        unsafe {
            copy_text(
                error,
                cap,
                (/* i18n */c"ShadowMount returned an incomplete inventory list or count.")
                    .to_bytes(),
            )
        };
        return None;
    }
    let output = Owned::array()?;
    let mut previous: HashMap<(Vec<u8>, Vec<u8>), *mut Json> = HashMap::new();
    for game in games.rows() {
        if let Err(field) = inventory_fields(game) {
            let message = format!(
                "ShadowMount inventory entry {} has an unsupported {field}.",
                previous.len() + 1
            );
            unsafe { copy_text(error, cap, message.as_bytes()) };
            return None;
        }
        let key = (
            game.text(c"title_id").to_bytes().to_vec(),
            game.text(c"path").to_bytes().to_ascii_lowercase(),
        );
        if let Some(&prior) = previous.get(&key) {
            unsafe { json::cJSON_DeleteItemFromObjectCaseSensitive(prior, c"version".as_ptr()) };
            for field in [c"managed", c"canManageSource"] {
                let flag = Owned::new(unsafe { cJSON_CreateBool(0) })?;
                if unsafe {
                    json::cJSON_ReplaceItemInObjectCaseSensitive(prior, field.as_ptr(), flag.ptr())
                } == 0
                {
                    return None;
                }
                flag.into_raw();
            }
        } else {
            let item = project_game(game)?;
            let raw = item.ptr();
            push(output.ptr(), item)?;
            previous.insert(key, raw);
        }
    }
    Some(output)
}

fn drive_row(raw: Row, destination: bool) -> Option<Owned> {
    let path = raw.text(if destination { c"path" } else { c"mount_point" });
    let mount = raw.text(c"mount_point");
    if !raw.text_field(c"source", 4096)
        || !raw.text_field(c"filesystem", 64)
        || (destination && !raw.text_field(c"path", 4096))
        || !valid_path(path.to_bytes())
        || (mount != c"/" && !valid_path(mount.to_bytes()))
    {
        return None;
    }
    let total = raw.integer(c"total_bytes")?;
    let free = raw
        .integer(c"available_bytes")
        .filter(|&bytes| bytes <= total)?;
    let used = raw.integer(c"used_bytes").filter(|&bytes| bytes <= total)?;
    let readonly = raw.flag(c"read_only")?;
    let item = Owned::object()?;
    let output = item.ptr();
    let label_path = [mount.to_bytes(), b"/"].concat();
    add_text(
        output,
        &[
            (c"id", &identity(path, raw.text(c"source"), mount)),
            (c"path", path),
            (c"mountPoint", mount),
            (c"label", &location(&label_path)),
            (c"filesystem", raw.text(c"filesystem")),
        ],
    );
    flag(output, c"readOnly", readonly);
    number(output, c"totalBytes", total);
    number(output, c"freeBytes", free);
    number(output, c"usedBytes", used);
    Some(item)
}

pub(super) fn normalize_storage(response: Row) -> Option<Owned> {
    if !success(response) {
        return None;
    }
    let output = Owned::object()?;
    for (key, count, label, max, destination) in [
        (c"mounts", c"count", c"drives", LIBRARY_GAMES, false),
        (
            c"destinations",
            c"destination_count",
            c"destinations",
            128,
            true,
        ),
    ] {
        let rows = response.member(key);
        let actual = rows.array_count()?;
        if actual > max || response.integer(count) != Some(actual as f64) {
            return None;
        }
        let list = Owned::array()?;
        for raw in rows.rows() {
            if !raw.text_field(c"mount_point", 4096) {
                return None;
            }
            // System and game-image mounts are not selectable drives.
            if !destination && !visible_drive(raw.text(c"mount_point").to_bytes()) {
                continue;
            }
            push(list.ptr(), drive_row(raw, destination)?)?;
        }
        add(output.ptr(), label, list)?;
    }
    Some(output)
}

pub(super) fn normalize_job(raw: Row) -> Option<Owned> {
    if !success(raw) {
        return None;
    }
    let id = raw.integer(c"job_id")?;
    let total = raw.integer(c"total_bytes")?;
    let done = raw.integer(c"processed_bytes")?;
    let result = raw.integer(c"result_status")?;
    let active = raw.flag(c"active")?;
    let cancellable = raw.flag(c"cancellable")?;
    let fields = [
        (c"operation", c"operation"),
        (c"state", c"state"),
        (c"titleId", c"title_id"),
        (c"source", c"source"),
        (c"destination", c"destination"),
        (c"error", c"result_error"),
    ];
    if !fields.iter().all(|&(_, key)| raw.text_field(key, 4096)) {
        return None;
    }
    let job = Owned::object()?;
    let row = job.ptr();
    number(row, c"id", id);
    for (key, field) in fields {
        unsafe { json::add_text(row, key, raw.text(field)) };
    }
    number(row, c"result", result);
    number(row, c"totalBytes", total);
    number(row, c"processedBytes", done);
    number(
        row,
        c"speed",
        raw.integer(c"speed_bytes_per_second").unwrap_or_default(),
    );
    flag(row, c"active", active);
    flag(row, c"cancellable", cancellable);
    flag(
        row,
        c"cancelRequested",
        raw.flag(c"cancel_requested") == Some(true),
    );
    Some(job)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_normalize_inventory(
    response: *const Json,
    error: *mut c_char,
    cap: usize,
) -> *mut Json {
    normalize_inventory(Row(response), error, cap).map_or(ptr::null_mut(), Owned::into_raw)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_normalize_storage(response: *const Json) -> *mut Json {
    normalize_storage(Row(response)).map_or(ptr::null_mut(), Owned::into_raw)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_normalize_job(response: *const Json) -> *mut Json {
    normalize_job(Row(response)).map_or(ptr::null_mut(), Owned::into_raw)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_success(response: *const Json) -> bool {
    success(Row(response))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_number(row: *const Json, key: *const c_char) -> bool {
    Row(row).integer(unsafe { CStr::from_ptr(key) }).is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_text_field(
    row: *const Json,
    key: *const c_char,
    limit: usize,
) -> bool {
    Row(row).text_field(unsafe { CStr::from_ptr(key) }, limit)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_title_id(id: *const c_char) -> bool {
    unsafe { current_title_id(id) }.is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_safe_path(path: *const c_char) -> bool {
    valid_path(unsafe { CStr::from_ptr(path) }.to_bytes())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_identity(
    a: *const c_char,
    b: *const c_char,
    c: *const c_char,
    out: *mut c_char,
) {
    let [a, b, c] = [a, b, c].map(|part| unsafe { CStr::from_ptr(part) });
    unsafe { copy_text(out, 65, identity(a, b, c).to_bytes()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_location(path: *const c_char, out: *mut c_char, cap: usize) {
    unsafe {
        copy_text(
            out,
            cap,
            location(CStr::from_ptr(path).to_bytes()).to_bytes(),
        )
    };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_add_artwork(
    item: *mut Json,
    id: *const c_char,
    title: *mut c_char,
    cap: usize,
) {
    artwork(item, unsafe { CStr::from_ptr(id) }, title, cap);
}

pub(super) fn preserve_sizes(next: Row, previous: Row) {
    for row in next
        .rows()
        .filter(|row| row.text(c"sizeStatus") == c"unknown" && row.flag(c"onDrive") == Some(true))
    {
        let key = row.text(c"sourceKey");
        if let Some(old) = previous.rows().find(|old| old.text(c"sourceKey") == key) {
            let bytes = old.member(c"sizeBytes");
            if bytes.number().is_some() {
                for (field, copy) in [
                    (c"sizeBytes", bytes.duplicate()),
                    (
                        c"sizeStatus",
                        Owned::new(unsafe { json::cJSON_CreateString(c"ready".as_ptr()) }),
                    ),
                ] {
                    if let Some(copy) = copy
                        && unsafe {
                            json::cJSON_ReplaceItemInObjectCaseSensitive(
                                row.0.cast_mut(),
                                field.as_ptr(),
                                copy.ptr(),
                            )
                        } != 0
                    {
                        copy.into_raw();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_selectable_mounts_and_requires_clean_destination_paths() {
        assert!(visible_drive(b"/mnt/ext1"));
        assert!(!visible_drive(b"/mnt/ext10"));
        assert!(!visible_drive(b"/"));
        assert!(valid_path(b"/mnt/usb0/homebrew/"));
        for path in [b"/".as_slice(), b"/a//b", b"/a/../b", b"/a/.", b"relative"] {
            assert!(!valid_path(path));
        }
    }

    #[test]
    fn preserves_persisted_source_key() {
        assert_eq!(
            identity(c"PPSA12345", c"/data/homebrew/sample", c"Folder").to_bytes(),
            b"d0c7dcce560acfd4fb4d2b07eef80a0c4fecaa3f40feb76273ffbf680a537359"
        );
    }
}
