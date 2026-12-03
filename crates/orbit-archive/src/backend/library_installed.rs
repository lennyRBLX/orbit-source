use std::{
    ffi::{CStr, CString, c_char, c_int},
    os::fd::AsRawFd,
    ptr::{self, NonNull},
    slice,
};

use crate::{library_version::numeric, pspkg::compare_versions};

use super::{
    fs,
    json::{self, Json},
    library_projection::{
        LIBRARY_GAMES, Owned, Row, add_text, artwork, flag, identity, location, number, push,
        valid_title_id,
    },
    release::{set, text},
};

const APP_ROOTS: &[&[u8]] = &[
    b"/user/app",
    b"/mnt/ext0/user/app",
    b"/mnt/ext0/ps5/user/app",
    b"/mnt/ext1/user/app",
    b"/mnt/ext1/ps5/user/app",
];
const PARAM_LIMIT: usize = 1024 * 1024;
const PATH_LIMIT: usize = 4095;

unsafe extern "C" {
    fn orbit_library_app_prefix() -> *const c_char;
    fn orbit_library_app_size(path: *const c_char, size: *mut i64) -> bool;
    fn read_regular_file(
        path: *const c_char,
        limit: usize,
        bytes: *mut *mut u8,
        length: *mut usize,
    ) -> c_int;
}

fn path(parts: &[&[u8]], limit: usize) -> CString {
    let mut path = parts.concat();
    path.truncate(limit);
    CString::new(path).expect("paths are assembled from C strings")
}

fn prefix() -> Option<&'static CStr> {
    let prefix = unsafe { orbit_library_app_prefix() };
    (!prefix.is_null()).then(|| unsafe { CStr::from_ptr(prefix) })
}

pub(super) fn native_app_path(path: &CStr, id: &CStr) -> bool {
    APP_ROOTS.iter().any(|root| {
        let Some(suffix) = path
            .to_bytes()
            .strip_prefix(*root)
            .and_then(|rest| rest.strip_prefix(b"/"))
            .and_then(|rest| rest.strip_prefix(id.to_bytes()))
        else {
            return false;
        };
        matches!(suffix, b"" | b"/app.pkg")
    })
}

struct Manifest(NonNull<u8>, usize);

impl Manifest {
    fn read(path: &CStr) -> Option<Self> {
        let mut data = ptr::null_mut();
        let mut len = 0;
        if unsafe { read_regular_file(path.as_ptr(), PARAM_LIMIT, &mut data, &mut len) } != 0 {
            return None;
        }
        NonNull::new(data).map(|data| Self(data, len))
    }

    fn bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.0.as_ptr(), self.1) }
    }

    fn json(&self) -> Option<Owned> {
        Owned::new(unsafe { json::cJSON_ParseWithLength(self.0.as_ptr().cast(), self.1) })
    }
}

impl Drop for Manifest {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr().cast()) };
    }
}

fn le16(bytes: &[u8], at: usize) -> Option<usize> {
    let value = bytes.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(value).into())
}

fn le32(bytes: &[u8], at: usize) -> Option<usize> {
    let value = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(value) as usize)
}

fn sfo_string<'a>(bytes: &'a [u8], field: &CStr, capacity: usize) -> Option<&'a [u8]> {
    if bytes.len() < 20 || !bytes.starts_with(b"\0PSF") {
        return None;
    }
    let keys = le32(bytes, 8)?;
    let data = le32(bytes, 12)?;
    let count = le32(bytes, 16)?;
    if keys > bytes.len() || data > bytes.len() || count > (bytes.len() - 20) / 16 {
        return None;
    }
    for entry in bytes[20..20 + count * 16].as_chunks::<16>().0 {
        let key = keys.checked_add(le16(entry, 0)?)?;
        if le16(entry, 2) != Some(0x0204)
            || bytes
                .get(key..)
                .and_then(|key| CStr::from_bytes_until_nul(key).ok())
                != Some(field)
        {
            continue;
        }
        let at = data.checked_add(le32(entry, 12)?)?;
        let length = le32(entry, 4)?;
        let Some(value) = bytes.get(at..at.checked_add(length)?) else {
            continue;
        };
        let used = value
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(value.len());
        return (used < capacity).then(|| &value[..used]);
    }
    None
}

fn has_parent_segment(path: &[u8]) -> bool {
    path.windows(4).any(|window| window == b"/../")
}

