use std::ffi::{CStr, c_char, c_int};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};

use super::fs::{self, DIRECTORY_FLAGS};
use super::json::*;

const PACKAGE_LIMIT: u32 = 0x1160_0000;
const PACKAGE_LIMIT_TEXT: &CStr = c"11.60";
const REQUIRED: &CStr = c"requiredFirmware";
const MAXIMUM: &CStr = c"maxFirmware";
const ISSUE: &CStr = c"firmwareIssue";
const NEWER: &CStr = c"newer-firmware";
const PS5_PACKAGE: &CStr = c"ps5-package";

fn digits(byte: u8) -> Option<u8> {
    let (high, low) = (byte >> 4, byte & 15);
    (high < 10 && low < 10).then_some(high * 10 + low)
}

fn version(raw: u32) -> Option<(u8, u8)> {
    let major = digits((raw >> 24) as u8)?;
    (major != 0).then_some((major, digits((raw >> 16) as u8)?))
}

fn version_text(raw: u32) -> Option<String> {
    version(raw).map(|(major, minor)| format!("{major}.{minor:02}"))
}

fn required(name: &[u8]) -> Option<u32> {
    for (index, &first) in name.iter().enumerate() {
        if !first.is_ascii_digit()
            || (index > 0 && (name[index - 1].is_ascii_digit() || name[index - 1] == b'.'))
        {
            continue;
        }
        let digits = name[index..]
            .iter()
            .take(3)
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits > 2 {
            continue;
        }
        let suffix = &name[index + digits..];
        if !suffix
            .get(..3)
            .is_some_and(|value| value.eq_ignore_ascii_case(b".xx"))
            || suffix.get(3).is_some_and(u8::is_ascii_alphanumeric)
        {
            continue;
        }
        let major = name[index..index + digits]
            .iter()
            .fold(0, |value, &digit| value * 10 + u32::from(digit - b'0'));
        if (1..=30).contains(&major) {
            return Some(major);
        }
    }
    None
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn firmware_known(raw: u32) -> bool {
    version(raw).is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn firmware_text(raw: u32, output: *mut c_char, capacity: usize) {
    if capacity == 0 {
        return;
    }
    let text = version_text(raw).unwrap_or_default();
    let size = text.len().min(capacity - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), output.cast(), size);
        *output.add(size) = 0;
    }
}

