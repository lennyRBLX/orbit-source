use std::{
    ffi::{CStr, CString, c_char},
    os::fd::{AsRawFd, RawFd},
    ptr,
};

use crate::image_format::ImageFormat;

use super::super::game_verify::game_verify;
use super::files::{ident, inspect_entry, open_receipt_folder, safe_file, valid_content_id};
use super::{
    Document, Json, PACKAGE_LIMIT, add_bool, append, array, copy_field, field, folder_of, fs,
    immutable_datum, json, leaf_ok, relative, remove, set, text, yes,
};

const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 16;
pub(super) const MAX_TARGETS: usize = 64;
const VERIFICATION_FIELDS: [&CStr; 4] =
    [c"fixCount", c"warningCount", c"checkedFiles", c"complete"];

pub(super) fn below(path: &[u8], root: &[u8]) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with(b"/"))
}

fn relative_path(prefix: &CStr, name: &CStr) -> Option<CString> {
    let separator = if prefix.is_empty() {
        b"".as_slice()
    } else {
        b"/"
    };
    let parts = [prefix.to_bytes(), separator, name.to_bytes()];
    (parts.iter().map(|part| part.len()).sum::<usize>() < 768)
        .then(|| CString::new(parts.concat()).expect("path from C strings"))
}

struct Target {
    path: CString,
    device: u64,
    inode: u64,
    folder: bool,
}

fn register(
    targets: &mut Vec<Target>,
    path: &CStr,
    stamp: &fs::Metadata,
    folder: bool,
) -> Option<()> {
    if !relative(path) {
        return None;
    }
    if targets.iter().any(|old| {
        old.path.as_c_str() == path || (old.folder && below(path.to_bytes(), old.path.to_bytes()))
    }) {
        return Some(());
    }
    if folder {
        // An enclosing game root supersedes embedded games or disk images.
        targets.retain(|old| !below(old.path.to_bytes(), path.to_bytes()));
    }
    if targets.len() >= MAX_TARGETS {
        return None;
    }
    targets.push(Target {
        path: path.to_owned(),
        device: stamp.device,
        inode: stamp.inode,
        folder,
    });
    Some(())
}

fn reset_array(record: *mut Json, key: &CStr) -> *mut Json {
    remove(record, key);
    unsafe { json::cJSON_AddArrayToObject(record, key.as_ptr()) }
}

fn write_targets(record: *mut Json, targets: &[Target]) {
    let array = reset_array(record, c"mountTargets");
    for target in targets {
        if let Some(item) = Document::new(unsafe { json::cJSON_CreateObject() }) {
            set(item.ptr(), c"path", &target.path);
            add_bool(item.ptr(), c"folder", target.folder);
            set(item.ptr(), c"device", &immutable_datum(target.device));
            set(item.ptr(), c"inode", &immutable_datum(target.inode));
            set(item.ptr(), c"state", c"pending");
            append(array, item);
        }
    }
}

fn game_verification(record: *mut Json, parent: RawFd, prefix: &CStr) {
    let key = c"verifications";
    let mut list = field(record, key).cast_mut();
    if list.is_null() {
        list = reset_array(record, key);
    }
    if unsafe { json::cJSON_GetArraySize(list) } >= 32 {
        return;
    }
    let mut error = [0; 256];
    let report = unsafe { game_verify(parent, ptr::null(), error.as_mut_ptr(), error.len()) };
    let (Some(report), Some(summary)) = (
        Document::new(report),
        Document::new(unsafe { json::cJSON_CreateObject() }),
    ) else {
        return;
    };
    for field in VERIFICATION_FIELDS {
        copy_field(summary.ptr(), field, report.ptr());
    }

    let folder = folder_of(record);
    let separator = if !folder.is_empty() && !prefix.is_empty() {
        b"/".as_slice()
    } else {
        b""
    };
    let mut place = [folder.to_bytes(), separator, prefix.to_bytes()].concat();
    place.truncate(1599);
    let place = CString::new(place).expect("verification path from C strings");
    set(summary.ptr(), c"path", &place);
    set(summary.ptr(), c"storageId", text(record, c"storageId"));
    append(list, summary);
}

fn suffix(name: &CStr) -> &[u8] {
    let bytes = name.to_bytes();
    bytes
        .iter()
        .rposition(|&byte| byte == b'.')
        .filter(|&index| index != 0)
        .map_or(b"", |index| &bytes[index..])
}

struct Walk {
    record: *mut Json,
    device: u64,
    visited: usize,
    targets: Vec<Target>,
    targets_only: bool,
}

impl Walk {
    fn new(record: *mut Json, targets_only: bool) -> Self {
        Self {
            record,
            device: ident(record, c"device"),
            visited: 0,
            targets: Vec::new(),
            targets_only,
        }
    }

