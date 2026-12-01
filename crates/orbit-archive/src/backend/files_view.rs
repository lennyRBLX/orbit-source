use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::{Mutex, PoisonError};

use crate::image_format::ImageFormat;

use super::{
    extract::{copy_text, leaf_ok},
    fs,
    http_files::ticket_url,
    http_response::Message,
    json::{self, Json},
    storage::Drive,
    text::valid_text,
};

#[path = "files_admission.rs"]
mod admission;
#[path = "files_guards.rs"]
mod guards;
#[path = "files_progress.rs"]
pub(super) mod progress;
#[path = "files_removal.rs"]
mod removal;
#[path = "files_reservation.rs"]
mod reservation;
#[path = "files_worker.rs"]
mod worker;

const PATH_LIMIT: usize = 768;
const NAME_LIMIT: usize = 256;
const LIST_LIMIT: usize = 2_000;
const TICKET_LIMIT: usize = 16;
const TICKET_SECONDS: libc::time_t = 300;

const CHOOSE_DRIVE: &CStr = /* i18n */ c"Choose a drive.";
const DRIVE_MISSING: &CStr = /* i18n */ c"This drive is not connected.";
const INVALID_FOLDER: &CStr = /* i18n */ c"Choose a folder on this drive.";
const INVALID_ENTRY: &CStr = /* i18n */ c"Choose a file or folder on this drive.";
const FOLDER_MISSING: &CStr = /* i18n */
    c"This folder isn't there anymore. Go up a folder and try again.";
const ENTRY_MISSING: &CStr = /* i18n */
    c"This isn't there anymore. Open the folder again and retry.";
const CHOOSE_FILE: &CStr = /* i18n */ c"Choose a file to save.";
const LINK_EXPIRED: &CStr = /* i18n */
    c"This link has expired. Save the file again from Files.";
const FILE_CHANGED: &CStr = /* i18n */
    c"The file changed or isn't there anymore. Save it again from Files.";

const INVALID_NAME: &CStr = /* i18n */
    c"That name can't be used on this drive. Choose another name.";
const NAME_TAKEN: &CStr = c"A file or folder with that name already exists here.";
const CREATE_FAILED: &CStr = /* i18n */
    c"Couldn't create the folder. Check the drive and try again.";
const RENAME_FAILED: &CStr = /* i18n */ c"Couldn't rename it. Check the drive and try again.";
const RECEIVING: &CStr = /* i18n */
    c"A transfer from your computer is writing to this PS5. Wait for it to finish.";
const OP_BUSY: &CStr = /* i18n */
    c"Another file operation is running. Wait for it to finish, or cancel it.";
const UNKNOWN_ACTION: &CStr = /* i18n */ c"Unknown file action.";

