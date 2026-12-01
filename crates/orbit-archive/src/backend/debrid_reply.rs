use std::ffi::{CStr, c_long};

use libc::time_t;

use super::{
    debrid_account::{now, orbit_debrid_invalidate_key_locked},
    debrid_resolve::{Outcome, REMOVED, contains, source_removed},
    debrid_transport::{Api, halted},
    http_response::Request,
    json,
    state_lock::OrbitLock,
};

pub(super) struct Reply<'a> {
    pub(super) path: &'a CStr,
    pub(super) status: c_long,
    pub(super) retry_after: time_t,
    pub(super) transport_ok: bool,
    pub(super) create: bool,
}

struct Fields<'a> {
    code: &'a CStr,
    detail: &'a CStr,
    success: Option<bool>,
    empty: bool,
}

impl<'a> Fields<'a> {
    fn parse(response: &'a Request) -> Self {
        let success = response.field(c"success");
        let success = unsafe {
            if json::cJSON_IsTrue(success) != 0 {
                Some(true)
            } else if json::cJSON_IsFalse(success) != 0 {
                Some(false)
            } else {
                None
            }
        };
        Self {
            code: response.text(c"error"),
            detail: response.text(c"detail"),
            success,
            empty: unsafe { json::cJSON_IsNull(response.field(c"data")) } != 0,
        }
    }
}

struct Failure {
    outcome: Outcome,
    retry_at: Option<time_t>,
    invalid_key: bool,
    removed: bool,
}

impl Reply<'_> {
    fn accepted(&self, fields: &Fields<'_>) -> bool {
        if !self.transport_ok {
            return false;
        }
        if (200..300).contains(&self.status) && fields.success == Some(true) {
            return true;
        }
        // A new account can report an empty list as a 404.
        if self.status != 404 || fields.code != c"ITEM_NOT_FOUND" {
            return false;
        }
        let path = self.path.to_bytes();
        (path.starts_with(b"/webdl/mylist?") || path.starts_with(b"/queued/getqueued?"))
            && fields.empty
    }

    fn failure(&self, fields: &Fields<'_>, time: time_t) -> Failure {
        let refused = self.transport_ok && fields.success == Some(false);
        let code = fields.code;
        let detail = fields.detail;
        let removed = self.create
            && refused
            && match code.to_bytes() {
                b"SOURCE_NOT_FOUND" | b"FILE_NOT_FOUND" => true,
                b"" | b"LINK_OFFLINE" | b"UNKNOWN_ERROR" => source_removed(detail),
                _ => false,
            };
        let duplicate = self.create
            && refused
            && (code == c"DUPLICATE_ITEM"
                || (code == c"DIFF_ISSUE" && contains(detail, 127, &[b"already queued"])));
        let invalid_key = self.transport_ok
            && (self.status == 401 || matches!(code.to_bytes(), b"BAD_TOKEN" | b"NO_AUTH"));
        let throttled = throttled(self.status, code);
        let retry_at = if throttled {
            Some(if self.retry_after > time {
                self.retry_after
            } else {
                time.saturating_add(60)
            })
        } else if self.create && self.status == 503 {
            Some(self.retry_after)
        } else {
            None
        };
        let outcome = if removed {
            Outcome::Missing
        } else if throttled {
            Outcome::Processing
        } else if self.create && self.status == 503 {
            if refused && code == c"AUTH_UNAVAILABLE" {
                Outcome::RetryCreate
            } else {
                Outcome::Transient
            }
        } else if !duplicate
            && self.transport_ok
            && ((400..500).contains(&self.status)
                || (refused && (self.create || (200..300).contains(&self.status)))
                || invalid_key)
        {
            Outcome::Failed
        } else {
            Outcome::Transient
        };
        Failure {
            outcome,
            retry_at,
            invalid_key,
            removed,
        }
    }

    fn error(&self, code: &CStr, removed: bool, stopped: bool) -> &'static CStr {
        if !self.transport_ok {
            return if stopped {
                /* i18n */
                c"TorBox request stopped."
            } else {
                /* i18n */
                c"Could not reach TorBox. Check your connection and retry."
            };
        }
        if removed {
            return REMOVED;
        }
        // Never relay upstream text, which can contain private URLs or account details.
        const BAD_KEY: &CStr = /* i18n */
            c"TorBox rejected the API key. Reconnect your account.";
        match (self.status, code.to_bytes()) {
            (_, b"BAD_TOKEN" | b"NO_AUTH") => BAD_KEY,
            (429, _) if throttled(self.status, code) => {
                /* i18n */
                c"TorBox rate limit reached. Wait before retrying."
            }
            (429, _) => {
                /* i18n */
                c"Your TorBox account has reached a download limit."
            }
            (_, b"PLAN_RESTRICTED_FEATURE" | b"UPGRADE_REQUIRED") => {
                /* i18n */
                c"Your TorBox plan does not include this download feature."
            }
            (_, b"DOWNLOAD_TOO_LARGE") => {
                /* i18n */
                c"This file exceeds your TorBox download limit."
            }
            (401, _) | (_, b"AUTH_ERROR") => BAD_KEY,
            (_, b"ITEM_NOT_FOUND") => {
                /* i18n */
                c"This download is no longer in your TorBox account."
            }
            (_, b"DUPLICATE_ITEM") => {
                /* i18n */
                c"This link is already in your TorBox account. Retry to check it."
            }
            _ => {
                /* i18n */
                c"TorBox could not prepare this file. Check your account and try again."
            }
        }
    }
}

fn throttled(status: c_long, code: &CStr) -> bool {
    status == 429 && (code.is_empty() || code == c"RATE_LIMIT_EXCEEDED")
}

impl Reply<'_> {
    pub(super) fn classify(self, api: &mut Api<'_>, response: Request) -> Result<Request, Outcome> {
        let fields = Fields::parse(&response);
        if self.accepted(&fields) {
            return Ok(response);
        }
        let failure = self.failure(&fields, now());
        if failure.invalid_key && !api.job.is_null() {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_debrid_invalidate_key_locked(api.key.as_ptr()) };
        }
        if let Some(retry) = failure.retry_at {
            *api.retry = (*api.retry).max(retry);
        }
        let stopped = !self.transport_ok && halted(api.job);
        api.message(self.error(fields.code, failure.removed, stopped));
        Err(failure.outcome)
    }
}
