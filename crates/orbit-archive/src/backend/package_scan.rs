use std::ffi::{CStr, c_char, c_int};

use super::actions::reset_number;
use super::{Json, array, field, json, number, receipt_path, relative, set, text};

use super::tree::{MAX_TARGETS, below};

unsafe extern "C" {
    fn library_scan_completed(
        path: *const c_char,
        request: bool,
        manual: bool,
        message: *mut c_char,
        capacity: usize,
    ) -> c_int;
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TargetState {
    Registered,
    Unconfirmed,
    Unavailable,
    Requested,
    Pending,
}

impl TargetState {
    fn parse(value: &CStr) -> Option<Self> {
        match value.to_bytes() {
            b"registered" => Some(Self::Registered),
            b"unconfirmed" => Some(Self::Unconfirmed),
            b"unavailable" => Some(Self::Unavailable),
            b"requested" => Some(Self::Requested),
            b"pending" => Some(Self::Pending),
            _ => None,
        }
    }

    fn text(self) -> &'static CStr {
        match self {
            Self::Registered => c"registered",
            Self::Unconfirmed => c"unconfirmed",
            Self::Unavailable => c"unavailable",
            Self::Requested => c"requested",
            Self::Pending => c"pending",
        }
    }

    fn waiting(self) -> bool {
        matches!(self, Self::Pending | Self::Requested)
    }

    fn after_request(code: c_int, checks: i64) -> Self {
        match code {
            0 => Self::Registered,
            1 if checks >= 12 => Self::Unconfirmed,
            1 => Self::Requested,
            2 => Self::Pending,
            _ => Self::Unavailable,
        }
    }
}

fn targets_valid(record: *const Json) -> bool {
    let list = field(record, c"mountTargets");
    if unsafe { json::cJSON_IsArray(list) } == 0 {
        return false;
    }
    let count = unsafe { json::cJSON_GetArraySize(list) };
    if !(1..=MAX_TARGETS as c_int).contains(&count) {
        return false;
    }
    let output = text(record, c"output").to_bytes();
    array(record, c"mountTargets").all(|target| {
        let path = text(target, c"path");
        let folder = field(target, c"folder");
        relative(path)
            && below(path.to_bytes(), output)
            && unsafe { libc::strtoull(text(target, c"inode").as_ptr(), std::ptr::null_mut(), 10) }
                != 0
            && unsafe { json::cJSON_IsTrue(folder) != 0 || json::cJSON_IsFalse(folder) != 0 }
            && TargetState::parse(text(target, c"state")).is_some()
    })
}

fn native_scan(
    record: *const Json,
    target: *const Json,
    request: bool,
    message: &mut [c_char],
) -> c_int {
    let relative = text(target, c"path");
    let path = receipt_path(record, relative);
    let folder = text(record, c"folder");
    let manual =
        (!folder.is_empty() && folder != c"homebrew") || relative.to_bytes().contains(&b'/');
    // The platform gets the same pinned path and never runs with the receipt lock held.
    unsafe {
        library_scan_completed(
            path.as_ptr(),
            request,
            manual,
            message.as_mut_ptr(),
            message.len(),
        )
    }
}

fn advance_target(record: *const Json, target: *mut Json, state: TargetState, now: i64) {
    let mut message_buf = [0; 256];
    let (code, message) = if super::files::target_present(record, target) {
        let code = native_scan(
            record,
            target,
            state == TargetState::Pending,
            &mut message_buf,
        );
        (code, unsafe { CStr::from_ptr(message_buf.as_ptr()) })
    } else {
        (
            -1,
            /* i18n */ c"Reconnect the original drive before scanning with ShadowMount.",
        )
    };
    let checks = number(target, c"checks").saturating_add(i64::from(code == 1));
    let state = TargetState::after_request(code, checks);
    set(target, c"state", state.text());
    set(target, c"message", message);
    reset_number(target, c"checks", checks);
    reset_number(target, c"after", now + if code == 2 { 1 } else { 10 });
}

fn summarize(record: *mut Json) {
    let mut status = TargetState::Registered;
    let mut next = i64::MAX;
    let mut failure = c"";
    for target in array(record, c"mountTargets") {
        let Some(state) = TargetState::parse(text(target, c"state")) else {
            continue;
        };
        status = status.max(state);
        if state.waiting() {
            next = next.min(number(target, c"after"));
        } else if state == TargetState::Unavailable {
            failure = text(target, c"message");
        }
    }
    set(record, c"shadowMount", status.text());
    let message = match status {
        TargetState::Pending | TargetState::Requested => /* i18n */ c"Scan requested. Waiting for ShadowMount to register the game…",
        TargetState::Unavailable => failure,
        TargetState::Unconfirmed => /* i18n */ c"ShadowMount has not confirmed this game yet. Check Library or select Scan with ShadowMount to try again.",
        TargetState::Registered => /* i18n */ c"Registered by ShadowMount. Check your PS5 home screen.",
    };
    set(record, c"shadowMountMessage", message);
    reset_number(
        record,
        c"scanAfter",
        if next == i64::MAX { 0 } else { next },
    );
}

pub(super) fn scan(record: *mut Json) {
    if !(targets_valid(record) || (super::tree::discover(record) && targets_valid(record))) {
        set(record, c"shadowMount", c"unavailable");
        set(
            record,
            c"shadowMountMessage",
            /* i18n */
            c"Could not check the downloaded files. Reconnect the original drive and try again.",
        );
        return;
    }
    let now = unsafe { libc::time(std::ptr::null_mut()) } as i64;
    for target in array(record, c"mountTargets") {
        if let Some(state) = TargetState::parse(text(target, c"state"))
            && state.waiting()
            && number(target, c"after") <= now
        {
            advance_target(record, target, state, now);
            break;
        }
    }
    summarize(record);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadowmount_retry_preserves_unconfirmed_threshold_and_priority() {
        assert!(TargetState::after_request(1, 11) == TargetState::Requested);
        assert!(TargetState::after_request(1, 12) == TargetState::Unconfirmed);
        assert!(TargetState::after_request(2, 11) == TargetState::Pending);
        assert!(TargetState::after_request(-1, 0) == TargetState::Unavailable);
        assert!(TargetState::Pending > TargetState::Requested);
        assert!(TargetState::Unavailable > TargetState::Unconfirmed);
        assert!(below(b"bundle/game", b"bundle"));
        assert!(!below(b"bundle-other/game", b"bundle"));
    }
}