pub(super) type Error = (c_int, &'static CStr);
type Result<T> = std::result::Result<T, Error>;

unsafe extern "C" {
    fn orbit_files_storage_claim() -> bool;
    fn orbit_files_storage_release();
    fn orbit_files_receiving() -> bool;
    fn random_hex(output: *mut c_char, bytes: usize);
}

use guards::Guards;
pub(super) use removal::remove_game_at;

fn hidden(id: &[u8], at_root: bool, name: &[u8]) -> bool {
    if name.starts_with(b".") || !valid_text(name) {
        return true;
    }
    at_root
        && (name.eq_ignore_ascii_case(b"$RECYCLE.BIN")
            || name.eq_ignore_ascii_case(b"System Volume Information")
            || (id.starts_with(b"ext") && matches!(name, b"user" | b"ps5")))
}

fn path_ok(id: &CStr, path: &CStr) -> bool {
    let path = path.to_bytes();
    path.is_empty()
        || (path.len() < PATH_LIMIT
            && path
                .split(|&byte| byte == b'/')
                .enumerate()
                .all(|(index, name)| {
                    !name.is_empty()
                        && name.len() < NAME_LIMIT
                        && !hidden(id.to_bytes(), index == 0, name)
                }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_files_path_ok(id: *const c_char, path: *const c_char) -> bool {
    path_ok(unsafe { CStr::from_ptr(id) }, unsafe {
        CStr::from_ptr(path)
    })
}

fn new_name_ok(name: &CStr) -> bool {
    !name.to_bytes().starts_with(b".") && leaf_ok(name)
}

fn parts(path: &CStr) -> (CString, &CStr) {
    let bytes = path.to_bytes();
    match bytes.iter().rposition(|&byte| byte == b'/') {
        Some(index) => (
            CString::new(&bytes[..index]).expect("path without NUL"),
            CStr::from_bytes_with_nul(&path.to_bytes_with_nul()[index + 1..])
                .expect("leaf without NUL"),
        ),
        None => (CString::default(), path),
    }
}

fn file_type(name: &CStr) -> &'static CStr {
    let name = name.to_bytes();
    let extension = name
        .iter()
        .rposition(|&byte| byte == b'.')
        .filter(|&dot| dot > 0)
        .map_or(&[][..], |dot| &name[dot..]);
    let matches_suffix = |suffixes: &[&[u8]]| {
        suffixes
            .iter()
            .any(|suffix| extension.eq_ignore_ascii_case(suffix))
    };
    if matches_suffix(&[b".zip", b".7z", b".rar"]) {
        c"archive"
    } else if matches_suffix(&[b".pkg", b".fpkg"]) {
        c"package"
    } else if ImageFormat::from_suffix(extension).is_some() {
        c"image"
    } else {
        c"file"
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_files_type(name: *const c_char) -> *const c_char {
    file_type(unsafe { CStr::from_ptr(name) }).as_ptr()
}

fn game_folder(dir: RawFd, name: &CStr, device: u64) -> bool {
    let open = |dir, name| {
        let fd = fs::open_at(dir, name, fs::DIRECTORY_FLAGS, 0).ok()?;
        fs::metadata(fd.as_raw_fd(), None)
            .ok()
            .filter(|meta| meta.device == device)?;
        Some(fd)
    };
    let regular = |dir, name| {
        fs::metadata(dir, Some(name)).is_ok_and(|meta| meta.is_file() && meta.device == device)
    };
    let Some(folder) = open(dir, name) else {
        return false;
    };
    let fd = folder.as_raw_fd();
    regular(fd, c"eboot.bin")
        || open(fd, c"sce_sys").is_some_and(|metadata| regular(metadata.as_raw_fd(), c"param.json"))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_files_game_folder(dir: RawFd, name: *const c_char, device: u64) -> bool {
    game_folder(dir, unsafe { CStr::from_ptr(name) }, device)
}

fn related(left: &[u8], right: &[u8]) -> bool {
    let (prefix, path) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    path.strip_prefix(prefix)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(b"/"))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_files_related(left: *const c_char, right: *const c_char) -> bool {
    let (left, right) = unsafe { (CStr::from_ptr(left), CStr::from_ptr(right)) };
    related(left.to_bytes(), right.to_bytes())
}

pub(super) fn absolute(root: &CStr, parent: &CStr, file: &CStr) -> CString {
    let mut path = root.to_bytes().to_vec();
    for part in [parent, file] {
        if !part.is_empty() {
            path.push(b'/');
            path.extend_from_slice(part.to_bytes());
        }
    }
    CString::new(path).expect("absolute path without NUL")
}

fn get_drive(input: *const Json) -> Result<Drive> {
    Drive::find(unsafe { json::text(input, c"storageId") }).ok_or((404, DRIVE_MISSING))
}

pub(super) unsafe fn list(input: *const Json) -> Result<*mut Json> {
    if unsafe { json::text(input, c"storageId") }.is_empty() {
        return Err((400, CHOOSE_DRIVE));
    }
    let drive = get_drive(input)?;
    let path = unsafe { json::text(input, c"path") };
    if !path_ok(&drive.id, path) {
        return Err((400, INVALID_FOLDER));
    }
    let dir = drive.open(path).map_err(|_| (404, FOLDER_MISSING))?;
    let fd = dir.as_raw_fd();
    let mut directory = fs::Directory::open(fd).map_err(|_| (404, FOLDER_MISSING))?;
    let guards = Guards::collect();
    let output = unsafe { json::cJSON_CreateObject() };
    let rows = unsafe { json::cJSON_AddArrayToObject(output, c"entries".as_ptr()) };
    if output.is_null() || rows.is_null() {
        unsafe { json::cJSON_Delete(output) };
        return Err((500, FOLDER_MISSING));
    }
    unsafe {
        json::add_text(output, c"storageId", &drive.id);
        json::add_text(output, c"path", path);
    }
    let mut count = 0;
    let mut truncated = false;
    while let Ok(Some(name)) = directory.next() {
        if name.count_bytes() >= NAME_LIMIT
            || hidden(drive.id.to_bytes(), path.is_empty(), name.to_bytes())
        {
            continue;
        }
        let Ok(meta) = fs::metadata(fd, Some(name)) else {
            continue;
        };
        if meta.device != drive.device || !(meta.is_dir() || meta.is_file()) {
            continue;
        }
        if count == LIST_LIMIT {
            truncated = true;
            break;
        }
        count += 1;
        let kind = if meta.is_dir() {
            if game_folder(fd, name, drive.device) {
                c"game"
            } else {
                c"folder"
            }
        } else {
            file_type(name)
        };
        let full = absolute(&drive.root, path, name);
        unsafe {
            let row = json::cJSON_CreateObject();
            if row.is_null() {
                json::cJSON_Delete(output);
                return Err((500, FOLDER_MISSING));
            }
            json::add_text(row, c"name", name);
            json::cJSON_AddBoolToObject(row, c"folder".as_ptr(), c_int::from(meta.is_dir()));
            json::add_text(row, c"type", kind);
            if meta.is_dir() {
                json::cJSON_AddNullToObject(row, c"sizeBytes".as_ptr());
            } else {
                json::cJSON_AddNumberToObject(row, c"sizeBytes".as_ptr(), meta.size as f64);
            }
            json::cJSON_AddNumberToObject(
                row,
                c"modifiedAt".as_ptr(),
                meta.modified.seconds as f64,
            );
            json::add_text(row, c"locked", guards.locked(&full));
            json::cJSON_AddItemToArray(rows, row);
        }
    }
    unsafe { json::cJSON_AddBoolToObject(output, c"truncated".as_ptr(), c_int::from(truncated)) };
    Ok(output)
}

#[derive(Clone)]
struct Ticket {
    id: CString,
    drive: CString,
    path: CString,
    device: u64,
    inode: u64,
    size: i64,
    modified: fs::Timestamp,
    expires: libc::time_t,
}

static TICKETS: Mutex<VecDeque<Ticket>> = Mutex::new(VecDeque::new());

fn now() -> libc::time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

struct Entry<'a> {
    dir: OwnedFd,
    drive: Drive,
    path: &'a CStr,
    parent: CString,
    leaf: &'a CStr,
    info: fs::Metadata,
}

unsafe fn open_entry<'a>(input: *const Json) -> Result<Entry<'a>> {
    let drive = get_drive(input)?;
    let path = unsafe { json::text(input, c"path") };
    if path.is_empty() || !path_ok(&drive.id, path) {
        return Err((400, INVALID_ENTRY));
    }
    let (parent, leaf) = parts(path);
    let dir = drive.open(&parent).map_err(|_| (404, ENTRY_MISSING))?;
    let info = fs::metadata(dir.as_raw_fd(), Some(leaf)).map_err(|_| (404, ENTRY_MISSING))?;
    if info.device != drive.device || !(info.is_file() || info.is_dir()) {
        return Err((404, ENTRY_MISSING));
    }
    Ok(Entry {
        dir,
        drive,
        path,
        parent,
        leaf,
        info,
    })
}

unsafe fn add_ticket(input: *const Json) -> Result<Ticket> {
    let entry = unsafe { open_entry(input) }?;
    let info = entry.info;
    if !info.is_file() {
        return Err((400, CHOOSE_FILE));
    }
    let mut id = [0; 33];
    unsafe { random_hex(id.as_mut_ptr().cast(), 16) };
    let ticket = Ticket {
        id: CStr::from_bytes_until_nul(&id)
            .expect("ticket ID")
            .to_owned(),
        drive: entry.drive.id,
        path: entry.path.to_owned(),
        device: info.device,
        inode: info.inode,
        size: info.size,
        modified: info.modified,
        expires: now() + TICKET_SECONDS,
    };
    let mut tickets = TICKETS.lock().unwrap_or_else(PoisonError::into_inner);
    if tickets.len() == TICKET_LIMIT {
        tickets.pop_front();
    }
    tickets.push_back(ticket.clone());
    Ok(ticket)
}

pub(super) unsafe fn link(input: *const Json) -> Result<*mut Json> {
    let ticket = unsafe { add_ticket(input) }?;
    let (_, name) = parts(&ticket.path);
    let url = ticket_url(&ticket.id, name);
    let object = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::add_text(object, c"url", &url);
        json::add_text(object, c"name", name);
        json::cJSON_AddNumberToObject(object, c"sizeBytes".as_ptr(), ticket.size as f64);
    }
    Ok(object)
}

fn open_ticket(id: &CStr) -> Result<(OwnedFd, Ticket)> {
    let ticket = TICKETS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|ticket| ticket.id.as_c_str() == id && ticket.expires >= now())
        .cloned()
        .ok_or((404, LINK_EXPIRED))?;
    let changed = (409, FILE_CHANGED);
    let (parent, name) = parts(&ticket.path);
    let drive = Drive::find(&ticket.drive).ok_or(changed)?;
    let dir = drive.open(&parent).map_err(|_| changed)?;
    let file = fs::open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(|_| changed)?;
    let info = fs::metadata(file.as_raw_fd(), None).map_err(|_| changed)?;
    if !info.is_file()
        || ticket.device != info.device
        || ticket.inode != info.inode
        || ticket.size != info.size
        || ticket.modified != info.modified
    {
        return Err(changed);
    }
    Ok((file, ticket))
}

pub(super) fn open_download(id: &CStr) -> Result<(OwnedFd, CString, i64)> {
    let (file, ticket) = open_ticket(id)?;
    Ok((file, parts(&ticket.path).1.to_owned(), ticket.size))
}

fn locked_text(reason: &CStr) -> &'static CStr {
    match reason.to_bytes() {
        b"orbit" =>
        /* i18n */
        {
            c"Orbit keeps its own settings and downloads list here."
        }
        b"download" =>
        /* i18n */
        {
            c"A download or transfer is using this."
        }
        b"game" =>
        /* i18n */
        {
            c"ShadowMount is using this game. Unmount or uninstall it first."
        }
        b"install" =>
        /* i18n */
        {
            c"The PS5 is installing from this."
        }
        _ =>
        /* i18n */
        {
            c"Another file operation is using this."
        }
    }
}

unsafe fn make_folder(input: *const Json) -> Result<()> {
    let drive = get_drive(input)?;
    let (path, name) = unsafe { (json::text(input, c"path"), json::text(input, c"name")) };
    if !path_ok(&drive.id, path) {
        return Err((400, INVALID_FOLDER));
    }
    if !new_name_ok(name) || hidden(drive.id.to_bytes(), path.is_empty(), name.to_bytes()) {
        return Err((400, INVALID_NAME));
    }
    let full = absolute(&drive.root, path, name);
    let reason = Guards::collect().locked(&full);
    if !reason.is_empty() {
        return Err((409, locked_text(reason)));
    }
    let dir = drive.open(path).map_err(|_| (404, FOLDER_MISSING))?;
    let fd = dir.as_raw_fd();
    fs::mkdir(fd, name).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            (409, NAME_TAKEN)
        } else {
            (500, CREATE_FAILED)
        }
    })?;
    let _ = fs::sync(fd);
    Ok(())
}