#[unsafe(no_mangle)]
extern "C" fn firmware_package_limit() -> *const c_char {
    PACKAGE_LIMIT_TEXT.as_ptr()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn firmware_required(name: *const c_char) -> c_int {
    if name.is_null() {
        return -1;
    }
    required(unsafe { CStr::from_ptr(name) }.to_bytes()).map_or(-1, |major| major as c_int)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn firmware_describe(entry: *mut Json, raw: u32) {
    let is_ps5 = unsafe { text(entry, c"platform") } == c"ps5";
    let mut issue = None;
    if is_ps5 && let Some(major) = required(unsafe { text(entry, c"filename") }.to_bytes()) {
        if let Ok(text) = fs::name(&format!("{major}.xx")) {
            unsafe { add_text(entry, REQUIRED, &text) };
        }
        if version(raw).is_some_and(|(current, _)| u32::from(current) < major) {
            issue = Some(NEWER);
        }
    }
    if is_ps5
        && unsafe { text(entry, c"addonId") }.is_empty()
        && matches!(
            unsafe { text(entry, c"format") }.to_bytes(),
            b"PKG" | b"FPKG"
        )
    {
        unsafe { add_text(entry, MAXIMUM, PACKAGE_LIMIT_TEXT) };
        if firmware_known(raw) && raw & 0xffff_0000 > PACKAGE_LIMIT {
            issue = Some(PS5_PACKAGE);
        }
    }
    if let Some(issue) = issue {
        unsafe { add_text(entry, ISSUE, issue) };
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn firmware_describe_job(
    entry: *mut Json,
    facts: *mut Json,
    inspected: *const c_char,
    extracted: u32,
    backport: bool,
    ps5: bool,
    raw: u32,
) {
    unsafe {
        if !CStr::from_ptr(inspected).is_empty() {
            let value = cJSON_CreateString(inspected);
            if cJSON_ReplaceItemInObjectCaseSensitive(facts, c"format".as_ptr(), value) == 0 {
                cJSON_Delete(value);
            }
        }
        firmware_describe(facts, raw);
        if ps5 && let Some(text) = version_text(extracted).and_then(|text| fs::name(&text).ok()) {
            cJSON_DeleteItemFromObjectCaseSensitive(facts, REQUIRED.as_ptr());
            add_text(facts, REQUIRED, &text);
            add_text(entry, c"firmwareSource", c"param");
            if super::json::text(facts, ISSUE) != PS5_PACKAGE {
                cJSON_DeleteItemFromObjectCaseSensitive(facts, ISSUE.as_ptr());
                if firmware_known(raw) && (raw & 0xffff_0000) < extracted {
                    add_text(facts, ISSUE, NEWER);
                }
            }
        }
        for key in [REQUIRED, MAXIMUM, ISSUE] {
            let value = cJSON_GetObjectItemCaseSensitive(facts, key.as_ptr());
            if !value.is_null() {
                let copy = cJSON_Duplicate(value, 1);
                if cJSON_AddItemToObject(entry, key.as_ptr(), copy) == 0 {
                    cJSON_Delete(copy);
                }
            }
        }
        if ps5 && backport {
            cJSON_AddTrueToObject(entry, c"backport".as_ptr());
        }
        if let Some(text) = version_text(raw).and_then(|text| fs::name(&text).ok()) {
            add_text(entry, c"consoleFirmware", &text);
        }
    }
}

fn param(dir: RawFd) -> Option<u32> {
    let fd = fs::open_at(
        dir,
        c"param.json",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    let info = fs::metadata(fd.as_raw_fd(), None).ok()?;
    if !info.is_file() || !(2..=131072).contains(&info.size) {
        return None;
    }
    let mut data = vec![0; info.size as usize + 1];
    File::from(fd)
        .read_exact(&mut data[..info.size as usize])
        .ok()?;
    let parsed = unsafe { cJSON_ParseWithLength(data.as_ptr().cast(), data.len()) };
    let version = unsafe { text(parsed, c"requiredSystemSoftwareVersion") }.to_bytes();
    let result = if version.len() == 18
        && matches!(&version[..2], b"0x" | b"0X")
        && version[2..].iter().all(u8::is_ascii_hexdigit)
    {
        std::str::from_utf8(&version[2..6])
            .ok()
            .and_then(|version| u32::from_str_radix(version, 16).ok())
            .map(|raw| raw << 16)
            .filter(|&raw| firmware_known(raw))
    } else {
        None
    };
    unsafe { cJSON_Delete(parsed) };
    result
}

struct Scan {
    count: usize,
    device: u64,
    backport: bool,
}

impl Scan {
    fn walk(&mut self, parent: RawFd, name: &CStr, depth: usize) -> Option<u32> {
        self.count += 1;
        if depth > 8 || self.count > 4096 {
            return None;
        }
        let fd = fs::open_at(parent, name, DIRECTORY_FLAGS, 0).ok()?;
        let dir = fd.as_raw_fd();
        if fs::metadata(dir, None).ok()?.device != self.device {
            return None;
        }
        let mut highest = 0;
        if self.backport {
            if depth > 0
                && [b"fakelib".as_slice(), b"fakelib2"]
                    .iter()
                    .any(|part| name.to_bytes().eq_ignore_ascii_case(part))
            {
                return Some(1);
            }
        } else if name == c"sce_sys" {
            highest = param(dir).unwrap_or(0);
        }
        let mut entries = fs::Directory::open(dir).ok()?;
        while self.count < 4096 {
            let Ok(Some(child)) = entries.next() else {
                break;
            };
            if !child.to_bytes().starts_with(b".")
                && let Some(member) = self.walk(dir, child, depth + 1)
            {
                if self.backport {
                    return Some(1);
                }
                highest = highest.max(member);
            }
        }
        (!self.backport).then_some(highest)
    }
}

pub(super) fn scan(parent: RawFd, name: &CStr, backport: bool) -> u32 {
    fs::metadata(parent, None)
        .ok()
        .and_then(|info| {
            Scan {
                count: 0,
                device: info.device,
                backport,
            }
            .walk(parent, name, 0)
        })
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn firmware_extracted(parent: RawFd, name: *const c_char) -> u32 {
    scan(parent, unsafe { CStr::from_ptr(name) }, false)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn firmware_backport(parent: RawFd, name: *const c_char) -> bool {
    scan(parent, unsafe { CStr::from_ptr(name) }, true) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_bcd_and_release_requirements() {
        assert_eq!(version_text(0x1260_0000).as_deref(), Some("12.60"));
        assert_eq!(version_text(0x12a0_0000), None);
        assert_eq!(required(b"Game [BP11.xx+]"), Some(11));
        assert_eq!(required(b"Game 1.05 v12.004"), None);
        assert_eq!(required(b"Game 11.xxt"), None);
    }
}
