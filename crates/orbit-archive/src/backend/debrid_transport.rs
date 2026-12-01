//! Account-scoped requests to the fixed TorBox API and its host fixture.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    os::unix::ffi::OsStrExt,
    ptr, slice,
};

use libc::time_t;

use super::{
    archive_account::{percent_encode, put_bytes},
    debrid_account::{KEY_CAP, now, orbit_debrid_stopped_locked},
    debrid_reply::Reply,
    debrid_resolve::{Outcome, debrid_job_account_locked},
    extract::copy_text,
    http_response::Request,
    private_state::{Secret, scrub},
    public_feed::running_version,
    release::Release,
    retry_after::RetryAfter,
    sources::source_enabled_locked,
    state_lock::OrbitLock,
    transfer_curl::{AccountCallbacks, AccountRequest, account_fetch},
};

const RESPONSE_MAX: usize = 1024 * 1024;
const CACHE_PATH: &CStr = c"/webdl/checkcached?";

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
    fn orbit_debrid_job_gate_locked(job: *const c_void) -> JobGate;
    fn orbit_state_stopping_locked() -> bool;
    fn EVP_md5() -> *const c_void;
    fn EVP_Digest(
        data: *const c_void,
        count: usize,
        md: *mut u8,
        size: *mut c_uint,
        kind: *const c_void,
        engine: *mut c_void,
    ) -> c_int;
}

pub(super) fn hash(url: &CStr) -> Option<[c_char; 33]> {
    let mut hash = [0; 16];
    let mut len = 0;
    let ok = unsafe {
        EVP_Digest(
            url.as_ptr().cast(),
            url.count_bytes(),
            hash.as_mut_ptr(),
            &mut len,
            EVP_md5(),
            ptr::null_mut(),
        )
    };
    if ok != 1 || len as usize != hash.len() {
        return None;
    }
    const HEX: &[u8] = b"0123456789abcdef";
    let mut output = [0; 33];
    for (byte, pair) in hash.into_iter().zip(output.as_chunks_mut::<2>().0) {
        pair[0] = HEX[(byte >> 4) as usize] as c_char;
        pair[1] = HEX[(byte & 15) as usize] as c_char;
    }
    Some(output)
}

struct Received {
    body: Vec<u8>,
    retry_at: time_t,
    job: *mut c_void,
}

impl Drop for Received {
    fn drop(&mut self) {
        scrub(&mut self.body);
    }
}

fn count(width: usize, items: usize) -> Option<usize> {
    width
        .checked_mul(items)
        .filter(|&len| len <= isize::MAX as usize)
}

unsafe extern "C" fn collect(
    bytes: *mut c_char,
    width: usize,
    items: usize,
    context: *mut c_void,
) -> usize {
    let Some(len) = count(width, items).filter(|&len| len != 0) else {
        return 0;
    };
    let data = unsafe { &mut *context.cast::<Received>() };
    if len > RESPONSE_MAX - data.body.len() {
        return 0;
    }
    // Clean the previous allocation when moving a reply that can contain a
    // temporary signed URL. Grow geometrically for large paged results.
    if data.body.capacity() - data.body.len() < len + 1 {
        let required = data.body.len() + len + 1;
        let capacity = required
            .max(data.body.capacity().saturating_mul(2))
            .min(RESPONSE_MAX + 1);
        let mut next = Vec::new();
        if next.try_reserve_exact(capacity).is_err() {
            return 0;
        }
        next.extend_from_slice(&data.body);
        scrub(&mut data.body);
        data.body = next;
    }
    data.body
        .extend_from_slice(unsafe { slice::from_raw_parts(bytes.cast::<u8>(), len) });
    len
}