unsafe fn rename(input: *const Json) -> Result<()> {
    let name = unsafe { json::text(input, c"name") };
    if !new_name_ok(name) {
        return Err((400, INVALID_NAME));
    }
    let entry = unsafe { open_entry(input) }?;
    if hidden(
        entry.drive.id.to_bytes(),
        entry.parent.is_empty(),
        name.to_bytes(),
    ) {
        return Err((400, INVALID_NAME));
    }
    let source = absolute(&entry.drive.root, entry.path, c"");
    let reason = Guards::collect().locked(&source);
    if !reason.is_empty() {
        return Err((409, locked_text(reason)));
    }
    if unsafe { orbit_files_receiving() } {
        return Err((409, RECEIVING));
    }
    if name == entry.leaf {
        return Ok(());
    }
    let fd = entry.dir.as_raw_fd();
    if !fs::metadata(fd, Some(entry.leaf)).is_ok_and(|meta| {
        meta.device == entry.info.device
            && meta.inode == entry.info.inode
            && meta.mode == entry.info.mode
    }) {
        return Err((404, ENTRY_MISSING));
    }
    let result = match fs::metadata(fd, Some(name)) {
        Ok(meta) if meta.device == entry.info.device && meta.inode == entry.info.inode => {
            // An existing spelling of the same inode can be a case change on exFAT.
            fs::rename(fd, entry.leaf, fd, name)
        }
        Ok(_) => return Err((409, NAME_TAKEN)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if entry.info.is_dir() {
                fs::publish_directory(fd, entry.leaf, fd, name)
            } else {
                fs::publish_file(fd, entry.leaf, fd, name)
            }
        }
        Err(error) => Err(error),
    };
    result
        .and_then(|()| fs::sync(fd))
        .map_err(|_| (500, RENAME_FAILED))
}

