use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::Mutex;

use unrar::error::Code;
use unrar_sys as sys;

use super::*;
use crate::{MAX_ENTRIES, RAR4_SIGNATURE, RAR5_SIGNATURE, is_special_mode};

const HOST_UNIX: u32 = 3;
// Present in the DLL header bundled with unrar_sys 0.5.8.
const UCM_LARGEDICT: u32 = 5;
const ERAR_LARGE_DICT: c_int = 25;
static UNRAR: Mutex<()> = Mutex::new(());

struct Context<'a, 'output> {
    sink: &'a Sink<'output>,
    password: Vec<sys::WCHAR>,
    password_requested: bool,
    writing: bool,
    failure: Option<Failure>,
}

extern "C" fn callback(
    message: sys::UINT,
    user: sys::LPARAM,
    first: sys::LPARAM,
    second: sys::LPARAM,
) -> c_int {
    // The archive borrows this context. The DLL calls it synchronously during
    // open and processing, and buffers remain valid for this call.
    let context = unsafe { &mut *(user as *mut Context<'_, '_>) };
    if let Err(error) = context.sink.poll() {
        context.failure = Some(error);
        return -1;
    }
    match message {
        sys::UCM_PROCESSDATA if context.writing && second > 0 => {
            let bytes = unsafe { std::slice::from_raw_parts(first as *const u8, second as usize) };
            if let Err(error) = context.sink.write(bytes) {
                context.failure = Some(error);
                return -1;
            }
            1
        }
        sys::UCM_NEEDPASSWORDW => {
            context.password_requested = true;
            if context.password.len() <= 1
                || second <= 0
                || context.password.len() > second as usize
            {
                return -1;
            }
            unsafe {
                ptr::copy_nonoverlapping(
                    context.password.as_ptr(),
                    first as *mut sys::WCHAR,
                    context.password.len(),
                );
            }
            1
        }
        sys::UCM_NEEDPASSWORD => {
            context.password_requested = true;
            -1
        }
        sys::UCM_CHANGEVOLUME | sys::UCM_CHANGEVOLUMEW | UCM_LARGEDICT => -1,
        _ => 1,
    }
}

impl Context<'_, '_> {
    fn check(&mut self, code: c_int, encrypted: bool) -> Result<()> {
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        self.sink.poll()?;
        match Code::from(code) {
            Some(Code::Success) => Ok(()),
            Some(Code::MissingPassword | Code::BadPassword) => Err(Failure::Password),
            Some(Code::BadData) if encrypted && self.password_requested => Err(Failure::Password),
            Some(Code::BadData) => Err(Failure::Decoder(CHECKSUM)),
            Some(Code::UnknownFormat) => Err(Failure::Decoder(UNSUPPORTED)),
            Some(Code::NoMemory) => Err(Failure::Decoder(MEMORY)),
            Some(Code::ERead | Code::EOpen) => Err(Failure::Decoder(UNREADABLE)),
            None if code == ERAR_LARGE_DICT => Err(Failure::Decoder(MEMORY)),
            _ => Err(Failure::Decoder(DAMAGED)),
        }
    }
}

struct Handle(*const sys::Handle);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sys::RARCloseArchive(self.0) };
        }
    }
}

fn metadata(header: &sys::HeaderDataEx) -> Result<Entry<'static>> {
    if header.flags & (sys::RHDF_SPLITBEFORE | sys::RHDF_SPLITAFTER) != 0 {
        return Err(Failure::Decoder(MULTIPART));
    }
    let end = header
        .filename_w
        .iter()
        .position(|&unit| unit == 0)
        .filter(|&length| length < header.filename_w.len() - 1)
        .ok_or(Failure::Decoder(DAMAGED))?;
    let path = header.filename_w[..end]
        .iter()
        .map(|&unit| char::from_u32(unit as u32).ok_or(Failure::Decoder(DAMAGED)))
        .collect::<Result<String>>()?;
    let directory = header.flags & sys::RHDF_DIRECTORY != 0;
    let size = u64::from(header.unp_size_high) << 32 | u64::from(header.unp_size);
    Ok(Entry {
        path: path.into(),
        directory,
        size_bytes: if directory { 0 } else { size },
        special: header.redir_type != 0
            || (header.host_os == HOST_UNIX && is_special_mode(header.file_attr)),
        encrypted: header.flags & sys::RHDF_ENCRYPTED != 0,
        crc32: (header.hash_type == sys::RAR_HASH_CRC32).then_some(header.file_crc),
    })
}

