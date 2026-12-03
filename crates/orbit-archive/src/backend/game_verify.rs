use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    ops::Range,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    ptr,
};

use sha2::{Digest, Sha256};

use super::{
    extract::copy_text,
    fs,
    json::{self, Json},
    library_verify::{Identity, cancelled as native_cancelled, stat},
    remote_release::hex,
};

const PATH_LIMIT: usize = 768;
const ISSUE_LIMIT: usize = 256;
const ENTRY_LIMIT: usize = 100_000;
const SCRIPT_LIMIT: usize = 1024 * 1024;
const TEXT_LIMIT: usize = 16 * SCRIPT_LIMIT;
const OPEN_MODE: c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
const CREATE_MODE: c_int = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;

const CHECK_ERROR: &[u8] = b"The game folder could not be checked.";
const STALE_ERROR: &[u8] =
    b"The game folder changed or its check is incomplete. Verify it again before repairing.";
const REPAIR_ERROR: &[u8] =
    b"Some repairs could not finish. Check the game again; configuration backups were kept.";

struct Edit {
    range: Range<usize>,
    replacement: CString,
}

struct Script {
    text: Vec<u8>,
    edits: Vec<Edit>,
}

struct Change {
    path: CString,
    stamp: Identity,
    mode: u32,
    script: Option<Script>,
}

enum Detail {
    None,
    Mode(u32),
    Reference(CString),
    Replacement(CString, CString),
}

struct Issue {
    kind: &'static CStr,
    path: CString,
    detail: Detail,
    repairable: bool,
}

struct Report {
    issues: Vec<Issue>,
    fixes: usize,
    warnings: usize,
    entries: usize,
    complete: bool,
    token: CString,
}

impl Report {
    fn can_repair(&self) -> bool {
        self.complete && self.fixes != 0
    }

    fn json(&self) -> *mut Json {
        let report = unsafe { json::cJSON_CreateObject() };
        let issues = unsafe { json::cJSON_AddArrayToObject(report, c"issues".as_ptr()) };
        if issues.is_null() {
            unsafe { json::cJSON_Delete(report) };
            return ptr::null_mut();
        }
        for issue in &self.issues {
            let item = unsafe { json::cJSON_CreateObject() };
            if unsafe { json::cJSON_AddItemToArray(issues, item) } == 0 {
                unsafe {
                    json::cJSON_Delete(item);
                    json::cJSON_Delete(report);
                }
                return ptr::null_mut();
            }
            unsafe {
                json::add_text(item, c"kind", issue.kind);
                json::add_text(item, c"path", &issue.path);
                json::cJSON_AddBoolToObject(item, c"repairable".as_ptr(), issue.repairable.into());
                match &issue.detail {
                    Detail::None => {}
                    Detail::Mode(mode) => {
                        let mode = CString::new(format!("{mode:04o}")).expect("octal mode");
                        json::add_text(item, c"mode", &mode);
                    }
                    Detail::Reference(reference) => json::add_text(item, c"reference", reference),
                    Detail::Replacement(reference, replacement) => {
                        json::add_text(item, c"reference", reference);
                        json::add_text(item, c"replacement", replacement);
                    }
                }
            }
        }
        unsafe {
            json::add_text(report, c"token", &self.token);
            json::cJSON_AddNumberToObject(report, c"checkedFiles".as_ptr(), self.entries as f64);
            json::cJSON_AddNumberToObject(report, c"fixCount".as_ptr(), self.fixes as f64);
            json::cJSON_AddNumberToObject(report, c"warningCount".as_ptr(), self.warnings as f64);
            json::cJSON_AddBoolToObject(report, c"complete".as_ptr(), self.complete.into());
            json::cJSON_AddBoolToObject(report, c"canRepair".as_ptr(), self.can_repair().into());
        }
        report
    }
}

struct Inspection {
    device: u64,
    changes: Vec<Change>,
    report: Report,
}

struct Check<'a> {
    root: RawFd,
    device: u64,
    cancelled: &'a dyn Fn() -> bool,
    hash: Sha256,
    issues: Vec<Issue>,
    changes: Vec<Change>,
    entries: usize,
    fixes: usize,
    warnings: usize,
    lookups: usize,
    names: usize,
    bytes: usize,
    incomplete: bool,
}