pub(super) unsafe fn action(input: *const Json, message: &mut Message) -> c_int {
    let action = unsafe { json::text(input, c"action") };
    let bytes = action.to_bytes();
    let control = matches!(bytes, b"pause" | b"resume" | b"cancel" | b"password");
    let measure = bytes == b"measure";
    if !control
        && !measure
        && !matches!(
            bytes,
            b"folder"
                | b"rename"
                | b"copy"
                | b"move"
                | b"delete"
                | b"unpack"
                | b"install"
                | b"verify"
                | b"repair"
        )
    {
        unsafe {
            copy_text(
                message.0.as_mut_ptr(),
                message.0.len(),
                UNKNOWN_ACTION.to_bytes(),
            )
        };
        return 400;
    }
    let mutate = !control && !measure;
    if mutate && !unsafe { orbit_files_storage_claim() } {
        unsafe { copy_text(message.0.as_mut_ptr(), message.0.len(), OP_BUSY.to_bytes()) };
        return 409;
    }
    let result = match bytes {
        b"folder" => unsafe { make_folder(input) }.map(|()| 200),
        b"rename" => unsafe { rename(input) }.map(|()| 200),
        _ if control => unsafe { admission::control(input, action) },
        _ => unsafe { admission::start(input, action) },
    };
    if mutate && !matches!(result, Ok(202)) {
        unsafe { orbit_files_storage_release() };
    }
    match result {
        Ok(status) => status,
        Err((status, error)) => {
            unsafe { copy_text(message.0.as_mut_ptr(), message.0.len(), error.to_bytes()) };
            status
        }
    }
}