unsafe extern "C" fn header(
    bytes: *mut c_char,
    width: usize,
    items: usize,
    context: *mut c_void,
) -> usize {
    let Some(len) = count(width, items).filter(|&len| len != 0) else {
        return 0;
    };
    let line = unsafe { slice::from_raw_parts(bytes.cast::<u8>(), len) };
    if let Some(deadline) =
        RetryAfter::from_header(line).and_then(|retry| retry.deadline(now(), 86_400))
    {
        let data = unsafe { &mut *context.cast::<Received>() };
        data.retry_at = data.retry_at.max(deadline);
    }
    len
}

unsafe extern "C" fn progress(context: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    let data = unsafe { &*context.cast::<Received>() };
    c_int::from(halted(data.job))
}

#[repr(C)]
struct JobGate {
    release: *const Release,
    mirror: *const Release,
    mirror_selected: bool,
    paused: bool,
    cancelled: bool,
}

pub(super) fn halted(job: *mut c_void) -> bool {
    let _lock = OrbitLock::acquire();
    if unsafe { orbit_state_stopping_locked() } || orbit_debrid_stopped_locked() {
        return true;
    }
    if job.is_null() {
        return false;
    }
    let state = unsafe { orbit_debrid_job_gate_locked(job) };
    state.paused
        || state.cancelled
        || !unsafe { debrid_job_account_locked(job) }
        || !unsafe { source_enabled_locked(state.release.cast()) }
        || (state.mirror_selected && !unsafe { source_enabled_locked(state.mirror.cast()) })
}

pub(super) fn stall_limit() -> time_t {
    if unsafe { orbit_backend_test_mode() }
        && let Some(value) = std::env::var_os("ORBIT_TEST_TORBOX_STALL").filter(|v| !v.is_empty())
        && let Ok(value) = CString::new(value.as_bytes())
    {
        return unsafe { libc::atoi(value.as_ptr()) }.into();
    }
    300
}

pub(super) fn size_allowed(size: i64) -> bool {
    // Routing fixtures transfer compact files. Policy checks use the production limit.
    (unsafe { orbit_backend_test_mode() }
        && std::env::var_os("ORBIT_TEST_ALLOW_SMALL_TORBOX").is_some())
        || size <= 0
        || size >= 500_000_000
}

#[unsafe(no_mangle)]
extern "C" fn debrid_size_allowed(size: i64) -> bool {
    size_allowed(size)
}

pub(super) struct Api<'a> {
    pub(super) curl: *mut c_void,
    pub(super) key: &'a CStr,
    pub(super) job: *mut c_void,
    pub(super) retry: &'a mut time_t,
    pub(super) error: *mut c_char,
    pub(super) cap: usize,
}

