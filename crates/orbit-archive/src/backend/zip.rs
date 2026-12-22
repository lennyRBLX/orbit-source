use std::os::fd::AsRawFd;
use std::ptr;

use super::*;
use crate::MAX_ENTRIES;

#[repr(C)]
struct Archive {
    _opaque: [u8; 0],
}

#[repr(C)]
struct Header {
    _opaque: [u8; 0],
}

#[cfg_attr(test, link(name = "archive"))]
unsafe extern "C" {
    fn archive_read_new() -> *mut Archive;
    fn archive_read_support_format_zip_seekable(archive: *mut Archive) -> c_int;
    fn archive_read_add_passphrase(archive: *mut Archive, password: *const c_char) -> c_int;
    fn archive_read_open_fd(archive: *mut Archive, fd: c_int, block_size: usize) -> c_int;
    fn archive_read_next_header(archive: *mut Archive, entry: *mut *mut Header) -> c_int;
    fn archive_read_data(archive: *mut Archive, buffer: *mut c_void, len: usize) -> isize;
    fn archive_read_free(archive: *mut Archive) -> c_int;
    fn archive_error_string(archive: *mut Archive) -> *const c_char;
    fn archive_entry_pathname_utf8(entry: *mut Header) -> *const c_char;
    fn archive_entry_pathname(entry: *mut Header) -> *const c_char;
    fn archive_entry_size_is_set(entry: *mut Header) -> c_int;
    fn archive_entry_size(entry: *mut Header) -> i64;
    fn archive_entry_filetype(entry: *mut Header) -> libc::mode_t;
    fn archive_entry_symlink(entry: *mut Header) -> *const c_char;
    fn archive_entry_hardlink(entry: *mut Header) -> *const c_char;
    fn archive_entry_is_encrypted(entry: *mut Header) -> c_int;
}

struct Reader(*mut Archive);

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe { archive_read_free(self.0) };
    }
}

impl Reader {
    fn open(file: &File, password: &CStr) -> Result<Self> {
        (&*file)
            .rewind()
            .map_err(|_| Failure::Decoder(UNREADABLE))?;
        let archive = unsafe { archive_read_new() };
        if archive.is_null() {
            return Err(Failure::Decoder(MEMORY));
        }
        let reader = Self(archive);
        if unsafe { archive_read_support_format_zip_seekable(archive) } != 0
            || (!password.is_empty()
                && unsafe { archive_read_add_passphrase(archive, password.as_ptr()) } != 0)
            || unsafe { archive_read_open_fd(archive, file.as_raw_fd(), 64 * 1024) } != 0
        {
            return Err(reader.failure());
        }
        Ok(reader)
    }

    fn failure(&self) -> Failure {
        let error = unsafe { archive_error_string(self.0) };
        if !error.is_null() {
            let message = unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .to_ascii_lowercase();
            if message.contains("passphrase") || message.contains("password") {
                return Failure::Password;
            }
            if message.contains("crc") {
                return Failure::Decoder(CHECKSUM);
            }
            if message.contains("unsupported") {
                return Failure::Decoder(UNSUPPORTED);
            }
        }
        Failure::Decoder(DAMAGED)
    }

    fn next(&self) -> Result<Option<Entry<'static>>> {
        let mut header = ptr::null_mut();
        match unsafe { archive_read_next_header(self.0, &mut header) } {
            1 => return Ok(None), // ARCHIVE_EOF
            0 | -20 => {}         // ARCHIVE_OK or a name conversion warning
            _ => return Err(self.failure()),
        }
        unsafe {
            let mut name = archive_entry_pathname_utf8(header);
            if name.is_null() {
                name = archive_entry_pathname(header);
            }
            if name.is_null() {
                return Err(Failure::Decoder(DAMAGED));
            }
            let path = CStr::from_ptr(name)
                .to_str()
                .map_err(|_| Failure::Decoder(DAMAGED))?;
            let file_type = archive_entry_filetype(header);
            let directory = file_type == libc::S_IFDIR;
            let size = if directory {
                0
            } else {
                if archive_entry_size_is_set(header) == 0 {
                    return Err(Failure::Decoder(DAMAGED));
                }
                u64::try_from(archive_entry_size(header)).map_err(|_| Failure::Decoder(DAMAGED))?
            };
            Ok(Some(Entry {
                path: std::borrow::Cow::Owned(path.to_owned()),
                size_bytes: size,
                directory,
                special: !matches!(file_type, libc::S_IFDIR | libc::S_IFREG)
                    || !archive_entry_symlink(header).is_null()
                    || !archive_entry_hardlink(header).is_null(),
                encrypted: archive_entry_is_encrypted(header) != 0,
                crc32: None,
            }))
        }
    }
}

pub(super) fn decode(file: &File, password: &str, sink: &Sink<'_>, inspect: bool) -> Result<()> {
    let mut signature = [0; 4];
    file.read_exact_at(&mut signature, 0)
        .map_err(|_| Failure::Decoder(UNREADABLE))?;
    match &signature {
        b"PK\x03\x04" | b"PK\x05\x06" => {}
        b"PK\x07\x08" => return Err(Failure::Decoder(MULTIPART)),
        _ => {
            return Err(Failure::Decoder(
                "This download is not a readable zip archive.",
            ));
        }
    }
    let password = CString::new(password).map_err(|_| Failure::Password)?;
    let reader = Reader::open(file, &password)?;
    let mut checked = Vec::new();
    let mut count = 0;
    loop {
        sink.poll()?;
        let Some(entry) = reader.next()? else { break };
        if count == MAX_ENTRIES {
            return Err(Failure::Decoder(TOO_MANY));
        }
        count += 1;
        let included = sink.check(&entry)?;
        if !inspect {
            checked.push((entry, included));
        }
    }
    drop(reader);
    sink.finish_checks()?;

    if inspect || !checked.iter().any(|(_, included)| *included) {
        return Ok(());
    }
    let reader = Reader::open(file, &password)?;
    let mut buffer = vec![0; 64 * 1024];
    for (expected, included) in checked {
        sink.poll()?;
        let entry = reader.next()?.ok_or(Failure::Decoder(DAMAGED))?;
        if entry != expected {
            return Err(Failure::Decoder(DAMAGED));
        }
        if !included {
            continue;
        }
        sink.begin(&entry)?;
        if !entry.directory {
            loop {
                sink.poll()?;
                let read = unsafe {
                    archive_read_data(reader.0, buffer.as_mut_ptr().cast(), buffer.len())
                };
                if read < 0 {
                    return Err(reader.failure());
                }
                if read == 0 {
                    break;
                }
                sink.write(&buffer[..read as usize])?;
            }
        }
        sink.end()?;
    }
    if reader.next()?.is_some() {
        return Err(Failure::Decoder(DAMAGED));
    }
    Ok(())
}