fn valid_path(path: &[u8]) -> bool {
    path.len() < PATH_LIMIT
        && !path.iter().any(|byte| matches!(byte, 0..=31 | 127 | b'\\'))
        && path
            .split(|&byte| byte == b'/')
            .all(|part| !matches!(part, b"" | b"." | b".."))
}

fn cstring(bytes: impl Into<Vec<u8>>) -> CString {
    CString::new(bytes).expect("filesystem name or checked literal has no NUL")
}

fn join(prefix: &[u8], leaf: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(prefix.len() + 1 + leaf.len());
    if !prefix.is_empty() {
        path.extend_from_slice(prefix);
        path.push(b'/');
    }
    path.extend_from_slice(leaf);
    path
}

fn suffix(name: &[u8], extension: &[u8]) -> bool {
    name.len() >= extension.len()
        && name[name.len() - extension.len()..].eq_ignore_ascii_case(extension)
}

fn executable(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"eboot.bin")
        || [b".prx".as_slice(), b".sprx", b".elf", b".self"]
            .iter()
            .any(|extension| suffix(name, extension))
}

fn reference(name: &[u8]) -> bool {
    [
        b".bin".as_slice(),
        b".prx",
        b".sprx",
        b".elf",
        b".self",
        b".lua",
        b".iso",
        b".cue",
    ]
    .iter()
    .any(|extension| suffix(name, extension))
}

