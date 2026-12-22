use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use super::fs::{self, DIRECTORY_FLAGS};
use super::writer::{Member, Writer};
use super::*;
use crate::{CATALOG_PASSWORDS, MAX_DEPTH, MAX_PATH_BYTES, is_clutter};

const MARGIN: u64 = 16 * 1024 * 1024;
const REPORT_BYTES: u64 = 4 * 1024 * 1024;
const TOO_LARGE: &str =
    "The archive holds more data than the catalogue lists. Nothing was published.";
const NO_SPACE: &str = "Not enough free space to extract this archive.";
const CLEANUP: &str = "Could not remove an earlier extraction folder.";
const GENERIC: &str = "Could not extract the archive. The downloaded archive was kept.";

#[repr(C)]
pub(super) struct Extraction {
    pub(super) dir: RawFd,
    pub(super) archive: *const c_char,
    pub(super) job_id: *const c_char,
    pub(super) compression: *const c_char,
    pub(super) password: *const c_char,
    pub(super) folder: *const c_char,
    pub(super) expected: i64,
    pub(super) pause: *const AtomicBool,
    pub(super) cancel: *const AtomicBool,
    pub(super) stop: *const AtomicBool,
    pub(super) progress: Option<extern "C" fn(*mut c_void, i64)>,
    pub(super) context: *mut c_void,
    pub(super) output: [u8; 160],
}

impl Extraction {
    pub(super) fn stopped(&self) -> bool {
        [self.pause, self.cancel, self.stop]
            .into_iter()
            .any(|flag| {
                // C supplies live, one-byte atomic_bool flags for the operation.
                unsafe { flag.as_ref() }.is_some_and(|flag| flag.load(Ordering::SeqCst))
            })
    }

    fn poll(&self) -> Result<()> {
        if self.stopped() {
            Err(Failure::Callback(1))
        } else {
            Ok(())
        }
    }

    fn progress(&self, bytes: u64) {
        if let Some(report) = self.progress {
            report(self.context, bytes as i64);
        }
    }

    fn expected(&self) -> u64 {
        self.expected.max(0) as u64
    }

    fn password(&self) -> Result<&str> {
        if self.password.is_null() {
            return Ok("");
        }
        unsafe { CStr::from_ptr(self.password) }
            .to_str()
            .map_err(|_| Failure::Password)
    }