fn version_manifest(row: Row, prefix: &CStr) -> Option<(Manifest, bool)> {
    let id = row.text(c"titleId");
    let source = row.text(c"path");
    let runtime = row.text(c"runtimePath").to_bytes();
    let prefix = prefix.to_bytes();
    let folder = if native_app_path(source, id) {
        path(&[prefix, b"/user/appmeta/", id.to_bytes()], PATH_LIMIT)
    } else if !source.is_empty()
        && row.text(c"format") == c"Folder"
        && !has_parent_segment(source.to_bytes())
    {
        path(&[prefix, source.to_bytes(), b"/sce_sys"], PATH_LIMIT)
    } else if row.flag(c"mounted") == Some(true)
        && runtime.starts_with(b"/mnt/")
        && !has_parent_segment(runtime)
    {
        path(&[prefix, runtime, b"/sce_sys"], PATH_LIMIT)
    } else {
        return None;
    };
    if folder.is_empty() {
        return None;
    }
    let ps5 = row.text(c"platform") == c"ps5";
    let file = path(
        &[
            folder.to_bytes(),
            if ps5 { b"/param.json" } else { b"/param.sfo" },
        ],
        4351,
    );
    Some((Manifest::read(&file)?, ps5))
}

fn local_version(row: Row, prefix: &CStr, output: &mut [c_char; 32]) {
    let Some((manifest, ps5)) = version_manifest(row, prefix) else {
        return;
    };
    let id = row.text(c"titleId");
    if ps5 {
        if let Some(value) = manifest.json() {
            let value = value.row();
            let version = value.text(c"contentVersion").to_bytes();
            if value.text(c"titleId") == id && numeric(version) {
                set(output, version);
            }
        }
    } else if sfo_string(manifest.bytes(), c"TITLE_ID", 16) == Some(id.to_bytes())
        && let Some(version) = sfo_string(manifest.bytes(), c"APP_VER", output.len())
    {
        set(output, version);
    }
}

pub(super) fn add_build_identity(item: *mut Json, raw: Row) {
    let mut reported: &[u8] = b"";
    for key in [c"app_version", c"app_ver", c"content_version", c"version"] {
        let mut value = raw.text(key).to_bytes();
        if value.is_empty() {
            continue;
        }
        if matches!(value.first(), Some(b'v' | b'V')) {
            value = &value[1..];
        }
        if !numeric(value) || !reported.is_empty() && !compare_versions(reported, value).is_eq() {
            return;
        }
        reported = value;
    }
    add_text(item, &[(c"edition", raw.text(c"edition"))]);
    let mut local = [0; 32];
    if let Some(prefix) = prefix() {
        local_version(Row(item), prefix, &mut local);
    }
    let local = text(&local).to_bytes();
    if !reported.is_empty()
        && !local.is_empty()
        && (!numeric(local) || !compare_versions(local, reported).is_eq())
    {
        return;
    }
    let version = if reported.is_empty() { local } else { reported };
    if numeric(version) {
        let version = CString::new(version).expect("version contains no NUL");
        add_text(item, &[(c"version", &version)]);
    }
}

fn clean_title(bytes: &[u8]) -> CString {
    let mut title = bytes[..bytes.len().min(1023)].to_vec();
    for byte in &mut title {
        if *byte < 32 || *byte == 127 {
            *byte = b' ';
        }
    }
    if title.len() > 512 {
        let mut end = 512;
        while end != 0 && title[end] & 0xc0 == 0x80 {
            end -= 1;
        }
        title.truncate(end);
    }
    CString::new(title.trim_ascii()).expect("title contains no NUL")
}

fn json_title(manifest: &Manifest) -> Option<CString> {
    let json = manifest.json()?;
    let names = json.row().member(c"localizedParameters");
    let mut selected = names.member(names.text(c"defaultLanguage"));
    if unsafe { json::cJSON_IsObject(selected.0) } == 0 {
        selected = names.member(c"en-US");
    }
    Some(clean_title(selected.text(c"titleName").to_bytes()))
}

fn display_title(prefix: &CStr, root: &[u8], id: &CStr) -> Option<(CString, &'static CStr)> {
    let drive = root.strip_suffix(b"/user/app").expect("app root layout");
    let id = id.to_bytes();
    let folders = [
        path(&[drive, b"/user/appmeta/", id], 159),
        path(&[b"/user/appmeta/", id], 159),
        path(&[b"/user/appmeta/external/", id], 159),
        path(&[root, b"/", id, b"/sce_sys"], 159),
    ];
    for folder in &folders {
        for (file, platform) in [(b"/param.json".as_slice(), c"ps5"), (b"/param.sfo", c"ps4")] {
            let file = path(&[prefix.to_bytes(), folder.to_bytes(), file], PATH_LIMIT);
            if let Some(manifest) = Manifest::read(&file) {
                let title = if platform == c"ps5" {
                    json_title(&manifest)
                } else {
                    sfo_string(manifest.bytes(), c"TITLE", 1024).map(clean_title)
                };
                if let Some(title) = title.filter(|title| !title.is_empty()) {
                    return Some((title, platform));
                }
            }
        }
    }
    None
}