fn open_directory(dir: RawFd, name: &CStr, device: u64) -> io::Result<OwnedFd> {
    let output = fs::open_at(dir, name, fs::DIRECTORY_FLAGS, 0)?;
    if stat(output.as_raw_fd(), None)?.device != device {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(output)
}

fn parent(root: RawFd, path: &CStr, device: u64) -> io::Result<(OwnedFd, CString)> {
    let mut dir = open_directory(root, c".", device)?;
    if path == c"." {
        return Ok((dir, c".".to_owned()));
    }
    if !valid_path(path.to_bytes()) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut components = path.to_bytes().split(|&byte| byte == b'/');
    let leaf = components.next_back().expect("validated path has a leaf");
    for name in components {
        dir = open_directory(dir.as_raw_fd(), &cstring(name), device)?;
    }
    Ok((dir, cstring(leaf)))
}

#[derive(PartialEq, Eq)]
enum Match {
    Missing,
    Ambiguous,
    Found(Vec<u8>),
}

impl Check<'_> {
    fn issue(
        &mut self,
        kind: &'static CStr,
        path: &CStr,
        repairable: bool,
        detail: Detail,
    ) -> bool {
        if self.issues.len() >= ISSUE_LIMIT || self.issues.try_reserve(1).is_err() {
            self.incomplete = true;
            return false;
        }
        self.fixes += usize::from(repairable);
        self.warnings += usize::from(!repairable);
        self.issues.push(Issue {
            kind,
            path: path.to_owned(),
            detail,
            repairable,
        });
        true
    }

    fn change(&mut self, path: &CStr, stamp: Identity) -> Option<usize> {
        if let Some(index) = self
            .changes
            .iter()
            .position(|change| change.path.as_c_str() == path)
        {
            return Some(index);
        }
        if self.changes.len() >= ISSUE_LIMIT || self.changes.try_reserve(1).is_err() {
            self.incomplete = true;
            return None;
        }
        let index = self.changes.len();
        self.changes.push(Change {
            path: path.to_owned(),
            stamp,
            mode: stamp.mode & 0o777,
            script: None,
        });
        Some(index)
    }

    fn directory_names(&mut self, dir: RawFd) -> io::Result<Vec<CString>> {
        let mut list = fs::Directory::open(dir)?;
        let mut entries = Vec::new();
        while let Some(name) = list.next()? {
            if (self.cancelled)() {
                return Err(ErrorKind::Interrupted.into());
            }
            if name.to_bytes().starts_with(b".orbit-repair-") {
                continue;
            }
            self.entries += 1;
            if self.entries > ENTRY_LIMIT || entries.try_reserve(1).is_err() {
                self.incomplete = true;
                break;
            }
            entries.push(name.to_owned());
        }
        entries.sort_unstable();
        Ok(entries)
    }

    fn walk(&mut self, dir: RawFd, prefix: &[u8], depth: usize) -> io::Result<()> {
        if depth > 48 || (self.cancelled)() {
            return Err(ErrorKind::Interrupted.into());
        }
        for name in self.directory_names(dir)? {
            if (self.cancelled)() {
                return Err(ErrorKind::Interrupted.into());
            }
            let path = join(prefix, name.to_bytes());
            if path.len() >= PATH_LIMIT {
                self.incomplete = true;
                continue;
            }
            let path = cstring(path);
            let Ok(stamp) = stat(dir, Some(&name)) else {
                self.incomplete = true;
                continue;
            };
            if stamp.device != self.device
                || !(stamp.is_file() || stamp.is_dir())
                || (stamp.is_file() && stamp.links > 1)
            {
                self.issue(c"unsupported-entry", &path, false, Detail::None);
                continue;
            }
            let encoded = format!(
                "{}:{}:{}:{}:{}:{}\0",
                stamp.device,
                stamp.inode,
                stamp.mode,
                stamp.size as u64,
                stamp.modified_seconds,
                stamp.modified_nanoseconds
            );
            self.hash.update(path.to_bytes_with_nul());
            self.hash.update(encoded.as_bytes());
            let needed = if stamp.is_dir() || executable(name.to_bytes()) {
                0o755
            } else {
                0o644
            };
            if stamp.mode & needed != needed
                && let Some(index) = self.change(&path, stamp)
            {
                let change = &mut self.changes[index];
                change.mode |= needed;
                let mode = change.mode;
                self.issue(c"permissions", &path, true, Detail::Mode(mode));
            }
            if stamp.is_dir() {
                let walked = open_directory(dir, &name, self.device)
                    .and_then(|child| self.walk(child.as_raw_fd(), path.to_bytes(), depth + 1));
                if walked.is_err() {
                    self.incomplete = true;
                }
            } else if suffix(name.to_bytes(), b".lua") {
                self.lua(dir, &name, &path, stamp);
            }
        }
        Ok(())
    }

    fn find_name(&mut self, dir: RawFd, part: &[u8]) -> io::Result<Match> {
        let mut names = fs::Directory::open(dir)?;
        let mut exact = None;
        let mut folded = None;
        let mut matches = 0;
        while let Some(name) = names.next()? {
            if (self.cancelled)() {
                return Err(ErrorKind::Interrupted.into());
            }
            self.names += 1;
            if self.names > 1_000_000 {
                self.incomplete = true;
                break;
            }
            let name = name.to_bytes();
            if name == part {
                exact = Some(name.to_vec());
            } else if name.eq_ignore_ascii_case(part) {
                matches += 1;
                folded = Some(name.to_vec());
            }
        }
        Ok(if let Some(exact) = exact {
            Match::Found(exact)
        } else if matches > 1 {
            Match::Ambiguous
        } else if let Some(folded) = folded {
            Match::Found(folded)
        } else {
            Match::Missing
        })
    }

    fn resolve(&mut self, path: &[u8]) -> Match {
        if !valid_path(path) {
            return Match::Missing;
        }
        self.lookups += 1;
        if self.lookups > 10_000 {
            self.incomplete = true;
            return Match::Missing;
        }
        let Ok(mut dir) = open_directory(self.root, c".", self.device) else {
            return Match::Missing;
        };
        let mut actual = Vec::new();
        let mut parts = path.split(|&byte| byte == b'/').peekable();
        while let Some(part) = parts.next() {
            let name = match self.find_name(dir.as_raw_fd(), part) {
                Ok(Match::Found(name)) => cstring(name),
                Ok(other) => return other,
                Err(_) => {
                    self.incomplete = true;
                    return Match::Missing;
                }
            };
            let Ok(stamp) = stat(dir.as_raw_fd(), Some(&name)) else {
                return Match::Missing;
            };
            if stamp.device != self.device || actual.len() + name.count_bytes() + 2 >= PATH_LIMIT {
                return Match::Missing;
            }
            actual = join(&actual, name.to_bytes());
            if parts.peek().is_none() {
                return if stamp.is_file() {
                    Match::Found(actual)
                } else {
                    Match::Missing
                };
            }
            if !stamp.is_dir() {
                return Match::Missing;
            }
            let Ok(next) = open_directory(dir.as_raw_fd(), &name, self.device) else {
                return Match::Missing;
            };
            dir = next;
        }
        Match::Missing
    }

    fn correction(&mut self, path: &CStr, containing: &[u8], original: &[u8]) -> Option<CString> {
        let plain = original.strip_prefix(b"./").unwrap_or(original);
        if !valid_path(plain) {
            self.issue(c"unsupported-reference", path, false, Detail::None);
            return None;
        }
        let root = self.resolve(plain);
        let local = join(containing, plain);
        let nearby = if containing.is_empty() || local.len() >= PATH_LIMIT {
            Match::Missing
        } else {
            self.resolve(&local)
        };
        if matches!(&root, Match::Found(name) if name == plain)
            || matches!(&nearby, Match::Found(name) if name == &local)
        {
            return None;
        }
        if root == Match::Ambiguous
            || nearby == Match::Ambiguous
            || matches!((&root, &nearby), (Match::Found(a), Match::Found(b)) if a != b)
        {
            self.issue(c"ambiguous-reference", path, false, Detail::None);
            return None;
        }
        let target = match (root, nearby) {
            (Match::Found(name), _) => Some(name),
            (_, Match::Found(name)) => name
                .strip_prefix(containing)
                .and_then(|relative| relative.strip_prefix(b"/"))
                .map(<[u8]>::to_vec),
            _ => None,
        };
        let Some(mut target) = target else {
            self.issue(
                c"missing-reference",
                path,
                false,
                Detail::Reference(cstring(original)),
            );
            return None;
        };
        if plain.len() != original.len() {
            target.splice(..0, b"./".iter().copied());
        }
        (target != original).then(|| cstring(target))
    }

    fn lua(&mut self, dir: RawFd, name: &CStr, path: &CStr, stamp: Identity) {
        if stamp.size <= 0 {
            return;
        }
        let length = stamp.size as usize;
        if length > SCRIPT_LIMIT || self.bytes + length > TEXT_LIMIT {
            self.incomplete = true;
            return;
        }
        let mut text = Vec::new();
        let checked: io::Result<bool> =
            (|| {
                let fd = fs::open_at(dir, name, OPEN_MODE, 0)?;
                if stamp.links != 1 || stat(fd.as_raw_fd(), None)? != stamp {
                    return Err(ErrorKind::InvalidData.into());
                }
                text.try_reserve_exact(length).map_err(io::Error::other)?;
                let file = File::from(fd);
                (&file).take(length as u64).read_to_end(&mut text)?;
                Ok(text.len() == length
                    && stat(file.as_raw_fd(), None)? == stamp
                    && !text.contains(&0))
            })();
        self.bytes += text.len();
        if !matches!(checked, Ok(true)) {
            self.incomplete = true;
            return;
        }
        self.hash.update(&text);
        let containing = match path.to_bytes().iter().rposition(|&byte| byte == b'/') {
            Some(index) => &path.to_bytes()[..index],
            None => &[],
        };
        let mut target = None;
        let mut edits = Vec::new();
        for range in Literals::new(&text) {
            if (self.cancelled)() {
                self.incomplete = true;
                break;
            }
            let original = &text[range.clone()];
            if original.len() >= PATH_LIMIT || !reference(original) {
                continue;
            }
            let Some(replacement) = self.correction(path, containing, original) else {
                continue;
            };
            let Some(index) = target.or_else(|| self.change(path, stamp)) else {
                break;
            };
            target = Some(index);
            if edits.try_reserve(1).is_err() {
                self.incomplete = true;
                break;
            }
            if !self.issue(
                c"filename-case",
                path,
                true,
                Detail::Replacement(cstring(original), replacement.clone()),
            ) {
                break;
            }
            edits.push(Edit { range, replacement });
        }
        if let Some(index) = target
            && !edits.is_empty()
        {
            self.changes[index].script = Some(Script { text, edits });
        }
    }
}

