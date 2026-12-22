use std::{
    ffi::{CStr, CString, c_char, c_int},
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::FileExt,
    },
    ptr,
};

use super::super::extract::copy_text;
use super::{
    Document, Json, Lock, add_number, append, array, field, folder_of,
    fs::{self, Metadata},
    hash_id, immutable_datum, json, number, record_by_id, records, relative, set, text, yes,
};

pub(super) const HEADER_SIZE: usize = 0x440;
const FILE_FLAGS: c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
const DIRECTORY_FLAGS: c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY;

unsafe extern "C" {
    fn orbit_package_open_receipt_folder(pin: *const ReceiptPin, folder: *const c_char) -> RawFd;
}

pub(super) fn ident(row: *const Json, key: &CStr) -> u64 {
    unsafe { libc::strtoull(text(row, key).as_ptr(), ptr::null_mut(), 10) }
}

#[repr(C)]
#[derive(PartialEq, Eq)]
pub(super) struct Stamp {
    device: u64,
    inode: u64,
    size: i64,
    modified: i64,
    nanos: i64,
}

impl Stamp {
    fn metadata(metadata: &Metadata) -> Self {
        Self {
            device: metadata.device,
            inode: metadata.inode,
            size: metadata.size,
            modified: metadata.modified.seconds,
            nanos: metadata.modified.nanos,
        }
    }

    pub(super) fn receipt(package: *const Json) -> Self {
        Self {
            device: ident(package, c"device"),
            inode: ident(package, c"inode"),
            size: number(package, c"sizeBytes"),
            modified: ident(package, c"mtime") as i64,
            nanos: ident(package, c"mtimeNs") as i64,
        }
    }

    fn describe(&self, package: *mut Json, path: &CStr) {
        let mut stamp = path.to_bytes().to_vec();
        stamp.extend_from_slice(
            format!(
                ":{}:{}:{}:{}:{}",
                self.device, self.inode, self.size, self.modified, self.nanos
            )
            .as_bytes(),
        );
        let id = hash_id(&stamp);
        let id = CString::new(&id.to_bytes()[..12]).expect("hex package ID");
        set(package, c"id", &id);
        set(package, c"filename", path);
        add_number(package, c"sizeBytes", self.size);
        for (key, value) in [
            (c"device", self.device),
            (c"inode", self.inode),
            (c"mtime", self.modified as u64),
            (c"mtimeNs", self.nanos as u64),
        ] {
            set(package, key, &immutable_datum(value));
        }
    }
}

pub(super) fn valid_content_id(id: &[u8]) -> bool {
    (21..=36).contains(&id.len())
        && id
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && [id[6], id[16], id[19]] == *b"-_-"
}

pub(super) struct Header {
    cid: [u8; 37],
    ps5: bool,
}

impl Header {
    fn empty(ps5: bool) -> Self {
        Self { cid: [0; 37], ps5 }
    }

    pub(super) fn content_id(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.cid).expect("package ID is terminated")
    }

    fn set_cid(&mut self, bytes: &[u8]) -> bool {
        self.cid[..36].copy_from_slice(bytes);
        let id = self.content_id().to_bytes();
        if !valid_content_id(id) {
            self.cid[0] = 0;
            return false;
        }
        self.ps5 |= id[7..11] == *b"PPSA";
        true
    }

    pub(super) fn platform(&self) -> &'static CStr {
        if self.ps5 { c"ps5" } else { c"ps4" }
    }

    pub(super) fn parse(bytes: &[u8; HEADER_SIZE], size: u64) -> Option<Self> {
        if bytes.starts_with(b"\x7fFIH") {
            return Some(Self::empty(true));
        }
        if !bytes.starts_with(b"\x7fCNT") {
            return None;
        }
        let declared = u64::from_be_bytes(bytes[0x430..0x438].try_into().ok()?);
        let mut header = Self::empty(false);
        ((declared == 0 || declared == size) && header.set_cid(&bytes[0x40..0x64]))
            .then_some(header)
    }

    fn from_file(file: &File, size: u64) -> Option<Self> {
        let mut bytes = [0; HEADER_SIZE];
        if file.read_at(&mut bytes, 0).ok()? != bytes.len() {
            return None;
        }
        let mut header = Self::parse(&bytes, size)?;
        // PS5 FIH points at a CNT metadata container. Older variants may lack an ID.
        if bytes.starts_with(b"\x7fFIH") {
            let at = u64::from_le_bytes(bytes[0x58..0x60].try_into().ok()?);
            let mut metadata = [0; 0x70];
            let length = metadata.len();
            if at >= HEADER_SIZE as u64
                && at <= size.saturating_sub(length as u64)
                && file.read_at(&mut metadata, at).ok() == Some(length)
                && metadata.starts_with(b"\x7fCNT")
            {
                header.set_cid(&metadata[0x40..0x64]);
            }
        }
        Some(header)
    }
}

