use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
};

use super::super::fs;

const SAVED_NAME: &[u8] = b"orbit_store.elf";
const MAX_LIST_BYTES: usize = 64 * 1024;
const MAX_LISTS: usize = 18;
const REGULAR_OPEN: libc::c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;

fn cstring(bytes: impl Into<Vec<u8>>) -> CString {
    CString::new(bytes).expect("path components contain no NUL")
}

pub(super) fn concat(first: &[u8], second: &[u8]) -> CString {
    let mut combined = Vec::with_capacity(first.len() + second.len());
    combined.extend_from_slice(first);
    combined.extend_from_slice(second);
    cstring(combined)
}

fn metadata(path: &CStr) -> io::Result<fs::Metadata> {
    fs::metadata(libc::AT_FDCWD, Some(path))
}

pub(super) fn is_dir(path: &CStr) -> bool {
    metadata(path).is_ok_and(|stat| stat.is_dir())
}

pub(super) fn is_file(path: &CStr) -> bool {
    metadata(path).is_ok_and(|stat| stat.is_file())
}

pub(super) fn ensure_dir(path: &CStr) -> io::Result<()> {
    match fs::mkdir(libc::AT_FDCWD, path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if is_dir(path) {
        Ok(())
    } else {
        Err(ErrorKind::NotADirectory.into())
    }
}

pub(super) fn open_regular(path: &CStr, max: usize) -> io::Result<(File, usize)> {
    let fd = fs::open_at(libc::AT_FDCWD, path, REGULAR_OPEN, 0)?;
    let stat = fs::metadata(fd.as_raw_fd(), None)
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    if !stat.is_file() || stat.size < 0 || stat.size as u64 > max as u64 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok((File::from(fd), stat.size as usize))
}

pub(super) fn read_regular(path: &CStr, max: usize) -> io::Result<Vec<u8>> {
    let (mut file, size) = open_regular(path, max)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
    bytes.resize(size, 0);
    file.read_exact(&mut bytes)
        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
    Ok(bytes)
}

pub(super) fn same_content(path: &CStr, bytes: &[u8]) -> io::Result<bool> {
    let stat = match metadata(path) {
        Ok(stat) if stat.is_file() => stat,
        Ok(_) => return Err(ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if stat.size as u64 != bytes.len() as u64 {
        return Ok(false);
    }
    let (mut file, size) = open_regular(path, bytes.len())?;
    if size != bytes.len() {
        return Ok(false);
    }
    let mut buffer = [0; 16 * 1024];
    let mut identical = true;
    for block in bytes.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..block.len()])?;
        identical &= &buffer[..block.len()] == block;
    }
    Ok(identical)
}

fn write_atomic(path: &CStr, bytes: &[u8], mode: u32) -> io::Result<()> {
    let full = path.to_bytes();
    let (parent, name) =
        full.iter()
            .rposition(|&byte| byte == b'/')
            .map_or((b".".as_slice(), full), |index| {
                let parent = if index == 0 {
                    b"/".as_slice()
                } else {
                    &full[..index]
                };
                (parent, &full[index + 1..])
            });
    let parent = fs::open_at(libc::AT_FDCWD, &cstring(parent), fs::DIRECTORY_FLAGS, 0)?;
    let parent = parent.as_raw_fd();
    let pending = concat(name, b".orbit-tmp");
    let name = cstring(name);
    let _ = fs::unlink(parent, &pending, false);
    let file = fs::open_at(
        parent,
        &pending,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        mode,
    )?;
    let saved = (|| {
        let mut file = File::from(file);
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::close(file.into())?;
        fs::rename(parent, &pending, parent, &name)
    })();
    if saved.is_err() {
        let _ = fs::unlink(parent, &pending, false);
    }
    saved
}

/// True when a copy was replaced; false when the existing bytes are current.
pub(super) fn ensure_copy(path: &CStr, bytes: &[u8], mode: u32) -> io::Result<bool> {
    if same_content(path, bytes)? {
        return Ok(false);
    }
    write_atomic(path, bytes, mode)?;
    Ok(true)
}

pub(super) fn lock(path: &CStr) -> io::Result<OwnedFd> {
    let fd = fs::open_at(
        libc::AT_FDCWD,
        path,
        libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW,
        0o600,
    )?;
    if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(fd)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn trim(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let Some(last) = line
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | 0))
    else {
        return &[];
    };
    let line = &line[..=last];
    let first = line
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | 0))
        .unwrap_or(line.len());
    &line[first..]
}

fn orbit_line(line: &[u8]) -> bool {
    trim(line)
        .strip_suffix(SAVED_NAME)
        .is_some_and(|directory| directory.is_empty() || directory.ends_with(b"/"))
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct List {
    pub(super) enabled: bool,
    pub(super) other: usize,
}

fn scan(bytes: &[u8]) -> List {
    let mut result = List::default();
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        if orbit_line(line) {
            result.enabled = true;
        } else if trim(line)
            .first()
            .is_some_and(|byte| !b"!#@".contains(byte))
        {
            result.other += 1;
        }
    }
    result
}

pub(super) fn read_list(path: &CStr) -> io::Result<List> {
    read_regular(path, MAX_LIST_BYTES).map(|bytes| scan(&bytes))
}

fn edit(bytes: &[u8], enable: bool) -> Option<Vec<u8>> {
    if scan(bytes).enabled == enable {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + SAVED_NAME.len() + 2);
    if enable {
        out.extend_from_slice(bytes);
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(SAVED_NAME);
        out.push(b'\n');
    } else {
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            if !orbit_line(line) {
                out.extend_from_slice(line);
            }
        }
    }
    Some(out)
}

