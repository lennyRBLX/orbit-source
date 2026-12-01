use std::{ffi::c_char, ptr};

use libc::time_t;

pub(super) const HEADER: &[u8] = b"Retry-After:";
const MAX_VALUE_LEN: usize = 127;

unsafe extern "C" {
    fn curl_getdate(value: *const c_char, now: *const time_t) -> time_t;
}

pub(super) enum RetryAfter {
    Delay(time_t),
    Date(time_t),
}

impl RetryAfter {
    pub(super) fn from_header(line: &[u8]) -> Option<Self> {
        let (name, value) = line.split_at_checked(HEADER.len())?;
        if !name.eq_ignore_ascii_case(HEADER) {
            return None;
        }
        Self::parse(value)
    }

    pub(super) fn parse(value: &[u8]) -> Option<Self> {
        let value = value.trim_ascii();
        if value.is_empty() || value.len() > MAX_VALUE_LEN {
            return None;
        }
        if value.iter().all(u8::is_ascii_digit) {
            let seconds = value.iter().fold(0, |seconds: time_t, &digit| {
                seconds
                    .saturating_mul(10)
                    .saturating_add(time_t::from(digit - b'0'))
            });
            return Some(Self::Delay(seconds));
        }
        if value.contains(&0) {
            return None;
        }
        let mut date = [0_u8; MAX_VALUE_LEN + 1];
        date[..value.len()].copy_from_slice(value);
        let timestamp = unsafe { curl_getdate(date.as_ptr().cast(), ptr::null()) };
        (timestamp >= 0).then_some(Self::Date(timestamp))
    }

    pub(super) fn delay(self, now: time_t) -> time_t {
        match self {
            Self::Delay(seconds) => seconds,
            Self::Date(timestamp) => timestamp.saturating_sub(now).max(0),
        }
    }

    pub(super) fn deadline(self, now: time_t, max_delay: time_t) -> Option<time_t> {
        match self {
            Self::Delay(seconds) if seconds <= max_delay => Some(now.saturating_add(seconds)),
            Self::Date(timestamp) => Some(timestamp),
            Self::Delay(_) => None,
        }
    }
}