pub(super) fn safe_file(stat: &Metadata) -> bool {
    stat.is_file() && stat.links == 1
}

#[repr(C)]
pub(super) struct ReceiptPin {
    root: *const c_char,
    storage: *const c_char,
    output: *const c_char,
    device: u64,
    inode: u64,
}

impl ReceiptPin {
    pub(super) fn from_record(record: *const Json) -> Self {
        Self {
            root: text(record, c"root").as_ptr(),
            storage: text(record, c"storageId").as_ptr(),
            output: text(record, c"output").as_ptr(),
            device: ident(record, c"device"),
            inode: ident(record, c"inode"),
        }
    }
}

pub(super) fn open_receipt_folder(record: *const Json) -> Option<OwnedFd> {
    let pin = ReceiptPin::from_record(record);
    let root = unsafe { orbit_package_open_receipt_folder(&pin, folder_of(record).as_ptr()) };
    (root >= 0).then(|| unsafe { OwnedFd::from_raw_fd(root) })
}

fn open_parent(record: *const Json, path: &CStr) -> Option<(OwnedFd, CString)> {
    if !relative(path) {
        return None;
    }
    let mut parent = open_receipt_folder(record)?;
    let device = ident(record, c"device");
    let mut names = path.to_bytes().split(|&byte| byte == b'/').peekable();
    while let Some(name) = names.next() {
        let name = CString::new(name).expect("validated name");
        if names.peek().is_none() {
            return Some((parent, name));
        }
        let child = fs::open_at(parent.as_raw_fd(), &name, DIRECTORY_FLAGS, 0).ok()?;
        let stamp = fs::metadata(child.as_raw_fd(), None).ok()?;
        if !stamp.is_dir() || stamp.device != device {
            return None;
        }
        parent = child;
    }
    None
}

fn inspect_file(parent: RawFd, name: &CStr, stamp: &Stamp) -> Option<(File, Header)> {
    let fd = fs::open_at(parent, name, FILE_FLAGS, 0).ok()?;
    let actual = fs::metadata(fd.as_raw_fd(), None).ok()?;
    if !safe_file(&actual) || Stamp::metadata(&actual) != *stamp {
        return None;
    }
    let file = File::from(fd);
    let header = Header::from_file(&file, actual.size as u64)?;
    Some((file, header))
}

pub(super) fn checked_package(record: *const Json, package: *const Json) -> Option<File> {
    let (parent, name) = open_parent(record, text(package, c"filename"))?;
    let stamp = Stamp::receipt(package);
    (stamp.device == ident(record, c"device")).then_some(())?;
    inspect_file(parent.as_raw_fd(), &name, &stamp).map(|(file, _)| file)
}

/// A checked package opened for writing, for an installation that frees the
/// file as the PS5 installs it.
pub(super) struct Writable {
    pub(super) file: File,
    pub(super) parent: OwnedFd,
    pub(super) name: CString,
    pub(super) size: i64,
    pub(super) inode: u64,
}