impl Api<'_> {
    pub(super) fn message(&self, message: &CStr) {
        unsafe { copy_text(self.error, self.cap, message.to_bytes()) };
    }

    pub(super) fn failed(&self, message: &CStr) -> Outcome {
        self.message(message);
        Outcome::Failed
    }

    fn prepare_failed(&self) -> Outcome {
        self.failed(/* i18n */ c"Could not prepare the TorBox request.")
    }

    pub(super) fn account(&mut self, hosters: bool) -> Result<Request, Outcome> {
        let path = if hosters {
            c"/webdl/hosters"
        } else {
            c"/user/me?settings=false"
        };
        self.call(path, None)
    }

    pub(super) fn cached(&mut self, hash: &CStr) -> Result<Request, Outcome> {
        let path = CString::new(
            [
                CACHE_PATH.to_bytes(),
                b"format=object&list_files=true&hash=",
                hash.to_bytes(),
            ]
            .concat(),
        )
        .expect("cache path contains no NUL");
        self.call(&path, None)
    }

    pub(super) fn cdn(&mut self, id: i64, file_id: i64) -> Result<Request, Outcome> {
        let mut path = Secret::<2048>::EMPTY;
        let mut offset = 0;
        let args = format!(
            "&web_id={id}&file_id={file_id}&redirect=false&zip_link=false&append_name=false"
        );
        put_bytes(&mut path.0, &mut offset, b"/webdl/requestdl?token=")
            .and_then(|()| percent_encode(&mut path.0, &mut offset, self.key.to_bytes()))
            .and_then(|()| put_bytes(&mut path.0, &mut offset, args.as_bytes()))
            .ok_or_else(|| self.prepare_failed())?;
        // The response can contain a signed URL. The local name and identity
        // come from the verified account metadata supplied to the handoff.
        self.send(path.text(), None, false)
    }

    pub(super) fn call(&mut self, path: &CStr, link: Option<&CStr>) -> Result<Request, Outcome> {
        self.send(path, link, true)
    }

    fn send(&mut self, path: &CStr, link: Option<&CStr>, bearer: bool) -> Result<Request, Outcome> {
        let test = unsafe { orbit_backend_test_mode() };
        let base = if test {
            std::env::var_os("ORBIT_TEST_TORBOX_URL")
                .filter(|url| url.as_bytes().starts_with(b"http://127.0.0.1:"))
        } else {
            Some("https://api.torbox.app/v1/api".into())
        };
        let Some(base) = base.filter(|_| !halted(self.job)) else {
            return Err(self.failed(/* i18n */ c"TorBox request stopped."));
        };
        if self.curl.is_null() {
            self.message(/* i18n */ c"Could not initialize TorBox HTTPS.");
            return Err(Outcome::Transient);
        }
        let mut address = Secret::<4096>::EMPTY;
        let mut address_len = 0;
        put_bytes(&mut address.0, &mut address_len, base.as_bytes())
            .and_then(|()| put_bytes(&mut address.0, &mut address_len, path.to_bytes()))
            .filter(|_| address_len < address.0.len())
            .ok_or(Outcome::Transient)?;
        let mut authorization = Secret::<{ KEY_CAP + 32 }>::EMPTY;
        if bearer {
            let mut len = 0;
            put_bytes(&mut authorization.0, &mut len, b"Authorization: Bearer ")
                .and_then(|()| put_bytes(&mut authorization.0, &mut len, self.key.to_bytes()))
                .ok_or_else(|| self.prepare_failed())?;
        }
        let mut post = Secret::<6200>::EMPTY;
        if let Some(link) = link {
            let mut len = 0;
            put_bytes(&mut post.0, &mut len, b"link=")
                .and_then(|()| percent_encode(&mut post.0, &mut len, link.to_bytes()))
                .and_then(|()| put_bytes(&mut post.0, &mut len, b"&as_queued=false"))
                .ok_or_else(|| self.prepare_failed())?;
        }
        let agent = CString::new([b"OrbitStore/", running_version().to_bytes()].concat())
            .expect("compiled version contains no NUL");
        let cache = path.to_bytes().starts_with(CACHE_PATH.to_bytes());
        let mut response = Received {
            body: Vec::new(),
            retry_at: 0,
            job: self.job,
        };
        let (transport_ok, status) = unsafe {
            account_fetch(
                self.curl,
                AccountRequest {
                    url: address.text(),
                    protocols: if test { c"http" } else { c"https" },
                    agent: &agent,
                    authorization: bearer.then(|| authorization.text()),
                    post: link.map(|_| post.text()),
                    connect_timeout: if cache { 4 } else { 10 },
                    timeout: if cache { 8 } else { 30 },
                },
                AccountCallbacks {
                    collect,
                    header,
                    progress,
                },
                ptr::from_mut(&mut response).cast(),
            )
        }
        .ok_or_else(|| self.prepare_failed())?;
        let document = if transport_ok && !response.body.is_empty() {
            response.body.push(0);
            Request::parse(CStr::from_bytes_until_nul(&response.body).expect("terminated reply"))
        } else {
            Request(ptr::null_mut())
        };
        Reply {
            status,
            retry_after: response.retry_at,
            path,
            transport_ok,
            create: link.is_some(),
        }
        .classify(self, document)
    }
}