struct Literals<'a> {
    text: &'a [u8],
    offset: usize,
}

impl<'a> Literals<'a> {
    fn new(text: &'a [u8]) -> Self {
        Self { text, offset: 0 }
    }
}

fn long_string(text: &[u8], position: usize) -> Option<usize> {
    let content = text.get(position..)?.strip_prefix(b"[")?;
    let equals = content.iter().take_while(|&&byte| byte == b'=').count();
    if content.get(equals) != Some(&b'[') {
        return None;
    }
    let body = position + equals + 2;
    for (index, &byte) in text.iter().enumerate().skip(body) {
        if byte == b']'
            && let Some(close) = text.get(index + 1..index + 1 + equals + 1)
            && close[equals] == b']'
            && close[..equals].iter().all(|&byte| byte == b'=')
        {
            return Some(index + equals + 2);
        }
    }
    Some(text.len())
}

impl Iterator for Literals<'_> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Self::Item> {
        let text = self.text;
        while let Some(&byte) = text.get(self.offset) {
            let start = self.offset;
            if text[start..].starts_with(b"--") {
                self.offset = long_string(text, start + 2).unwrap_or_else(|| {
                    text[start..]
                        .iter()
                        .position(|&byte| byte == b'\n')
                        .map_or(text.len(), |line| start + line + 1)
                });
                continue;
            }
            if let Some(end) = long_string(text, start) {
                self.offset = end;
                continue;
            }
            self.offset += 1;
            if !matches!(byte, b'\'' | b'"') {
                continue;
            }
            let mut escaped = false;
            let from = self.offset;
            while let Some(&next) = text.get(self.offset) {
                let index = self.offset;
                self.offset += 1;
                if next == byte && !escaped {
                    return Some(from..index);
                }
                if next == b'\n' || next == byte {
                    break;
                }
                if next == b'\\' {
                    escaped = true;
                    self.offset += 1;
                }
            }
        }
        None
    }
}