/// Open the package for writing if it is still the file Orbit checked: same
/// identity, size and time, and a complete supported PKG header.
pub(super) fn writable_package(record: *const Json, package: *const Json) -> Option<Writable> {
    let (parent, name) = open_parent(record, text(package, c"filename"))?;
    let stamp = Stamp::receipt(package);
    (stamp.device == ident(record, c"device")).then_some(())?;
    let flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let fd = fs::open_at(parent.as_raw_fd(), &name, flags, 0).ok()?;
    let actual = fs::metadata(fd.as_raw_fd(), None).ok()?;
    if !safe_file(&actual) || Stamp::metadata(&actual) != stamp {
        return None;
    }
    let file = File::from(fd);
    Header::from_file(&file, actual.size as u64)?;
    Some(Writable {
        file,
        parent,
        name,
        size: actual.size,
        inode: actual.inode,
    })
}

/// The name a package takes once an installation starts freeing it: no
/// longer a package, so nothing else installs or lists it.
pub(super) fn consumed_name(name: &CStr) -> CString {
    let mut bytes = name.to_bytes().to_vec();
    bytes.extend_from_slice(b".orbit-installing");
    CString::new(bytes).expect("name from CStr")
}

/// Remove what an interrupted freeing installation left of `package`.
/// Returns whether anything was there.
pub(super) fn remove_consumed(record: *const Json, package: *const Json) -> bool {
    let Some((parent, name)) = open_parent(record, text(package, c"filename")) else {
        return false;
    };
    let consumed = consumed_name(&name);
    match fs::metadata(parent.as_raw_fd(), Some(&consumed)) {
        Ok(stat) if safe_file(&stat) => fs::unlink(parent.as_raw_fd(), &consumed, false).is_ok(),
        _ => false,
    }
}

pub(super) fn inspect_entry(
    parent: RawFd,
    name: &CStr,
    path: &CStr,
    list: *mut Json,
    metadata: &Metadata,
) -> bool {
    let stamp = Stamp::metadata(metadata);
    let Some(row) = Document::new(unsafe { json::cJSON_CreateObject() }) else {
        return false;
    };
    let package = row.ptr();
    stamp.describe(package, path);
    if let Some((_, header)) = inspect_file(parent, name, &stamp) {
        set(package, c"state", c"ready");
        set(
            package,
            c"message",
            /* i18n */ c"Ready to install on PS5.",
        );
        set(package, c"contentId", header.content_id());
        set(package, c"platform", header.platform());
    } else {
        set(package, c"state", c"blocked");
        set(
            package,
            c"message",
            /* i18n */
            c"This file is not a complete supported package. Try another download option.",
        );
    }
    append(list, row)
}

pub(super) fn target_present(record: *const Json, target: *const Json) -> bool {
    let Some((parent, name)) = open_parent(record, text(target, c"path")) else {
        return false;
    };
    let folder = yes(target, c"folder");
    let flags = FILE_FLAGS | if folder { libc::O_DIRECTORY } else { 0 };
    let Ok(fd) = fs::open_at(parent.as_raw_fd(), &name, flags, 0) else {
        return false;
    };
    fs::metadata(fd.as_raw_fd(), None).is_ok_and(|stat| {
        stat.device == ident(record, c"device")
            && stat.device == ident(target, c"device")
            && stat.inode == ident(target, c"inode")
            && if folder {
                stat.is_dir()
            } else {
                safe_file(&stat)
            }
    })
}

pub(super) fn delete_installed(record: *const Json, package: *const Json) -> bool {
    let Some((parent, name)) = open_parent(record, text(package, c"filename")) else {
        return false;
    };
    let stamp = Stamp::receipt(package);
    let same = stamp.device == ident(record, c"device")
        && fs::metadata(parent.as_raw_fd(), Some(&name))
            .is_ok_and(|stat| safe_file(&stat) && Stamp::metadata(&stat) == stamp);
    same && fs::unlink(parent.as_raw_fd(), &name, false).is_ok()
}

fn unchanged_size(record: *const Json, package: *const Json) -> Option<i64> {
    let (parent, name) = open_parent(record, text(package, c"filename"))?;
    let fd = fs::open_at(parent.as_raw_fd(), &name, FILE_FLAGS, 0).ok()?;
    let stat = fs::metadata(fd.as_raw_fd(), None).ok()?;
    (safe_file(&stat)
        && stat.device == ident(record, c"device")
        && Stamp::metadata(&stat) == Stamp::receipt(package))
    .then_some(stat.size)
}