pub(super) fn decode(file: &File, password: &str, sink: &Sink<'_>, inspect: bool) -> Result<()> {
    let _guard = UNRAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut signature = [0; 8];
    file.read_exact_at(&mut signature, 0)
        .map_err(|_| Failure::Decoder(UNREADABLE))?;
    if !signature.starts_with(RAR4_SIGNATURE) && signature != RAR5_SIGNATURE {
        return Err(Failure::Decoder("This download is not a rar archive."));
    }
    let (path, _fd_guard) = input_path(file.as_raw_fd());
    let path: Vec<sys::WCHAR> = path.chars().map(|ch| ch as sys::WCHAR).chain([0]).collect();
    let mut context = Context {
        sink,
        password: password
            .chars()
            .map(|ch| ch as sys::WCHAR)
            .chain([0])
            .collect(),
        password_requested: false,
        writing: false,
        failure: None,
    };
    let mut checked = Vec::new();
    let passes = if inspect {
        &[sys::RAR_OM_LIST_INCSPLIT][..]
    } else {
        &[sys::RAR_OM_LIST_INCSPLIT, sys::RAR_OM_EXTRACT][..]
    };
    for &mode in passes {
        let listing = mode != sys::RAR_OM_EXTRACT;
        // /dev/fd can share the original file description's offset.
        (&*file)
            .seek(SeekFrom::Start(0))
            .map_err(|_| Failure::Decoder(UNREADABLE))?;
        let mut options = sys::OpenArchiveDataEx::new(path.as_ptr(), mode);
        options.callback = Some(callback);
        options.user_data = ptr::from_mut(&mut context) as sys::LPARAM;
        let archive = Handle(unsafe { sys::RAROpenArchiveEx(ptr::from_mut(&mut options)) });
        context.check(options.open_result as c_int, context.password_requested)?;
        if archive.0.is_null() {
            return Err(Failure::Decoder(DAMAGED));
        }
        if options.flags & sys::ROADF_VOLUME != 0 {
            return Err(Failure::Decoder(MULTIPART));
        }
        let encrypted_headers = options.flags & sys::ROADF_ENCHEADERS != 0;

        let mut index = 0;
        let mut header = Box::<sys::HeaderDataEx>::default();
        loop {
            sink.poll()?;
            let result = unsafe { sys::RARReadHeaderEx(archive.0, ptr::from_mut(&mut *header)) };
            if result == sys::ERAR_END_ARCHIVE {
                break;
            }
            context.check(result, encrypted_headers)?;
            if index == MAX_ENTRIES {
                return Err(Failure::Decoder(TOO_MANY));
            }
            let entry = metadata(&header)?;
            let encrypted = entry.encrypted;
            let included = if listing {
                let include = sink.check(&entry)?;
                if !inspect {
                    checked.push((entry, include));
                }
                false
            } else {
                let (expected, included) = checked.get(index).ok_or(Failure::Decoder(DAMAGED))?;
                if expected != &entry {
                    return Err(Failure::Decoder(DAMAGED));
                }
                if *included {
                    sink.begin(expected)?;
                }
                *included
            };
            context.writing = included && !checked[index].0.directory;
            let action = if context.writing {
                sys::RAR_TEST
            } else {
                sys::RAR_SKIP
            };
            let result =
                unsafe { sys::RARProcessFile(archive.0, action, ptr::null_mut(), ptr::null_mut()) };
            context.writing = false;
            context.check(result, encrypted)?;
            if included {
                sink.end()?;
            }
            index += 1;
        }
        if !listing && index != checked.len() {
            return Err(Failure::Decoder(DAMAGED));
        }
        if listing {
            sink.finish_checks()?;
            if !checked.iter().any(|(_, included)| *included) {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
fn input_path(fd: RawFd) -> (String, ()) {
    // The public DLL API takes a pathname. Ask the kernel to reopen the
    // verified descriptor even if its original filesystem name has changed.
    let prefix = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    (format!("{prefix}/{fd}"), ())
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
use std::sync::atomic::{AtomicI32, Ordering};

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
static INPUT_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
struct InputGuard;

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
impl Drop for InputGuard {
    fn drop(&mut self) {
        INPUT_FD.store(-1, Ordering::Relaxed);
    }
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
fn input_path(fd: RawFd) -> (String, InputGuard) {
    // The DLL prefix is synthetic on PS5. The private open shim serves only
    // this read-only descriptor and never resolves a filesystem path.
    INPUT_FD.store(fd, Ordering::Relaxed);
    ("/.orbit-unrar-input".into(), InputGuard)
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
#[unsafe(no_mangle)]
extern "C" fn orbit_unrar_input_fd() -> RawFd {
    INPUT_FD.load(Ordering::Relaxed)
}
