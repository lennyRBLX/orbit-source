pub mod image_format;
pub mod seven_header;
pub mod title_id;

use std::collections::HashMap;
use std::ffi::CStr;

use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub const MAX_ENTRIES: usize = 250_000;
pub const MAX_PATH_BYTES: usize = 512;
pub const MAX_DEPTH: usize = 32;

pub const CATALOG_PASSWORDS: &[&CStr] = &[
    c"DLPSGAME.COM",
    c"[DLPSGAME.COM]",
    c"SuperPSX",
    c"www.DLPSGAME.COM",
    c"downloadgameps3.com",
    c"hako",
    c"pippo",
];

pub const RAR4_SIGNATURE: &[u8] = b"Rar!\x1a\x07\0";
pub const RAR5_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\0";
pub const SEVEN_SIGNATURE: &[u8] = b"7z\xbc\xaf\x27\x1c";

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "camelCase")
)]
pub struct Entry<P = String> {
    pub path: P,
    pub size_bytes: u64,
    pub directory: bool,
    pub special: bool,
    pub encrypted: bool,
    pub crc32: Option<u32>,
}

/// Orbit publishes only relative paths whose components can be stored on exFAT.
pub fn normalize_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let mut relative = path.as_str();
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    let relative = relative.trim_end_matches('/');
    if relative.is_empty() || relative.len() > MAX_PATH_BYTES {
        return None;
    }
    for (depth, component) in relative.split('/').enumerate() {
        if depth == MAX_DEPTH
            || component.is_empty()
            || component.len() > 255
            || matches!(component, "." | "..")
            || component.starts_with(".orbit-")
            || component
                .bytes()
                .any(|byte| byte < 32 || byte == 127 || b"\"*:<>?|".contains(&byte))
        {
            return None;
        }
    }
    Some(relative.to_owned())
}

pub fn is_clutter(path: &str) -> bool {
    let leaf = path.rsplit('/').next().unwrap_or_default();
    leaf == ".DS_Store" || leaf.starts_with("._") || path.split('/').any(|part| part == "__MACOSX")
}

pub fn is_special_mode(mode: u32) -> bool {
    !matches!(mode & 0o170000, 0 | 0o040000 | 0o100000)
}

/// 7z can combine DOS attributes with a Unix mode in the upper half.
pub fn is_special_seven(attributes: u32, directory: bool) -> bool {
    let mode = if attributes & 0x8000 != 0 {
        attributes >> 16
    } else {
        0
    };
    attributes & (0x40 | 0x400) != 0
        || is_special_mode(mode)
        || (!directory && (attributes & 0x10 != 0 || mode & 0o170000 == 0o040000))
}

#[derive(Default)]
pub struct PathIndex(HashMap<String, bool>);

impl PathIndex {
    /// Add a normalized path. Equivalent names occupy the same exFAT path.
    pub fn insert(&mut self, path: &str, directory: bool) -> bool {
        let key = path.nfc().case_fold().collect();
        self.0.insert(key, directory).is_none()
    }

    /// A file cannot also be the parent of another member.
    pub fn has_valid_parents(&self) -> bool {
        self.0.keys().all(|path| {
            path.match_indices('/')
                .all(|(offset, _)| self.0.get(&path[..offset]) != Some(&false))
        })
    }
}

#[cfg(feature = "backend")]
mod backend;

#[cfg(feature = "launcher")]
pub use backend::launcher;

pub mod pspkg;

pub mod library_version;

pub mod catalog_wire;