fn visible(record: *const Json) -> bool {
    !yes(record, c"stream") && !yes(record, c"removingFiles")
}

pub(super) fn package_by_id(record: *const Json, id: &CStr) -> Option<*mut Json> {
    record_by_id(field(record, c"packages"), id)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_space_leftovers(storage: *const c_char) -> *mut Json {
    let storage = unsafe { CStr::from_ptr(storage) };
    let out = unsafe { json::cJSON_CreateArray() };
    let lock = Lock::acquire();
    for row in records(lock.state().receipts)
        .filter(|&row| visible(row) && text(row, c"storageId") == storage)
    {
        for package in
            array(row, c"packages").filter(|&package| text(package, c"state") == c"installed")
        {
            let Some(size) = unchanged_size(row, package) else {
                continue;
            };
            let Some(item) = Document::new(unsafe { json::cJSON_CreateObject() }) else {
                continue;
            };
            let filename = text(package, c"filename");
            let basename = filename
                .to_bytes()
                .iter()
                .rposition(|&byte| byte == b'/')
                .map_or(filename, |slash| {
                    CStr::from_bytes_with_nul(&filename.to_bytes_with_nul()[slash + 1..])
                        .expect("filename suffix")
                });
            for (key, value) in [
                (c"receipt", text(row, c"id")),
                (c"package", text(package, c"id")),
                (c"title", text(row, c"title")),
                (c"name", basename),
            ] {
                set(item.ptr(), key, value);
            }
            add_number(item.ptr(), c"sizeBytes", size);
            append(out, item);
        }
    }
    out
}

fn installed_copy(receipt: &CStr, package: &CStr) -> Option<(Document, Document)> {
    let lock = Lock::acquire();
    let record = record_by_id(lock.state().receipts, receipt)?;
    let item = package_by_id(record, package)?;
    if !visible(record) || text(item, c"state") != c"installed" {
        return None;
    }
    Some((Document::copy(record)?, Document::copy(item)?))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn packages_space_delete(
    receipt: *const c_char,
    package: *const c_char,
    freed: *mut i64,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let (receipt, package) = unsafe { (CStr::from_ptr(receipt), CStr::from_ptr(package)) };
    let Some((row, item)) = installed_copy(receipt, package) else {
        unsafe {
            copy_text(
                error,
                cap,
                (/* i18n */c"This item changed. Check the list again.").to_bytes(),
            )
        };
        return -1;
    };
    if !delete_installed(row.ptr(), item.ptr()) {
        unsafe {
            copy_text(
                error,
                cap,
                (/* i18n */c"The package changed or could not be deleted. It was kept.").to_bytes(),
            )
        };
        return -1;
    }
    unsafe { *freed = (*freed).saturating_add(number(item.ptr(), c"sizeBytes")) };
    super::worker::result(receipt, package, c"installed", super::worker::DELETED, None);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_header_accepts_known_formats_and_checks_content_and_length() {
        let mut bytes = [0; HEADER_SIZE];
        bytes[..4].copy_from_slice(b"\x7fCNT");
        let id = b"UP0000-CUSA00001_00-FIXTUREPACKAGE01";
        bytes[0x40..0x40 + id.len()].copy_from_slice(id);
        bytes[0x430..0x438].copy_from_slice(&4096_u64.to_be_bytes());
        let valid = Header::parse(&bytes, 4096).unwrap();
        assert_eq!(valid.content_id().to_bytes(), id);
        assert_eq!(valid.platform(), c"ps4");
        assert!(Header::parse(&bytes, 4097).is_none());
        bytes[0x46] = b'_';
        assert!(Header::parse(&bytes, 4096).is_none());
        bytes[..4].copy_from_slice(b"\x7fFIH");
        let ps5 = Header::parse(&bytes, 4096).unwrap();
        assert_eq!(ps5.platform(), c"ps5");
        assert!(ps5.content_id().is_empty());
    }
}