fn inspect(root: RawFd, cancelled: &dyn Fn() -> bool) -> io::Result<Inspection> {
    let root_stamp = stat(root, None)?;
    if !root_stamp.is_dir() {
        return Err(ErrorKind::NotADirectory.into());
    }
    let mut check = Check {
        root,
        device: root_stamp.device,
        cancelled,
        hash: Sha256::new(),
        issues: Vec::new(),
        changes: Vec::new(),
        entries: 0,
        fixes: 0,
        warnings: 0,
        lookups: 0,
        names: 0,
        bytes: 0,
        incomplete: false,
    };
    check
        .hash
        .update((root_stamp.mode as libc::mode_t).to_ne_bytes());
    if root_stamp.mode & 0o755 != 0o755
        && let Some(index) = check.change(c".", root_stamp)
    {
        check.changes[index].mode |= 0o755;
        check.issue(c"permissions", c".", true, Detail::Mode(0o755));
    }
    if check.walk(root, b"", 0).is_err() {
        check.incomplete = true;
    }
    let mut token = Vec::with_capacity(64);
    hex(check.hash.finalize(), &mut token);
    Ok(Inspection {
        device: root_stamp.device,
        changes: check.changes,
        report: Report {
            issues: check.issues,
            fixes: check.fixes,
            warnings: check.warnings,
            entries: check.entries,
            complete: !check.incomplete && !cancelled(),
            token: cstring(token),
        },
    })
}

