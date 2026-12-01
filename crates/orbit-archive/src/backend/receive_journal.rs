use std::ffi::{CStr, c_int};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::fd::RawFd;

use super::{
    extract::leaf_ok,
    fs,
    http_response::Request,
    json::{Json, integer},
    private_state::{self, Document},
    receive_disk::stage_root,
    text::lower_hex,
};

pub(super) const MAX_BYTES: i64 = 8 * 1024 * 1024 * 1024 * 1024;
pub(super) const MAX_FILES: i64 = 10_000_000;
const SECRETS: &[&CStr] = &[c"owner", c"fileOwner", c"bundleOwner"];

#[derive(Clone, Copy)]
pub(super) enum Journal {
    File,
    Bundle,
    Handoff,
}

impl Journal {
    fn names(self) -> (&'static CStr, &'static str) {
        match self {
            Self::File => (c"receive.json", "receive"),
            Self::Bundle => (c"receive-bundle.json", "receive-bundle"),
            Self::Handoff => (c"receive-handoff.json", "receive-handoff"),
        }
    }

    fn limit(self) -> i64 {
        match self {
            Self::File | Self::Bundle => 16_384,
            Self::Handoff => 1024,
        }
    }

    fn valid(self, doc: &Request) -> bool {
        let hex = |key, size| lower_hex(doc.text(key).to_bytes(), size);
        if !hex(c"owner", 64) {
            return false;
        }
        match self {
            Self::File => {
                let folder = doc.text(c"folder");
                let filename = doc.text(c"filename");
                let min_size = if folder.is_empty() { 1 } else { 0 };
                let name_valid = if folder.is_empty() {
                    name_ok(filename)
                } else {
                    leaf_ok(filename)
                };
                hex(c"id", 32)
                    && folder_ok(folder)
                    && name_valid
                    && integer(doc.field(c"size"), min_size, MAX_BYTES)
                        .is_some_and(|size| integer(doc.field(c"offset"), 0, size).is_some())
            }
            Self::Bundle => {
                let state = doc.text(c"state").to_bytes();
                hex(c"id", 32)
                    && leaf_ok(doc.text(c"name"))
                    && (doc.text(c"last").is_empty() || hex(c"last", 32))
                    && matches!(state, b"open" | b"complete" | b"cancelled" | b"abandoned")
                    && integer(doc.field(c"total"), 0, MAX_BYTES)
                        .is_some_and(|total| integer(doc.field(c"bytes"), 0, total).is_some())
                    && integer(doc.field(c"files"), 0, MAX_FILES).is_some()
            }
            Self::Handoff => {
                let identity =
                    |id, owner| doc.text(id).is_empty() || (hex(id, 32) && hex(owner, 64));
                identity(c"file", c"fileOwner") && identity(c"bundle", c"bundleOwner")
            }
        }
    }

    pub(super) fn load(self, dir: RawFd) -> io::Result<Option<Request>> {
        let (name, _) = self.names();
        let (file, metadata) = match fs::open_regular_at(dir, name) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !(1..self.limit()).contains(&metadata.size) {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut raw = Vec::with_capacity(metadata.size as usize + 1);
        File::from(file)
            .take(self.limit() as u64)
            .read_to_end(&mut raw)?;
        if raw.is_empty() || raw.len() == self.limit() as usize {
            return Err(ErrorKind::InvalidData.into());
        }
        raw.push(0);
        let text = CStr::from_bytes_until_nul(&raw).map_err(io::Error::other)?;
        let doc = Request::parse(text);
        if !self.valid(&doc) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Some(doc))
    }
}

pub(super) fn name_ok(name: &CStr) -> bool {
    let name = name.to_bytes();
    !name.is_empty()
        && name.len() < 256
        && name[0] != b'.'
        && name
            .iter()
            .all(|&byte| byte >= 32 && !matches!(byte, b'/' | b'\\' | 127))
}

pub(super) fn folder_ok(folder: &CStr) -> bool {
    let folder = folder.to_bytes();
    if folder.is_empty() {
        return true;
    }
    if folder.len() >= 512 {
        return false;
    }
    let mut parts = folder.split(|byte| *byte == b'/');
    let valid = |part, check: fn(&CStr) -> bool| {
        std::ffi::CString::new(part).is_ok_and(|name| check(&name))
    };
    parts.next().is_some_and(|part| valid(part, stage_root))
        && parts.all(|part| valid(part, leaf_ok))
}

pub(super) fn save(dir: RawFd, journal: Journal, object: *mut Json) -> c_int {
    let document = Document::new(Request(object), SECRETS);
    let (name, prefix) = journal.names();
    fs::status_code(private_state::save(dir, name, prefix, document))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_paths_use_the_generated_bundle_root_and_plain_components() {
        assert!(name_ok(c"test.ELF"));
        assert!(folder_ok(c""));
        assert!(folder_ok(
            c".orbit-bundle-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/nested"
        ));
        assert!(!name_ok(c".hidden"));
        assert!(!name_ok(c"test/ELF"));
        assert!(!folder_ok(
            c".orbit-bundle-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/../other"
        ));
        assert!(!folder_ok(
            c".orbit-bundle-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/.orbit-private"
        ));
        assert!(!folder_ok(
            c".orbit-bundle-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"
        ));
        assert!(!folder_ok(c"nested"));
    }
}