fn project_package(
    prefix: &CStr,
    root: &[u8],
    id: &CStr,
    package: &CStr,
    size: i64,
) -> Option<Owned> {
    let name = display_title(prefix, root, id);
    let platform = if id.to_bytes().starts_with(b"CUSA") {
        c"ps4"
    } else if id.to_bytes().starts_with(b"PPSA") {
        c"ps5"
    } else {
        name.as_ref().map_or(c"unknown", |(_, platform)| *platform)
    };
    let mut title = [0; 1024];
    if let Some((name, _)) = name {
        set(&mut title, name.to_bytes());
    }
    let item = Owned::object()?;
    let out = item.ptr();
    add_text(
        out,
        &[
            (c"titleId", id),
            (c"title", text(&title)),
            (c"platform", platform),
            (c"format", c"PKG"),
            (c"path", package),
            (c"runtimePath", c""),
            (c"sourceKey", &identity(id, package, c"PKG")),
            (c"sizeStatus", c"ready"),
            (c"location", &location(package.to_bytes())),
        ],
    );
    for (field, value) in [
        (c"managed", false),
        (c"canManageSource", false),
        (c"installed", true),
        (c"mounted", false),
        (c"onDrive", true),
        (c"foundByOrbit", true),
    ] {
        flag(out, field, value);
    }
    number(out, c"sizeBytes", size as f64);
    unsafe { json::cJSON_AddNullToObject(out, c"installedSizeBytes".as_ptr()) };
    add_build_identity(out, Row(ptr::null()));
    artwork(out, id, title.as_mut_ptr(), title.len());
    let name = if title[0] == 0 { id } else { text(&title) };
    unsafe { json::cJSON_SetValuestring(Row(out).member(c"title").0.cast_mut(), name.as_ptr()) };
    Some(item)
}

pub(super) fn add_installed_packages(rows: *mut Json, caps: Row) {
    let Some(prefix) = prefix().filter(|_| !caps.has(c"installed_pkg_games")) else {
        return;
    };
    for root in APP_ROOTS {
        let folder = path(&[prefix.to_bytes(), root], PATH_LIMIT);
        let Ok(folder) = fs::open_at(
            libc::AT_FDCWD,
            &folder,
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        ) else {
            continue;
        };
        let Ok(mut entries) = fs::Directory::open(folder.as_raw_fd()) else {
            continue;
        };
        while let Ok(Some(id)) = entries.next() {
            if unsafe { json::cJSON_GetArraySize(rows) as usize } >= LIBRARY_GAMES {
                return;
            }
            if !valid_title_id(id.to_bytes()) {
                continue;
            }
            let package = path(&[root, b"/", id.to_bytes(), b"/app.pkg"], PATH_LIMIT);
            if Row(rows)
                .rows()
                .any(|row| row.text(c"path") == package.as_c_str())
            {
                continue;
            }
            let local = path(&[prefix.to_bytes(), package.to_bytes()], PATH_LIMIT);
            let mut size = 0;
            if unsafe { orbit_library_app_size(local.as_ptr(), &mut size) }
                && let Some(item) = project_package(prefix, root, id, &package, size)
            {
                push(rows, item);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_titles_read_bounded_sfo_strings_and_clean_on_utf8_boundaries() {
        // sfo strings require declared bounds and room for terminator
        {
            let mut file = [0; 46];
            file[..4].copy_from_slice(b"\0PSF");
            file[8..12].copy_from_slice(&36u32.to_le_bytes());
            file[12..16].copy_from_slice(&42u32.to_le_bytes());
            file[16..20].copy_from_slice(&1u32.to_le_bytes());
            file[22..24].copy_from_slice(&0x0204u16.to_le_bytes());
            file[24..28].copy_from_slice(&4u32.to_le_bytes());
            file[36..42].copy_from_slice(b"TITLE\0");
            file[42..46].copy_from_slice(b"One\0");
            assert_eq!(sfo_string(&file, c"TITLE", 4), Some(b"One".as_slice()));
            assert!(sfo_string(&file, c"TITLE", 3).is_none());
            assert!(sfo_string(&file[..45], c"TITLE", 4).is_none());
        }
        // title cleaning keeps utf8 character boundaries
        {
            assert_eq!(clean_title(b" \tName\nTwo \x7f").as_c_str(), c"Name Two");
            let title = format!("{}é", "a".repeat(511));
            assert_eq!(clean_title(title.as_bytes()).count_bytes(), 511);
        }
    }
}