fn unchanged(fd: RawFd, name: Option<&CStr>, stamp: Identity) -> io::Result<()> {
    if stat(fd, name)? != stamp {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn chmod(fd: RawFd, mode: u32) -> io::Result<()> {
    if unsafe { libc::fchmod(fd, mode as libc::mode_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn checkpoint(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn verify_source(mut from: &File, original: &[u8], cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    let mut buffer = [0; 4096];
    for chunk in original.chunks(buffer.len()) {
        checkpoint(cancelled)?;
        from.read_exact(&mut buffer[..chunk.len()])?;
        if buffer[..chunk.len()] != *chunk {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

fn backup(dir: RawFd, name: &CStr, text: &[u8]) -> io::Result<()> {
    let fd = fs::open_at(dir, name, CREATE_MODE, 0o600)?;
    let saved = (|| {
        let mut file = File::from(fd);
        file.write_all(text)?;
        file.sync_all()?;
        fs::close(file.into())
    })();
    if saved.is_err() {
        let _ = fs::unlink(dir, name, false);
    }
    saved
}

fn rewrite(
    dir: RawFd,
    name: &CStr,
    from: &File,
    change: &Change,
    script: &Script,
    staging: &str,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    verify_source(from, &script.text, cancelled)?;
    checkpoint(cancelled)?;
    unchanged(dir, Some(name), change.stamp)?;
    let saved = cstring(format!("{staging}.bak"));
    backup(dir, &saved, &script.text)?;
    let temp = cstring(format!("{staging}.tmp"));
    let fd = fs::open_at(dir, &temp, CREATE_MODE, 0o600)?;
    let created = stat(fd.as_raw_fd(), None)?;
    let result = (|| {
        let mut file = File::from(fd);
        let mut previous = 0;
        for edit in &script.edits {
            checkpoint(cancelled)?;
            file.write_all(&script.text[previous..edit.range.start])?;
            file.write_all(edit.replacement.to_bytes())?;
            previous = edit.range.end;
        }
        file.write_all(&script.text[previous..])?;
        chmod(file.as_raw_fd(), change.mode)?;
        file.sync_all()?;
        let staged = stat(file.as_raw_fd(), None)?;
        fs::close(file.into())?;
        checkpoint(cancelled)?;
        unchanged(dir, Some(name), change.stamp)?;
        unchanged(dir, Some(&temp), staged)?;
        fs::rename(dir, &temp, dir, name)?;
        fs::sync(dir)
    })();
    if result.is_err()
        && stat(dir, Some(&temp))
            .is_ok_and(|named| named.device == created.device && named.inode == created.inode)
    {
        let _ = fs::unlink(dir, &temp, false);
    }
    result
}

impl Inspection {
    fn valid_preview(&self, preview: &CStr) -> bool {
        self.report.can_repair() && self.report.token.as_c_str() == preview
    }

    fn repair(&self, root: RawFd, cancelled: &dyn Fn() -> bool) -> io::Result<()> {
        let token = self.report.token.to_str().expect("preview token is ASCII");
        for (index, change) in self.changes.iter().enumerate() {
            checkpoint(cancelled)?;
            let (dir, name) = parent(root, &change.path, self.device)?;
            let dir = dir.as_raw_fd();
            let file = File::from(fs::open_at(dir, &name, OPEN_MODE, 0)?);
            unchanged(file.as_raw_fd(), None, change.stamp)?;
            if let Some(script) = &change.script {
                let staging = format!(".orbit-repair-{}-{index}", &token[..20]);
                rewrite(dir, &name, &file, change, script, &staging, cancelled)?;
            } else {
                checkpoint(cancelled)?;
                unchanged(dir, Some(&name), change.stamp)?;
                chmod(file.as_raw_fd(), change.mode)?;
            }
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn game_verify(
    root: RawFd,
    cancel: *const c_void,
    error: *mut c_char,
    capacity: usize,
) -> *mut Json {
    let cancelled = || unsafe { native_cancelled(cancel) };
    if let Ok(inspection) = inspect(root, &cancelled) {
        let report = inspection.report.json();
        if !report.is_null() {
            return report;
        }
    }
    unsafe { copy_text(error, capacity, CHECK_ERROR) };
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn game_repair(
    root: RawFd,
    preview: *const c_char,
    cancel: *const c_void,
    report: *mut *mut Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    unsafe { report.write(ptr::null_mut()) };
    let cancelled = || unsafe { native_cancelled(cancel) };
    let Ok(inspection) = inspect(root, &cancelled) else {
        unsafe { copy_text(error, capacity, CHECK_ERROR) };
        return -1;
    };
    if preview.is_null() || !inspection.valid_preview(unsafe { CStr::from_ptr(preview) }) {
        unsafe { copy_text(error, capacity, STALE_ERROR) };
        return -1;
    }
    let applied = inspection.repair(root, &cancelled);
    let complete = if let Ok(updated) = inspect(root, &cancelled) {
        let body = updated.report.json();
        unsafe { report.write(body) };
        !body.is_null() && updated.report.complete && updated.report.fixes == 0
    } else {
        false
    };
    if applied.is_err() || !complete {
        unsafe { copy_text(error, capacity, REPAIR_ERROR) };
        return -1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::Permissions,
        os::unix::fs::{PermissionsExt, symlink},
        path::Path,
    };

    fn write(path: &Path, bytes: &[u8], mode: u32) {
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn verify_and_repair_resolve_case_and_refuse_unsafe_sources() {
        // scan and repair share case resolution and leave an exact backup
        {
            let game = tempfile::tempdir().unwrap();
            let path = game.path();
            let root = File::open(path).unwrap();
            let fd = root.as_raw_fd();
            std::fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
            write(&path.join("eboot.bin"), b"fixture", 0o644);
            write(&path.join("Engine.prx"), b"fixture", 0o755);
            let script = path.join("launch.lua");
            let original = b"-- 'ignored.bin'\n--[=['ignored.bin']=]\nlocal s = [['skip.elf']]\nreturn './engine.prx'\n";
            write(&script, original, 0o644);

            let check = inspect(fd, &|| false).unwrap();
            assert_eq!(check.report.entries, 3);
            assert_eq!(check.report.fixes, 2);
            assert_eq!(check.report.warnings, 0);
            assert_eq!(check.report.token.count_bytes(), 64);
            assert!(check.valid_preview(&check.report.token));
            assert!(!check.valid_preview(c"old-preview"));
            assert_eq!(std::fs::read(&script).unwrap(), original);
            check.repair(fd, &|| false).unwrap();
            assert_eq!(
                std::fs::read(&script).unwrap(),
                b"-- 'ignored.bin'\n--[=['ignored.bin']=]\nlocal s = [['skip.elf']]\nreturn './Engine.prx'\n"
            );
            assert_eq!(
                std::fs::metadata(path.join("eboot.bin"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
            let token = check.report.token.to_str().unwrap();
            assert_eq!(
                std::fs::read(path.join(format!(".orbit-repair-{}-1.bak", &token[..20]))).unwrap(),
                original
            );
            let verified = inspect(fd, &|| false).unwrap();
            assert_eq!(verified.report.entries, 3);
            assert!(verified.report.complete);
            assert!(!verified.report.can_repair());
            assert_ne!(verified.report.token, check.report.token);
        }
        // repair rejects replaced sources and keeps a preexisting staging file
        {
            let game = tempfile::tempdir().unwrap();
            let path = game.path();
            let root = File::open(path).unwrap();
            let fd = root.as_raw_fd();
            std::fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
            write(&path.join("Foo.bin"), b"fixture", 0o644);
            let script = path.join("launch.lua");
            let original = b"return 'foo.bin'";
            write(&script, original, 0o644);

            let check = inspect(fd, &|| false).unwrap();
            let token = check.report.token.to_str().unwrap();
            let temp = path.join(format!(".orbit-repair-{}-0.tmp", &token[..20]));
            write(&temp, b"unrelated file", 0o600);
            assert!(check.repair(fd, &|| false).is_err());
            assert_eq!(std::fs::read(&temp).unwrap(), b"unrelated file");
            assert_eq!(std::fs::read(&script).unwrap(), original);

            std::fs::rename(&script, path.join("displaced")).unwrap();
            write(&script, original, 0o644);
            assert!(check.repair(fd, &|| false).is_err());
            let cancelled = inspect(fd, &|| true).unwrap();
            assert!(!cancelled.report.complete);
            assert!(!cancelled.report.can_repair());
        }
        // symlinks and unsafe or ambiguous references are reported
        {
            let game = tempfile::tempdir().unwrap();
            let path = game.path();
            let root = File::open(path).unwrap();
            std::fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
            std::fs::create_dir(path.join("nested")).unwrap();
            write(&path.join("Foo.bin"), b"root", 0o644);
            write(&path.join("nested/Foo.bin"), b"local", 0o644);
            symlink("../Foo.bin", path.join("outside.bin")).unwrap();
            write(
                &path.join("nested/launch.lua"),
                b"return 'foo.bin', '../Foo.bin', 'outside.bin', 'Foo.bin'",
                0o644,
            );
            let check = inspect(root.as_raw_fd(), &|| false).unwrap();
            assert!(check.report.complete);
            assert_eq!(check.report.fixes, 0);
            let issues: Vec<_> = check.report.issues.iter().map(|issue| issue.kind).collect();
            assert_eq!(
                issues,
                [
                    c"ambiguous-reference",
                    c"unsupported-reference",
                    c"missing-reference",
                    c"unsupported-entry"
                ]
            );
        }
    }
}