    fn open_archive(&self, inspect: bool) -> Result<File> {
        let open_error = Failure::Decoder("Could not open the downloaded archive.");
        let name = unsafe { CStr::from_ptr(self.archive) };
        if name.is_empty()
            || matches!(name.to_bytes(), b"." | b"..")
            || name.to_bytes().contains(&b'/')
        {
            return Err(open_error);
        }
        let fd = fs::open_at(
            self.dir,
            name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .map_err(|_| open_error)?;
        let stat = fs::metadata(fd.as_raw_fd(), None)
            .map_err(|_| Failure::Decoder("Could not open the downloaded archive."))?;
        if !stat.is_file() || (inspect && stat.links != 1) {
            return Err(Failure::Decoder("Could not open the downloaded archive."));
        }
        Ok(fd.into())
    }

    fn kind(&self) -> &[u8] {
        unsafe { CStr::from_ptr(self.compression) }.to_bytes()
    }
}

pub(super) fn leaf_ok(name: &CStr) -> bool {
    name.to_str().ok().is_some_and(|name| {
        !name.contains(['/', '\\']) && normalize_path(name).as_deref() == Some(name)
    })
}

fn stage_name(id: &CStr) -> io::Result<CString> {
    let id = id.to_str().map_err(|_| io::ErrorKind::InvalidInput)?;
    if id.is_empty()
        || id.len() > 48
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    fs::name(&format!(".orbit-extract-{id}"))
}

pub(super) fn remove_tree(parent: RawFd, name: &CStr, depth: usize) -> io::Result<()> {
    match fs::metadata(parent, Some(name)) {
        Ok(stat) if !stat.is_dir() => return fs::unlink(parent, name, false),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    if depth > MAX_DEPTH + 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let dir = fs::open_at(parent, name, DIRECTORY_FLAGS, 0)?;
    let mut result = Ok(());
    // exFAT directory iteration may skip a name after a preceding name is removed.
    for _ in 0..4 {
        let mut reader = fs::Directory::open(dir.as_raw_fd())?;
        while let Some(child) = reader.next()? {
            remove_tree(dir.as_raw_fd(), child, depth + 1)?;
        }
        result = fs::unlink(parent, name, true);
        if !matches!(&result, Err(error) if error.raw_os_error() == Some(libc::ENOTEMPTY)) {
            break;
        }
    }
    result
}

#[unsafe(no_mangle)]
unsafe extern "C" fn extract_remove_tree(parent: RawFd, name: *const c_char) -> c_int {
    let name = unsafe { CStr::from_ptr(name) };
    if name.is_empty() || name.to_bytes().contains(&b'/') || matches!(name.to_bytes(), b"." | b"..")
    {
        return fs::status_code(Err(io::ErrorKind::InvalidInput.into()));
    }
    fs::status_code(remove_tree(parent, name, 0))
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn extract_discard(parent: RawFd, id: *const c_char) -> c_int {
    fs::status_code(
        stage_name(unsafe { CStr::from_ptr(id) }).and_then(|name| remove_tree(parent, &name, 0)),
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn extract_name_ok(name: *const c_char) -> bool {
    !name.is_null() && leaf_ok(unsafe { CStr::from_ptr(name) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn extract_publish_file(
    from: RawFd,
    source: *const c_char,
    to: RawFd,
    target: *const c_char,
) -> c_int {
    fs::status_code(fs::publish_file(
        from,
        unsafe { CStr::from_ptr(source) },
        to,
        unsafe { CStr::from_ptr(target) },
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn extract_publish_directory(
    from: RawFd,
    source: *const c_char,
    to: RawFd,
    target: *const c_char,
) -> c_int {
    fs::status_code(fs::publish_directory(
        from,
        unsafe { CStr::from_ptr(source) },
        to,
        unsafe { CStr::from_ptr(target) },
    ))
}

static EXTRACTING: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
pub(super) extern "C" fn extract_try_lock() -> bool {
    EXTRACTING
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn extract_unlock() {
    EXTRACTING.store(false, Ordering::Release);
}

fn create_directory(parent: RawFd, name: &CStr) -> io::Result<()> {
    match fs::mkdir(parent, name) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn open_parent(root: RawFd, path: &str) -> io::Result<(OwnedFd, CString)> {
    let mut parent = fs::open_at(root, c".", DIRECTORY_FLAGS, 0)?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let name = fs::name(part)?;
        if parts.peek().is_none() {
            return Ok((parent, name));
        }
        create_directory(parent.as_raw_fd(), &name)?;
        fs::sync(parent.as_raw_fd())?;
        parent = fs::open_at(parent.as_raw_fd(), &name, DIRECTORY_FLAGS, 0)?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

fn regular(parent: RawFd, name: &CStr) -> bool {
    fs::metadata(parent, Some(name)).is_ok_and(|info| info.is_file())
}

fn game_root(stage: RawFd, top: &str) -> Option<(OwnedFd, CString)> {
    let mut parent = fs::open_at(stage, c".", DIRECTORY_FLAGS, 0).ok()?;
    let mut name = fs::name(top).ok()?;
    for _ in 0..MAX_DEPTH {
        let dir = fs::open_at(parent.as_raw_fd(), &name, DIRECTORY_FLAGS, 0).ok()?;
        let raw = dir.as_raw_fd();
        if regular(raw, c"eboot.bin")
            && fs::open_at(raw, c"sce_sys", DIRECTORY_FLAGS, 0).is_ok_and(|sys| {
                regular(sys.as_raw_fd(), c"param.json") || regular(sys.as_raw_fd(), c"param.sfo")
            })
        {
            return Some((parent, name));
        }
        let mut entries = fs::Directory::open(raw).ok()?;
        let child = entries.next().ok()??.to_owned();
        if !leaf_ok(&child) || entries.next().ok()?.is_some() {
            return None;
        }
        parent = dir;
        name = child;
    }
    None
}

fn publish(
    x: &Extraction,
    stage: RawFd,
    staging: &CStr,
    top: &str,
    several: bool,
) -> Result<CString> {
    let root;
    let source;
    let target;
    let (from, directory) = if several {
        source = staging.to_owned();
        target = unsafe { CStr::from_ptr(x.folder) }.to_owned();
        (x.dir, true)
    } else if let Some((parent, name)) = game_root(stage, top) {
        root = parent;
        source = name;
        target = source.clone();
        (root.as_raw_fd(), true)
    } else {
        source = fs::name(top).map_err(|_| Failure::Decoder(GENERIC))?;
        target = source.clone();
        let info = fs::metadata(stage, Some(&source)).map_err(|_| Failure::Decoder(GENERIC))?;
        (stage, info.is_dir())
    };
    if !leaf_ok(&target) || target.to_bytes().len() >= x.output.len() {
        return Err(Failure::Decoder(
            "The archive has no usable top-level name.",
        ));
    }
    let moved = if directory {
        fs::publish_directory(from, &source, x.dir, &target)
    } else {
        fs::publish_file(from, &source, x.dir, &target)
    };
    moved.map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Failure::Output(format!(
                "{} already exists on this drive. Orbit will not overwrite it.",
                target.to_string_lossy()
            ))
        } else {
            Failure::Decoder("Could not move the extracted files into place.")
        }
    })?;
    if !several {
        let _ = remove_tree(x.dir, staging, 0);
    }
    fs::sync(x.dir).map_err(|_| Failure::Decoder(
        "Extracted files are in place, but their directory could not be saved. The archive was kept.",
    ))?;
    Ok(target)
}

struct Staging<'a> {
    x: &'a Extraction,
    stage: RawFd,
    writer: Option<Writer>,
    member: Option<Member>,
    top: String,
    several: bool,
    declared: u64,
    done: u64,
    reported: u64,
}

impl Output for Staging<'_> {
    fn stopped(&self) -> bool {
        self.x.stopped()
    }

    fn check(&mut self, entry: &Entry) -> Result<bool> {
        if entry.path.len() > MAX_PATH_BYTES + 1 {
            return Err(Failure::Decoder(
                "The archive contains a file name Orbit can't store.",
            ));
        }
        let path = normalize_path(&entry.path);
        if path.as_deref().is_some_and(is_clutter) {
            return Ok(false);
        }
        if entry.special {
            return Err(Failure::Decoder(
                "The archive contains links or special files. Orbit extracts only files and folders.",
            ));
        }
        let path = path.ok_or_else(|| {
            let mut limit = entry.path.len().min(80);
            while !entry.path.is_char_boundary(limit) {
                limit -= 1;
            }
            Failure::Output(format!(
                "The archive contains a file name Orbit can't store safely: {}",
                &entry.path[..limit]
            ))
        })?;
        let top = path.split('/').next().unwrap_or_default();
        if self.top.is_empty() {
            self.top = top.to_owned();
        } else if self.top != top {
            self.several = true;
        }
        self.declared = self
            .declared
            .checked_add(entry.size_bytes)
            .filter(|bytes| {
                *bytes <= i64::MAX as u64 && (self.x.expected() == 0 || *bytes <= self.x.expected())
            })
            .ok_or(Failure::Decoder(TOO_LARGE))?;
        Ok(true)
    }

    fn begin(&mut self, entry: &Entry) -> Result<()> {
        let path = normalize_path(&entry.path).ok_or(Failure::Decoder(GENERIC))?;
        if self.member.is_some() {
            return Err(Failure::Decoder(GENERIC));
        }
        if fs::available(self.stage).unwrap_or(0) < entry.size_bytes.saturating_add(MARGIN) {
            return Err(Failure::Decoder(NO_SPACE));
        }
        let (parent, leaf) =
            open_parent(self.stage, &path).map_err(|_| Failure::Decoder(GENERIC))?;
        let raw = parent.as_raw_fd();
        let file = if entry.directory {
            create_directory(raw, &leaf).map_err(|_| Failure::Decoder(GENERIC))?;
            if !fs::metadata(raw, Some(&leaf)).is_ok_and(|info| info.is_dir()) {
                return Err(Failure::Decoder(GENERIC));
            }
            None
        } else {
            Some(
                fs::open_at(
                    raw,
                    &leaf,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                    0o644,
                )
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        Failure::Output(format!("The archive lists {path} more than once."))
                    } else {
                        Failure::Output(format!("Could not create {path}."))
                    }
                })?,
            )
        };
        // All formats finish their preflight before beginning a member. Even an
        // empty file needs a finish message for the sync and close checks.
        if self.writer.is_none() {
            self.writer =
                Some(Writer::start(self.declared.max(1)).map_err(|_| Failure::Decoder(MEMORY))?);
        }
        self.member = Some(Member::new(path, file, parent, entry.size_bytes));
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        let member = self
            .member
            .as_mut()
            .filter(|member| member.file.is_some())
            .ok_or(Failure::Decoder(TOO_LARGE))?;
        if data.len() as u64 > member.size - member.written {
            return Err(Failure::Decoder(TOO_LARGE));
        }
        member
            .write(self.writer.as_ref().ok_or(Failure::Decoder(GENERIC))?, data)
            .ok_or(Failure::Decoder(GENERIC))?;
        if self.done + member.written - self.reported >= REPORT_BYTES {
            self.reported = self.done + member.written;
            self.x.progress(self.reported);
        }
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        let member = self
            .member
            .take()
            .filter(|member| member.written == member.size)
            .ok_or(Failure::Decoder(GENERIC))?;
        self.done += member.written;
        member
            .finish(self.writer.as_ref().ok_or(Failure::Decoder(GENERIC))?)
            .ok_or(Failure::Decoder(GENERIC))
    }
}

fn extract_attempt(x: &Extraction, password: &str) -> Result<CString> {
    let staging =
        stage_name(unsafe { CStr::from_ptr(x.job_id) }).map_err(|_| Failure::Decoder(CLEANUP))?;
    remove_tree(x.dir, &staging, 0).map_err(|_| Failure::Decoder(CLEANUP))?;
    let input = x.open_archive(false)?;
    fs::mkdir(x.dir, &staging)
        .map_err(|_| Failure::Decoder("Could not create the extraction folder."))?;
    let result = (|| {
        let stage = fs::open_at(x.dir, &staging, DIRECTORY_FLAGS, 0)
            .map_err(|_| Failure::Decoder(GENERIC))?;
        let raw = stage.as_raw_fd();
        let mut output = Staging {
            x,
            stage: raw,
            writer: None,
            member: None,
            top: String::new(),
            several: false,
            declared: 0,
            done: 0,
            reported: 0,
        };
        let decoded = catch_unwind(AssertUnwindSafe(|| {
            decode_archive(&input, x.kind(), password, &mut output, false)
        }))
        .unwrap_or(Err(Failure::Decoder(DAMAGED)));
        let Staging {
            top,
            several,
            done,
            writer,
            ..
        } = output;
        if let Some(writer) = writer
            && let Err((error, path)) = writer.finish()
            && !matches!(decoded, Err(Failure::Callback(1)))
        {
            return Err(if error.raw_os_error() == Some(libc::ENOSPC) {
                Failure::Decoder(NO_SPACE)
            } else {
                Failure::Output(format!("Could not write {path}."))
            });
        }
        decoded?;
        if top.is_empty() {
            return Err(Failure::Decoder("The archive is empty."));
        }
        if x.expected() > 0 && x.expected() != done {
            return Err(Failure::Output(format!(
                "The extracted files total {done} bytes, but the catalogue lists {}. Nothing was published.",
                x.expected()
            )));
        }
        x.poll()?;
        fs::sync(raw).map_err(|_| Failure::Decoder(GENERIC))?;
        let name = publish(x, raw, &staging, &top, several)?;
        x.progress(done);
        Ok(name)
    })();
    if result.is_err() && remove_tree(x.dir, &staging, 0).is_err() {
        return Err(Failure::Decoder(CLEANUP));
    }
    result
}

fn common_passwords(custom: &str) -> impl Iterator<Item = &str> {
    CATALOG_PASSWORDS
        .iter()
        .filter_map(|password| password.to_str().ok())
        .filter(move |password| *password != custom)
}

fn extract(x: &Extraction) -> Result<CString> {
    let first = extract_attempt(x, "");
    if !matches!(first, Err(Failure::Password)) {
        return first;
    }
    let custom = x.password()?;
    for password in std::iter::once(custom)
        .filter(|password| !password.is_empty())
        .chain(common_passwords(custom))
    {
        x.poll()?;
        x.progress(0);
        let result = extract_attempt(x, password);
        if !matches!(result, Err(Failure::Password)) {
            return result;
        }
    }
    Err(Failure::Password)
}

struct Inspection<'a> {
    x: &'a Extraction,
    count: usize,
    first: String,
    last: String,
    candidates: Vec<(String, u64)>,
    bytes: u64,
}

impl Output for Inspection<'_> {
    fn stopped(&self) -> bool {
        self.x.stopped()
    }

    fn check(&mut self, entry: &Entry) -> Result<bool> {
        const INVALID: Failure = Failure::Decoder(
            "The archive contains unsafe names, links, special files or invalid sizes. Nothing was extracted.",
        );
        if entry.path.len() > MAX_PATH_BYTES + 1 {
            return Err(INVALID);
        }
        let mut path = normalize_path(&entry.path).ok_or(INVALID)?;
        if is_clutter(&path) {
            return Ok(false);
        }
        if entry.special {
            return Err(INVALID);
        }
        if !entry.directory {
            self.bytes = self
                .bytes
                .checked_add(entry.size_bytes)
                .filter(|&bytes| bytes <= 9_007_199_254_740_991)
                .ok_or(INVALID)?;
            // Lexicographic extrema are sufficient to prove all files share a root.
            path.make_ascii_lowercase();
            if self.count == 0 || path < self.first {
                self.first.clone_from(&path);
            }
            if path > self.last {
                self.last.clone_from(&path);
            }
            self.count += 1;
            if path.ends_with("sce_sys/param.json")
                || path.ends_with("sce_sys/param.sfo")
                || path.ends_with("eboot.bin")
            {
                self.candidates
                    .try_reserve(1)
                    .map_err(|_| Failure::Decoder(MEMORY))?;
                self.candidates.push((path, entry.size_bytes));
            }
        }
        Ok(true)
    }
}

impl Inspection<'_> {
    fn layout(&mut self) -> Result<&'static str> {
        if self.bytes == 0 {
            return Err(Failure::Decoder("The archive is empty."));
        }
        if self.count == 1 {
            let name = &self.first;
            let suffix = name.rsplit_once('.').map(|(_, suffix)| suffix);
            return Ok(match suffix {
                Some("pkg" | "fpkg") => "PKG",
                _ => crate::image_format::ImageFormat::from_filename(name.as_bytes())
                    .map_or("Unknown", |image| image.name().to_str().unwrap()),
            });
        }
        self.candidates.sort_unstable();
        for (index, (name, _)) in self.candidates.iter().enumerate() {
            if index % 1024 == 0 {
                self.x.poll()?;
            }
            let Some(root) = name
                .strip_suffix("sce_sys/param.json")
                .or_else(|| name.strip_suffix("sce_sys/param.sfo"))
            else {
                continue;
            };
            if !(root.is_empty() || root.ends_with('/'))
                || !self.first.starts_with(root)
                || !self.last.starts_with(root)
            {
                continue;
            }
            let boot = format!("{root}eboot.bin");
            if self
                .candidates
                .binary_search_by(|(name, _)| name.cmp(&boot))
                .is_ok_and(|index| self.candidates[index].1 > 0)
            {
                return Ok("Game folder");
            }
        }
        Ok("Unknown")
    }
}

fn inspect(x: &Extraction) -> Result<(u64, &'static str)> {
    let custom = x.password()?;
    for password in std::iter::once(custom).chain(common_passwords(custom)) {
        x.poll()?;
        let mut output = Inspection {
            x,
            count: 0,
            first: String::new(),
            last: String::new(),
            candidates: Vec::new(),
            bytes: 0,
        };
        let input = x.open_archive(true)?;
        match decode_archive(&input, x.kind(), password, &mut output, true) {
            Ok(()) => {
                x.poll()?;
                return Ok((output.bytes, output.layout()?));
            }
            Err(Failure::Password) => {}
            Err(error) => return Err(error),
        }
    }
    Err(Failure::Password)
}

pub(super) unsafe fn copy_text(output: *mut c_char, capacity: usize, text: &[u8]) {
    if capacity != 0 && !output.is_null() {
        let count = text.len().min(capacity - 1);
        unsafe {
            ptr::copy_nonoverlapping(text.as_ptr(), output.cast(), count);
            *output.add(count) = 0;
        }
    }
}

fn report_failure(result: Result<()>, error: *mut c_char, capacity: usize) -> c_int {
    let (code, message) = match &result {
        Ok(()) => (0, ""),
        Err(Failure::Callback(code)) => (*code, ""),
        Err(Failure::Password) => (-2, PASSWORD),
        Err(Failure::Decoder(message)) => (-1, *message),
        Err(Failure::Output(message)) => (-1, message.as_str()),
    };
    unsafe { copy_text(error, capacity, message.as_bytes()) };
    code
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn extract_archive(
    x: *mut Extraction,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let x = unsafe { &mut *x };
    x.output[0] = 0;
    let result =
        catch_unwind(AssertUnwindSafe(|| extract(x))).unwrap_or(Err(Failure::Decoder(GENERIC)));
    let result = result.map(|name| unsafe {
        copy_text(
            x.output.as_mut_ptr().cast(),
            x.output.len(),
            name.to_bytes(),
        )
    });
    report_failure(result, error, capacity)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn inspect_archive(
    x: *const Extraction,
    bytes: *mut i64,
    format: *mut c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    unsafe {
        *bytes = 0;
        *format = 0;
    }
    let x = unsafe { &*x };
    let result =
        catch_unwind(AssertUnwindSafe(|| inspect(x))).unwrap_or(Err(Failure::Decoder(DAMAGED)));
    let result = result.map(|(size, kind)| unsafe {
        *bytes = size as i64;
        copy_text(format, 12, kind.as_bytes())
    });
    report_failure(result, error, capacity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::tests::zip_entries;
    use std::os::unix::fs::symlink;

    fn request(dir: &File, expected: i64) -> Extraction {
        Extraction {
            dir: dir.as_raw_fd(),
            archive: c"game.zip".as_ptr(),
            job_id: c"fixture".as_ptr(),
            compression: c"zip".as_ptr(),
            password: ptr::null(),
            folder: c"Installed".as_ptr(),
            expected,
            pause: ptr::null(),
            cancel: ptr::null(),
            stop: ptr::null(),
            progress: None,
            context: ptr::null_mut(),
            output: [0; 160],
        }
    }

    #[test]
    fn extraction_publishes_only_the_game_root_and_discards_failed_staging() {
        // stages and publishes only the nested game root
        {
            let temp = tempfile::tempdir().unwrap();
            let dir = File::open(temp.path()).unwrap();
            let archive = zip_entries(
                Some("example"),
                &[
                    ("Wrapper/Game/eboot.bin", b"boot"),
                    ("Wrapper/Game/sce_sys/param.json", b"param"),
                ],
            );
            std::fs::write(temp.path().join("game.zip"), archive).unwrap();
            let mut request = request(&dir, 9);
            request.password = c"example".as_ptr();
            assert_eq!(inspect(&request).unwrap(), (9, "Game folder"));
            assert_eq!(extract(&request).unwrap(), c"Game");
            assert_eq!(
                std::fs::read(temp.path().join("Game/eboot.bin")).unwrap(),
                b"boot"
            );
            assert!(!temp.path().join(".orbit-extract-fixture").exists());
            assert!(temp.path().join("game.zip").exists());
        }
        // An unrelated asset outside the game root changes the layout. Alternating
        // parents must all reach disk even with no declared download size.
        {
            let temp = tempfile::tempdir().unwrap();
            let dir = File::open(temp.path()).unwrap();
            let archive = zip_entries(
                None,
                &[
                    ("Game/eboot.bin", b"boot"),
                    ("Game/sce_sys/param.json", b"p"),
                    ("Game/assets/a", b"a"),
                    ("Game/sce_sys/b", b"b"),
                    ("Game/assets/c", b"c"),
                    ("Outside/z", b"z"),
                ],
            );
            std::fs::write(temp.path().join("game.zip"), archive).unwrap();
            let request = request(&dir, 0);
            assert_eq!(inspect(&request).unwrap(), (9, "Unknown"));
            assert_eq!(extract(&request).unwrap(), c"Installed");
            assert_eq!(
                std::fs::read(temp.path().join("Installed/Game/assets/c")).unwrap(),
                b"c"
            );
            assert_eq!(
                std::fs::read(temp.path().join("Installed/Outside/z")).unwrap(),
                b"z"
            );
        }
        // does not replace existing tree and discards failed staging
        {
            let temp = tempfile::tempdir().unwrap();
            let dir = File::open(temp.path()).unwrap();
            std::fs::create_dir(temp.path().join("Installed")).unwrap();
            std::fs::write(temp.path().join("Installed/keep"), b"existing").unwrap();
            let archive = zip_entries(None, &[("first", b"1"), ("second", b"2")]);
            std::fs::write(temp.path().join("game.zip"), archive).unwrap();
            let request = request(&dir, 2);
            assert!(
                matches!(extract(&request), Err(Failure::Output(message)) if message.contains("already exists"))
            );
            assert_eq!(
                std::fs::read(temp.path().join("Installed/keep")).unwrap(),
                b"existing"
            );
            assert!(!temp.path().join(".orbit-extract-fixture").exists());
        }
        // cleanup never follows a staged symlink
        {
            let temp = tempfile::tempdir().unwrap();
            let dir = File::open(temp.path()).unwrap();
            let stage = temp.path().join(".orbit-extract-fixture");
            std::fs::create_dir(&stage).unwrap();
            std::fs::create_dir(temp.path().join("outside")).unwrap();
            std::fs::write(temp.path().join("outside/keep"), b"outside").unwrap();
            symlink(temp.path().join("outside"), stage.join("link")).unwrap();
            remove_tree(dir.as_raw_fd(), c".orbit-extract-fixture", 0).unwrap();
            assert!(!stage.exists());
            assert_eq!(
                std::fs::read(temp.path().join("outside/keep")).unwrap(),
                b"outside"
            );
        }
    }
}