    fn visit(&mut self, parent: RawFd, name: &CStr, prefix: &CStr, depth: usize) -> Option<()> {
        self.visited += 1;
        if self.visited > MAX_ENTRIES || depth > MAX_DEPTH || !leaf_ok(name) {
            return None;
        }
        let stamp = fs::metadata(parent, Some(name)).ok()?;
        if stamp.device != self.device {
            return None;
        }
        let path = relative_path(prefix, name)?;
        if stamp.is_dir() {
            let fd = fs::open_at(parent, name, fs::DIRECTORY_FLAGS, 0).ok()?;
            let actual = fs::metadata(fd.as_raw_fd(), None).ok()?;
            if (actual.device, actual.inode) != (stamp.device, stamp.inode) {
                return None;
            }
            if fs::metadata(fd.as_raw_fd(), Some(c"eboot.bin"))
                .is_ok_and(|eboot| safe_file(&eboot) && eboot.device == self.device)
            {
                register(&mut self.targets, &path, &stamp, true)?;
            }
            let mut dir = fs::Directory::open(fd.as_raw_fd()).ok()?;
            while let Some(child) = dir.next().ok()? {
                self.visit(fd.as_raw_fd(), child, &path, depth + 1)?;
            }
            return Some(());
        }
        if !safe_file(&stamp) {
            return None;
        }
        let ext = suffix(name);
        if ImageFormat::from_suffix(ext).is_some() {
            register(&mut self.targets, &path, &stamp, false)?;
        }
        let eboot = name.to_bytes().eq_ignore_ascii_case(b"eboot.bin");
        if eboot && !prefix.is_empty() {
            let folder = fs::metadata(parent, None).ok()?;
            register(&mut self.targets, prefix, &folder, true)?;
        }
        if self.targets_only {
            return Some(());
        }
        if eboot {
            game_verification(self.record, parent, prefix);
        }
        if ext.eq_ignore_ascii_case(b".pkg")
            || ext.eq_ignore_ascii_case(b".fpkg")
            || (depth == 0 && yes(self.record, c"packageOutput"))
        {
            let list = field(self.record, c"packages").cast_mut();
            if unsafe { json::cJSON_GetArraySize(list) } >= PACKAGE_LIMIT as i32
                || !inspect_entry(parent, name, &path, list, &stamp)
            {
                return None;
            }
        }
        Some(())
    }

    fn run(&mut self) -> bool {
        let Some(folder) = open_receipt_folder(self.record) else {
            return false;
        };
        let name = text(self.record, c"output");
        self.visit(folder.as_raw_fd(), name, c"", 0).is_some()
    }
}

fn replacement_contents(record: *const Json, mounts: usize) -> bool {
    let id = text(record, c"replacementTitleId");
    if id.is_empty() {
        return true;
    }
    let mut packages = array(record, c"packages").peekable();
    if !yes(record, c"replacementPackage") {
        return mounts == 1 && packages.peek().is_none();
    }
    mounts == 0
        && packages.peek().is_some()
        && packages.all(|package| {
            let cid = text(package, c"contentId").to_bytes();
            valid_content_id(cid)
                && id.to_bytes().get(..9) == Some(&cid[7..16])
                && text(package, c"state") == c"ready"
                && text(package, c"platform") == text(record, c"replacementPlatform")
        })
}

pub(super) fn inspect(record: *mut Json) {
    if ident(record, c"device") == 0
        && ident(record, c"inode") == 0
        && let Ok(stamp) = fs::metadata(libc::AT_FDCWD, Some(text(record, c"root")))
        && stamp.is_dir()
    {
        set(record, c"device", &immutable_datum(stamp.device));
        set(record, c"inode", &immutable_datum(stamp.inode));
    }
    remove(record, c"verifications");
    let mut walk = Walk::new(record, false);
    let walked = walk.run();
    let mismatch = walked && !replacement_contents(record, walk.targets.len());
    if !walked || mismatch {
        set(record, c"state", c"error");
        let message = if mismatch {
            /* i18n */
            c"Choose a complete build for this game's edition."
        } else {
            /* i18n */
            c"Could not check the downloaded files. Reconnect the original drive and try again."
        };
        set(record, c"message", message);
        reset_array(record, c"packages");
        reset_array(record, c"mountTargets");
        set(record, c"shadowMount", c"unavailable");
        return;
    }
    set(record, c"state", c"ready");
    set(record, c"message", c"");
    write_targets(record, &walk.targets);
    let mount = if walk.targets.is_empty() {
        c"none"
    } else if yes(record, c"autoScan") {
        c"pending"
    } else {
        c"available"
    };
    set(record, c"shadowMount", mount);
}

pub(super) fn discover(record: *mut Json) -> bool {
    let mut walk = Walk::new(record, true);
    let walked = walk.run();
    write_targets(record, &walk.targets);
    walked && !walk.targets.is_empty()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_verification_changed(path: *const c_char, report: *const Json) {
    if report.is_null() {
        return;
    }
    let path = unsafe { CStr::from_ptr(path) };
    let lock = super::Lock::acquire();
    for record in super::records(lock.state().receipts) {
        for check in array(record, c"verifications") {
            let root = text(record, c"root").to_bytes();
            let mut bytes = [root, b"/", text(check, c"path").to_bytes()].concat();
            bytes.truncate(1899);
            if bytes == path.to_bytes() {
                for field in VERIFICATION_FIELDS {
                    copy_field(check, field, report);
                }
                lock.dirty();
                lock.wake();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_replaces_nested_mount_targets_in_either_discovery_order() {
        let stamp = fs::Metadata {
            device: 1,
            inode: 2,
            ..Default::default()
        };
        let mut targets = Vec::new();
        register(&mut targets, c"game/image.ffpkg", &stamp, false).unwrap();
        register(&mut targets, c"games/another.ffpkg", &stamp, false).unwrap();
        register(&mut targets, c"game", &stamp, true).unwrap();
        register(&mut targets, c"game/other.ffpkg", &stamp, false).unwrap();
        assert_eq!(
            targets
                .iter()
                .map(|target| target.path.as_c_str())
                .collect::<Vec<_>>(),
            [c"games/another.ffpkg", c"game"],
        );
        assert!(register(&mut targets, c"game/../outside.ffpkg", &stamp, false).is_none());
    }
}
