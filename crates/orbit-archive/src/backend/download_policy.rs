use std::ffi::CStr;

use super::json::{
    Json, cJSON_AddNumberToObject, cJSON_GetObjectItemCaseSensitive, cJSON_IsNumber,
};

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(super) struct Policy([u32; 4]);

impl Policy {
    pub(super) const EMPTY: Self = Self([0; 4]);

    pub(super) fn retries(self) -> u32 {
        self.0[0]
    }
    pub(super) fn delay(self) -> u32 {
        self.0[1]
    }
    pub(super) fn timeout(self) -> u32 {
        self.0[2]
    }
}

const DEFAULT: Policy = Policy([3, 10, 60, 1]);

const FIELDS: [(&CStr, std::ops::RangeInclusive<u32>); 4] = [
    (c"downloadRetries", 0..=10),
    (c"downloadRetryDelay", 1..=300),
    (c"downloadStallTimeout", 15..=600),
    (c"downloadMinSpeed", 1..=1024),
];

fn value(raw: &Json, limits: &std::ops::RangeInclusive<u32>) -> Option<u32> {
    if unsafe { cJSON_IsNumber(raw) } == 0 || raw.number != f64::from(raw.integer) {
        return None;
    }
    u32::try_from(raw.integer)
        .ok()
        .filter(|value| limits.contains(value))
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn download_policy_json(object: *mut Json, policy: *const Policy) {
    let policy = unsafe { *policy };
    for ((key, _), value) in FIELDS.iter().zip(policy.0) {
        unsafe { cJSON_AddNumberToObject(object, key.as_ptr(), f64::from(value)) };
    }
}

pub(super) unsafe fn patch(object: *const Json, policy: &mut Policy) -> bool {
    let mut field = unsafe { object.as_ref() }.map_or(std::ptr::null(), |object| object.child);
    while let Some(item) = unsafe { field.as_ref() } {
        if item.key.is_null() {
            return false;
        }
        let key = unsafe { CStr::from_ptr(item.key) };
        if key != c"concurrentDownloads"
            && key != c"downloadConnections"
            && !FIELDS.iter().any(|(field, _)| *field == key)
        {
            return false;
        }
        field = item.next;
    }
    let mut next = *policy;
    for (index, (key, limits)) in FIELDS.iter().enumerate() {
        let found = unsafe { cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()).as_ref() };
        if let Some(raw) = found {
            let Some(value) = value(raw, limits) else {
                return false;
            };
            next.0[index] = value;
        }
    }
    *policy = next;
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn download_policy_load(object: *const Json, policy: *mut Policy) {
    let mut defaults = DEFAULT;
    for (index, (key, limits)) in FIELDS.iter().enumerate() {
        let raw = unsafe { cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()).as_ref() };
        if let Some(value) = raw.and_then(|raw| value(raw, limits)) {
            defaults.0[index] = value;
        }
    }
    unsafe { *policy = defaults };
}

#[repr(C)]
pub(super) struct DownloadHealth {
    pub(super) since: f64,
    pub(super) bytes: i64,
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn download_stalled(
    health: *mut DownloadHealth,
    now: f64,
    bytes: i64,
    policy: *const Policy,
) -> bool {
    let health = unsafe { &mut *health };
    let policy = unsafe { *policy };
    let elapsed = now - health.since;
    if elapsed < f64::from(policy.0[2]) {
        return false;
    }
    let stalled =
        bytes.saturating_sub(health.bytes) as f64 / elapsed < f64::from(policy.0[3]) * 1024.0;
    *health = DownloadHealth { since: now, bytes };
    stalled
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn download_connections(count: u32, attempts: u32) -> u32 {
    count.checked_shr(attempts).unwrap_or(0).max(1)
}