pub(super) fn edit_list(path: &CStr, enable: bool, create: bool) -> io::Result<()> {
    let current = match read_regular(path, MAX_LIST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if create && error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if let Some(out) = edit(&current, enable) {
        let mode = metadata(path).map_or(0o644, |stat| stat.mode & 0o777);
        write_atomic(path, &out, mode)?;
    }
    Ok(())
}

fn decimal_one(value: &[u8]) -> bool {
    let offset = value
        .iter()
        .position(|byte| !matches!(byte, b' ' | 9..=13))
        .unwrap_or(value.len());
    let remaining = &value[offset..];
    let remaining = remaining.strip_prefix(b"+").unwrap_or(remaining);
    let digits = remaining.iter().take_while(|byte| byte.is_ascii_digit());
    digits.fold(0u32, |number, byte| {
        number
            .saturating_mul(10)
            .saturating_add(u32::from(byte - b'0'))
    }) == 1
}

fn switch_value(bytes: &[u8]) -> bool {
    const KEY: &[u8] = b"AUTOLOAD_ENABLED=";
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    let text = &bytes[..end];
    text.windows(KEY.len())
        .enumerate()
        .rfind(|(offset, candidate)| {
            *candidate == KEY && (*offset == 0 || text[*offset - 1] == b'\n')
        })
        .is_some_and(|(offset, _)| decimal_one(&text[offset + KEY.len()..]))
}

pub(super) fn switch_on(path: &CStr) -> bool {
    read_regular(path, MAX_LIST_BYTES).is_ok_and(|bytes| switch_value(&bytes))
}

pub(super) fn autoload_lists(root: &CStr) -> Vec<CString> {
    let bases = [
        b"/data".as_slice(),
        b"/mnt/usb0",
        b"/mnt/usb1",
        b"/mnt/usb2",
        b"/mnt/usb3",
        b"/mnt/usb4",
        b"/mnt/usb5",
        b"/mnt/usb6",
        b"/mnt/usb7",
    ];
    let mut lists = Vec::new();
    for base in bases {
        let base = concat(root.to_bytes(), base);
        let Ok(fd) = fs::open_at(libc::AT_FDCWD, &base, libc::O_RDONLY | libc::O_DIRECTORY, 0)
        else {
            continue;
        };
        let Ok(mut dir) = fs::Directory::open(fd.as_raw_fd()) else {
            continue;
        };
        while let Ok(Some(entry)) = dir.next() {
            if entry != c"ps5_autoloader" && !entry.to_bytes().starts_with(b"ps5_autoloader_") {
                continue;
            }
            let mut suffix = vec![b'/'];
            suffix.extend_from_slice(entry.to_bytes());
            let folder = concat(base.to_bytes(), &suffix);
            if !is_dir(&folder) {
                continue;
            }
            let list = concat(folder.to_bytes(), b"/autoload.txt");
            if is_file(&list) {
                lists.push(list);
                if lists.len() == MAX_LISTS {
                    lists.sort_unstable();
                    return lists;
                }
            }
        }
    }
    lists.sort_unstable();
    lists
}

pub(super) fn beside(list: &CStr) -> CString {
    let path = list.to_bytes();
    let separator = path
        .iter()
        .rposition(|&byte| byte == b'/')
        .expect("autoload list has a parent");
    concat(&path[..=separator], SAVED_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    };

    #[test]
    fn preserves_directives_line_endings_and_unrelated_payloads() {
        let old = b"#! notes\r\n!2000\n@options\ncustom/test.elf";
        assert_eq!(
            scan(old),
            List {
                enabled: false,
                other: 1
            }
        );
        let enabled = edit(old, true).unwrap();
        assert_eq!(enabled, [old.as_slice(), b"\norbit_store.elf\n"].concat());
        assert!(edit(&enabled, true).is_none());
        assert_eq!(
            edit(b"# hint\r\n  /custom/orbit_store.elf\r\nother.elf\n", false).unwrap(),
            b"# hint\r\nother.elf\n"
        );
    }

    #[test]
    fn uses_only_the_final_switch_at_the_start_of_a_line() {
        assert!(switch_value(
            b"#AUTOLOAD_ENABLED=0\nAUTOLOAD_ENABLED=0\nAUTOLOAD_ENABLED= +01 # on"
        ));
        assert!(!switch_value(b"AUTOLOAD_ENABLED=1\nAUTOLOAD_ENABLED=0\n"));
        assert!(!switch_value(b"\0AUTOLOAD_ENABLED=1\n"));
        assert!(!switch_value(b" AUTOLOAD_ENABLED=1"));
    }

    #[test]
    fn discovers_only_existing_lists_and_preserves_their_modes() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = cstring(temp.path().as_os_str().as_bytes());
        let parent = temp.path().join("data");
        let first = parent.join("ps5_autoloader");
        let second = parent.join("ps5_autoloader_x");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let target = first.join("autoload.txt");
        std::fs::write(&target, b"# existing\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let missing = cstring(second.join("autoload.txt").as_os_str().as_bytes());
        assert!(edit_list(&missing, true, false).is_err());
        symlink(&target, second.join("autoload.txt")).unwrap();
        assert!(read_regular(&missing, MAX_LIST_BYTES).is_err());
        let lists = autoload_lists(&prefix);
        assert_eq!(lists.len(), 1);
        edit_list(&lists[0], true, false).unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"# existing\norbit_store.elf\n"
        );
        assert_eq!(
            std::fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}
