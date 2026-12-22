//! Resolve a TorBox job against its captured account and persist submission pacing.
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    ptr,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{Builder, JoinHandle},
    time::{Duration, Instant},
};

use libc::time_t;

use super::{
    debrid_account::{
        KEY_CAP, debrid_cache_revision_locked, debrid_link_covered_locked, now,
        orbit_debrid_account_locked, orbit_debrid_copy_key_locked,
    },
    debrid_transport::{Api as Query, halted, hash, size_allowed as valid_size, stall_limit},
    debrid_web::{Handoff, Node},
    extract::copy_text,
    http_response::Request,
    json,
    private_state::Secret,
    release::{Release, set, text},
    remote_metadata::torbox_size,
    remote_routes::remote_torbox_route_locked,
    remote_saved::provider_torbox_url,
    state_lock::OrbitLock,
    transfer_curl::Easy,
};

pub(super) const PAGE_SIZE: usize = 64;
const SUBMIT_GRACE: time_t = 120;
const CREATE_INTERVAL: time_t = 61;
const POLL_INTERVAL: time_t = 5;
const QUEUE_INTERVAL: time_t = 15;

const UNAVAILABLE: &CStr = /* i18n */
    c"TorBox is unavailable for this option. Choose the original source or check App settings.";
pub(super) const REMOVED: &CStr = /* i18n */
    c"The source no longer has this file. Choose another download option if there is one.";
const SMALL_FILE: &CStr = /* i18n */ c"TorBox reported a file under 0.5 GB.";
const NO_IDENTITY: &CStr = /* i18n */
    c"TorBox did not return a download identity. Retry to check the account.";
const IDENTITY_SAVE_ERROR: &CStr = /* i18n */ c"Could not save the TorBox download identity.";

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Untried = 0,
    Processing,
    Ready,
    Missing,
    Failed,
    Transient,
    RetryCreate,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JobState {
    id: i64,
    file: i64,
    submitted_at: time_t,
    watch: time_t,
    progress: f64,
    attempts: c_uint,
    retries: c_uint,
    fallback: Outcome,
    submitted: bool,
    direct_missing: bool,
}

#[repr(C)]
struct SubmissionClock {
    next: time_t,
    retries: c_uint,
}

unsafe extern "C" {
    fn orbit_debrid_job_state_locked(job: *const c_void) -> JobState;
    fn orbit_debrid_set_job_state_locked(job: *mut c_void, state: &JobState);
    fn orbit_debrid_submission_clock_locked() -> SubmissionClock;
    fn orbit_debrid_set_next_create_locked(next: time_t);
    fn orbit_debrid_job_account(job: *const c_void) -> *const c_char;
    fn orbit_debrid_job_release_id(job: *const c_void) -> *const c_char;
    fn orbit_debrid_bind_delivery_locked(
        job: *mut c_void,
        delivery: *const c_char,
        account: *const c_char,
    );
    fn orbit_debrid_state_failed_locked() -> bool;
    fn orbit_debrid_delete_partial_locked(job: *mut c_void) -> c_int;
    fn orbit_debrid_job_error_locked(job: *mut c_void) -> ErrorBuffer;
    fn orbit_debrid_mark_fallback_locked(job: *mut c_void, status: *const c_char);
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn remote_torbox_size_locked(release: *const Release) -> i64;
    fn release_find_into_locked(id: *const c_char, output: *mut Release) -> *const Release;
    fn state_save_locked() -> c_int;
}

#[repr(C)]
struct ErrorBuffer {
    output: *mut c_char,
    capacity: usize,
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn debrid_job_account_locked(job: *const c_void) -> bool {
    let view = orbit_debrid_account_locked();
    view.connected && account_matches(job, &view.account)
}

fn account_matches(job: *const c_void, account: &[c_char]) -> bool {
    unsafe { CStr::from_ptr(orbit_debrid_job_account(job)) == text(account) }
}

/// Queue entry points that cannot wait for a TorBox lookup (bundles, a bare
/// `job_create_locked`) use TorBox only when the catalogue already knows the
/// file is cached. Uncached files go straight to the provider.
#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_default_locked(release: *const Release) -> bool {
    let account = orbit_debrid_account_locked();
    let mut route = Release::empty();
    !release.is_null()
        && account.has_key
        && !account.busy
        && account.fresh
        && unsafe { remote_torbox_route_locked(release, &mut route) }
        && known_cached(&route)
}

fn known_cached(route: &Release) -> bool {
    debrid_link_covered_locked(route) && torbox_size(route).is_some_and(valid_size)
}

/// What an automatic download does, in TorBox-first order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AutoDelivery {
    /// No TorBox key, or TorBox cannot fetch this file: use the provider.
    Direct,
    /// TorBox already holds the file: download through TorBox.
    Cached,
    /// TorBox can fetch the host but has no copy yet: ask it to cache the
    /// file, then download from the provider without waiting.
    CacheThenDirect,
}

/// `size` is the cached size when TorBox reported one. A cached file below
/// TorBox's size floor cannot be delivered, so it is treated as unsupported.
pub(super) fn choose_auto(key: bool, covered: bool, cached: Option<i64>) -> AutoDelivery {
    match (key && covered, cached) {
        (false, _) => AutoDelivery::Direct,
        (true, Some(size)) if valid_size(size) => AutoDelivery::Cached,
        (true, Some(_)) => AutoDelivery::Direct,
        (true, None) => AutoDelivery::CacheThenDirect,
    }
}

pub(super) struct AutoPlan {
    pub(super) choice: AutoDelivery,
    cache: Option<Arc<CacheRequest>>,
}

impl AutoPlan {
    const DIRECT: Self = Self {
        choice: AutoDelivery::Direct,
        cache: None,
    };

    /// The explicit delivery the queue receives for this plan.
    pub(super) fn delivery(&self) -> &'static CStr {
        match self.choice {
            AutoDelivery::Cached => c"torbox",
            AutoDelivery::Direct | AutoDelivery::CacheThenDirect => c"direct",
        }
    }

    /// Ask TorBox to start caching in the background. The direct download
    /// never waits for it; a later download can then use the cached copy.
    pub(super) fn request_cache(self) {
        if self.choice != AutoDelivery::CacheThenDirect {
            return;
        }
        let Some(request) = self.cache else { return };
        let mut queue = cache_queue();
        if !queue.enqueue(request, Instant::now()) {
            return;
        }
        if queue.worker.is_none() {
            queue.worker = Builder::new()
                .name("torbox-cache".into())
                .stack_size(1024 * 1024)
                .spawn(cache_worker)
                .ok();
            if queue.worker.is_none() {
                queue.pending.clear();
                return;
            }
        }
        CACHE_CHANGED.notify_one();
    }
}

/// Decide how an automatic download starts. Must be called without the
/// Orbit lock: the cache check talks to TorBox.
pub(super) fn plan_auto(release_id: &CStr) -> AutoPlan {
    let mut route = Box::new(Release::empty());
    let (covered, known, revision) = {
        let _lock = OrbitLock::acquire();
        let account = orbit_debrid_account_locked();
        if !account.has_key {
            return AutoPlan::DIRECT;
        }
        let mut scratch = Release::empty();
        let release = unsafe { release_find_into_locked(release_id.as_ptr(), &mut scratch) };
        if release.is_null()
            || account.busy
            || !account.fresh
            || !unsafe { remote_torbox_route_locked(release, &mut *route) }
        {
            return AutoPlan::DIRECT;
        }
        (
            source_enabled(&route) && debrid_link_covered_locked(&*route),
            torbox_size(&route),
            debrid_cache_revision_locked(&*route),
        )
    };
    let cached = if covered && known.is_none() && revision != 0 {
        super::debrid_web::metadata(&route, revision, true).0
    } else {
        known
    };
    let choice = choose_auto(true, covered, cached);
    let cache = if choice == AutoDelivery::CacheThenDirect {
        let mut canonical = Secret::<2048>::EMPTY;
        let url = unsafe {
            CStr::from_ptr(provider_torbox_url(
                &*route,
                canonical.0.as_mut_ptr().cast(),
            ))
        };
        CacheRequest::new(release_id, url, revision, Instant::now())
    } else {
        None
    };
    AutoPlan { choice, cache }
}

// Only three slots can occur inside 180 seconds at the 61-second cadence.
// Retain bounded identifiers, never a Release, account key or credential jar.
const CACHE_WAIT_LIMIT: Duration = Duration::from_secs(180);
const CACHE_QUEUE_LIMIT: usize = 3;

struct CacheRequest {
    id: [c_char; 24],
    url: Secret<2048>,
    revision: c_uint,
    expires: Instant,
}

impl CacheRequest {
    fn new(id: &CStr, url: &CStr, revision: c_uint, now: Instant) -> Option<Arc<Self>> {
        if revision == 0
            || id.is_empty()
            || id.count_bytes() >= 24
            || url.is_empty()
            || url.count_bytes() >= 2048
        {
            return None;
        }
        let mut request = Self {
            id: [0; 24],
            url: Secret::EMPTY,
            revision,
            expires: now + CACHE_WAIT_LIMIT,
        };
        set(&mut request.id, id.to_bytes());
        request.url.replace(url.to_bytes());
        Some(Arc::new(request))
    }

    fn delay(&self, now: Instant, time: time_t, next: time_t) -> Option<Duration> {
        let wait = Duration::from_secs(next.saturating_sub(time).max(0) as u64);
        (wait < self.expires.saturating_duration_since(now)).then_some(wait)
    }

    // Re-resolve the live selection before sending. Dropping an uncertain
    // request does not affect the already admitted direct download.
    fn credentials_locked(&self) -> Option<Secret<KEY_CAP>> {
        let mut scratch = Release::empty();
        let release = unsafe { release_find_into_locked(self.id.as_ptr(), &mut scratch) };
        let mut route = Release::empty();
        if release.is_null()
            || !unsafe { remote_torbox_route_locked(release, &mut route) }
            || !source_enabled(&route)
            || debrid_cache_revision_locked(&route) != self.revision
            || known_cached(&route)
        {
            return None;
        }
        let mut canonical = Secret::<2048>::EMPTY;
        let url =
            unsafe { CStr::from_ptr(provider_torbox_url(&route, canonical.0.as_mut_ptr().cast())) };
        let mut key = Secret::<KEY_CAP>::EMPTY;
        (url == self.url.text()
            && unsafe { orbit_debrid_copy_key_locked(key.0.as_mut_ptr().cast()) })
        .then_some(key)
    }
}

struct CacheQueue {
    worker: Option<JoinHandle<()>>,
    pending: VecDeque<Arc<CacheRequest>>,
    foreground_until: time_t,
    stopped: bool,
}

impl CacheQueue {
    const fn new() -> Self {
        Self {
            worker: None,
            pending: VecDeque::new(),
            foreground_until: 0,
            stopped: false,
        }
    }

    fn enqueue(&mut self, request: Arc<CacheRequest>, now: Instant) -> bool {
        self.pending.retain(|item| item.expires > now);
        if self.stopped
            || request.expires <= now
            || self.pending.len() >= CACHE_QUEUE_LIMIT
            || self.pending.iter().any(|item| {
                item.revision == request.revision && item.url.text() == request.url.text()
            })
        {
            return false;
        }
        self.pending.push_back(request);
        true
    }

    fn current(&self, request: &Arc<CacheRequest>) -> bool {
        !self.stopped
            && self
                .pending
                .front()
                .is_some_and(|head| Arc::ptr_eq(head, request))
    }

    fn protect_foreground(&mut self, next: time_t) {
        self.foreground_until = self
            .foreground_until
            .max(next.saturating_add(POLL_INTERVAL));
    }
}

static CACHE_QUEUE: Mutex<CacheQueue> = Mutex::new(CacheQueue::new());
static CACHE_CHANGED: Condvar = Condvar::new();

fn cache_queue() -> MutexGuard<'static, CacheQueue> {
    CACHE_QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn clear_cache_requests() {
    cache_queue().pending.clear();
    CACHE_CHANGED.notify_one();
}

pub(super) fn stop_cache_requests() {
    let worker = {
        let mut queue = cache_queue();
        queue.stopped = true;
        queue.pending.clear();
        CACHE_CHANGED.notify_one();
        queue.worker.take()
    };
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

enum CacheSlot {
    Wait(Duration),
    Send(Secret<KEY_CAP>),
}

fn cache_slot(request: &Arc<CacheRequest>) -> Option<CacheSlot> {
    if halted(ptr::null_mut()) {
        return None;
    }
    let _orbit = OrbitLock::acquire();
    let foreground = {
        let queue = cache_queue();
        if !queue.current(request) {
            return None;
        }
        queue.foreground_until
    };
    let clock = unsafe { orbit_debrid_submission_clock_locked() };
    let next = clock
        .next
        .max(foreground)
        .max(super::debrid_account::cache_backoff());
    let time = now();
    let wait = request.delay(Instant::now(), time, next)?;
    if !wait.is_zero() {
        return Some(CacheSlot::Wait(wait));
    }
    let key = request.credentials_locked()?;
    unsafe { orbit_debrid_set_next_create_locked(time.saturating_add(CREATE_INTERVAL)) };
    Some(CacheSlot::Send(key))
}

fn cache_worker() {
    loop {
        let request = {
            let queue = CACHE_CHANGED
                .wait_while(cache_queue(), |q| !q.stopped && q.pending.is_empty())
                .unwrap_or_else(PoisonError::into_inner);
            let Some(request) = queue.pending.front() else {
                return;
            };
            Arc::clone(request)
        };
        // Never hold the queue mutex while taking OrbitLock or performing I/O.
        match cache_slot(&request) {
            Some(CacheSlot::Wait(wait)) => {
                drop(
                    CACHE_CHANGED
                        .wait_timeout_while(cache_queue(), wait, |q| q.current(&request))
                        .unwrap_or_else(PoisonError::into_inner),
                );
                continue;
            }
            Some(CacheSlot::Send(key)) => request_cache(request.url.text(), &key),
            None => {}
        }
        let mut queue = cache_queue();
        if queue.current(&request) {
            queue.pending.pop_front();
        }
    }
}

fn request_cache(url: &CStr, key: &Secret<KEY_CAP>) {
    let Some(curl) = Easy::unconfigured() else {
        return;
    };
    let mut retry = 0;
    let mut error = [0; 256];
    let _ = Query {
        curl: curl.ptr(),
        key: key.text(),
        job: ptr::null_mut(),
        retry: &mut retry,
        error: error.as_mut_ptr(),
        cap: error.len(),
    }
    .call(c"/webdl/createwebdownload", Some(url));
    if retry != 0 {
        let _lock = OrbitLock::acquire();
        let mut current = Secret::<KEY_CAP>::EMPTY;
        if unsafe { orbit_debrid_copy_key_locked(current.0.as_mut_ptr().cast()) }
            && current.text() == key.text()
        {
            let clock = unsafe { orbit_debrid_submission_clock_locked() };
            unsafe { orbit_debrid_set_next_create_locked(clock.next.max(retry)) };
        }
    }
}

fn size_allowed(release: &Release) -> bool {
    valid_size(unsafe { remote_torbox_size_locked(release) })
}

fn source_enabled(release: &Release) -> bool {
    unsafe { source_enabled_locked(ptr::from_ref(release).cast()) }
}

fn prepare(release: &Release, job: *mut c_void) -> Result<(), &'static CStr> {
    let account = orbit_debrid_account_locked();
    if !account.connected {
        return Err(/* i18n */ c"Connect TorBox in App settings first.");
    }
    if account.busy || !account.fresh {
        return Err(
            /* i18n */ c"Refresh TorBox in App settings before starting this download.",
        );
    }
    if !size_allowed(release) {
        return Err(SMALL_FILE);
    }
    if !debrid_link_covered_locked(release) {
        return Err(UNAVAILABLE);
    }
    let mut state = unsafe { orbit_debrid_job_state_locked(job) };
    state.id = -1;
    state.file = -1;
    state.submitted = false;
    state.submitted_at = 0;
    state.watch = 0;
    state.progress = 0.0;
    state.retries = 0;
    unsafe {
        orbit_debrid_bind_delivery_locked(job, c"torbox".as_ptr(), account.account.as_ptr());
        orbit_debrid_set_job_state_locked(job, &state);
    }
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_prepare_locked(
    release: *const Release,
    job: *mut c_void,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    match prepare(unsafe { &*release }, job) {
        Ok(()) => 200,
        Err(message) => {
            unsafe { copy_text(error, cap, message.to_bytes()) };
            409
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_resume_after_missing_locked(
    job: *mut c_void,
    route: *const Release,
) -> bool {
    let route = unsafe { &*route };
    let state = unsafe { orbit_debrid_job_state_locked(job) };
    if state.direct_missing
        || matches!(state.fallback, Outcome::Missing | Outcome::Failed)
        || unsafe { orbit_debrid_state_failed_locked() }
        || !source_enabled(route)
        || orbit_debrid_account_locked().busy
        || !debrid_link_covered_locked(route)
        || !size_allowed(route)
        || unsafe { orbit_debrid_delete_partial_locked(job) } != 0
    {
        return false;
    }
    if let Err(message) = prepare(route, job) {
        let error = unsafe { orbit_debrid_job_error_locked(job) };
        unsafe { copy_text(error.output, error.capacity, message.to_bytes()) };
        return false;
    }
    let mut state = unsafe { orbit_debrid_job_state_locked(job) };
    state.direct_missing = true;
    state.attempts = 0;
    unsafe {
        orbit_debrid_set_job_state_locked(job, &state);
        orbit_debrid_mark_fallback_locked(job, c"queued".as_ptr());
    }
    true
}

pub(super) fn contains(text: &CStr, limit: usize, signs: &[&[u8]]) -> bool {
    let text = text.to_bytes();
    let prefix = &text[..text.len().min(limit)];
    signs.iter().any(|sign| {
        prefix
            .windows(sign.len())
            .any(|window| window.eq_ignore_ascii_case(sign))
    })
}

pub(super) fn source_removed(text: &CStr) -> bool {
    contains(
        text,
        511,
        &[
            b"not found",
            b"404",
            b"410",
            b"no longer exists",
            b"no longer available",
            b"does not exist",
            b"doesn't exist",
            b"dead link",
            b"taken down",
            b"deleted",
            b"file removed",
            b"source unavailable",
        ],
    )
}

pub(super) fn item_failed(item: Node<'_>) -> bool {
    let state = item.string(c"download_state");
    contains(
        state,
        127,
        &[
            b"fail",
            b"error",
            b"cancel",
            b"unavailable",
            b"unsupported",
            b"expired",
        ],
    ) || source_removed(state)
        || !item.string(c"error").is_empty()
}

impl Query<'_> {
    // A summary page excludes file lists so unrelated records cannot exhaust
    // the response body limit.
    fn page(&mut self, queued: bool, offset: usize, fresh: bool) -> Result<Request, Outcome> {
        let list = if queued {
            "/queued/getqueued?type=webdl"
        } else {
            "/webdl/mylist?files=false"
        };
        let cache = if fresh { "&bypass_cache=true" } else { "" };
        let path = CString::new(format!("{list}&limit={PAGE_SIZE}&offset={offset}{cache}"))
            .expect("TorBox list URL contains no NUL");
        let reply = self.call(&path, None)?;
        let data = Request(unsafe {
            json::cJSON_DetachItemFromObjectCaseSensitive(reply.0, c"data".as_ptr())
        });
        if unsafe { json::cJSON_IsArray(data.0) } != 0 {
            Ok(data)
        } else if unsafe { json::cJSON_IsNull(data.0) } != 0 {
            Ok(Request(unsafe { json::cJSON_CreateArray() }))
        } else {
            Err(Outcome::Transient)
        }
    }

    fn detail(&mut self, id: i64) -> Result<Request, Outcome> {
        let path = CString::new(format!("/webdl/mylist?id={id}&bypass_cache=true"))
            .expect("TorBox detail URL contains no NUL");
        let reply = self.call(&path, None)?;
        let data = Request(unsafe {
            json::cJSON_DetachItemFromObjectCaseSensitive(reply.0, c"data".as_ptr())
        });
        if unsafe { json::cJSON_IsObject(data.0) } != 0 {
            return Ok(data);
        }
        if unsafe { json::cJSON_IsArray(data.0) } != 0 {
            let found = unsafe { json::children(data.0) }
                .find(|&row| Node(unsafe { &*row }).number(c"id") == Some(id));
            return Ok(Request(found.map_or(ptr::null_mut(), |item| unsafe {
                json::cJSON_DetachItemViaPointer(data.0, item.cast_mut())
            })));
        }
        if unsafe { json::cJSON_IsNull(data.0) } != 0 {
            return Ok(Request(ptr::null_mut()));
        }
        Err(Outcome::Transient)
    }

    fn download(&mut self, state: JobState, url: &CStr) -> Result<Request, Outcome> {
        if state.id >= 0 {
            return self.detail(state.id);
        }

        let mut offset = 0;
        let mut found = Request(ptr::null_mut());
        let mut rank = 0;
        loop {
            let page = self.page(false, offset, true)?;
            let Some(list) = Node::document(&page) else {
                return Err(Outcome::Transient);
            };
            let mut best = ptr::null();
            for row in unsafe { json::children(list.0) } {
                let item = Node(unsafe { &*row });
                if item.number(c"id").is_none() || item.string(c"original_url") != url {
                    continue;
                }
                let priority = if item_failed(item) {
                    u8::from(state.submitted)
                } else if item.ready() {
                    3
                } else {
                    2
                };
                if priority > rank {
                    best = row;
                    rank = priority;
                }
                if rank == 3 {
                    break;
                }
            }
            let count = list.len();
            if !best.is_null() {
                found =
                    Request(unsafe { json::cJSON_DetachItemViaPointer(page.0, best.cast_mut()) });
            }
            if rank == 3 || count < PAGE_SIZE {
                return Ok(found);
            }
            offset = offset.checked_add(count).ok_or(Outcome::Transient)?;
        }
    }

    // Queue IDs are distinct from the web IDs accepted by requestdl.
    fn queued(&mut self, url: &CStr) -> Result<bool, Outcome> {
        let hash = hash(url).ok_or(Outcome::Transient)?;
        let hash = text(&hash).to_bytes();
        let mut offset = 0;
        loop {
            let page = self.page(true, offset, true)?;
            let list = Node::document(&page).ok_or(Outcome::Transient)?;
            if unsafe { json::children(list.0) }.any(|row| {
                Node(unsafe { &*row })
                    .string(c"hash")
                    .to_bytes()
                    .eq_ignore_ascii_case(hash)
            }) {
                return Ok(true);
            }
            let count = list.len();
            if count < PAGE_SIZE {
                return Ok(false);
            }
            offset = offset.checked_add(count).ok_or(Outcome::Transient)?;
        }
    }
}

fn metadata_query<T>(
    curl: &Easy,
    key: &CStr,
    retry: &mut time_t,
    read: impl FnOnce(&mut Query<'_>) -> Result<T, Outcome>,
) -> Option<T> {
    let mut error = [0; 256];
    read(&mut Query {
        curl: curl.ptr(),
        key,
        job: ptr::null_mut(),
        retry,
        error: error.as_mut_ptr(),
        cap: error.len(),
    })
    .ok()
}

pub(super) fn list_for_metadata(
    curl: &Easy,
    key: &CStr,
    offset: usize,
    retry: &mut time_t,
) -> Option<Request> {
    metadata_query(curl, key, retry, |query| query.page(false, offset, false))
}

pub(super) fn detail_for_metadata(
    curl: &Easy,
    key: &CStr,
    id: i64,
    retry: &mut time_t,
) -> Option<Request> {
    metadata_query(curl, key, retry, |query| query.detail(id))
}

fn state(job: *const c_void) -> JobState {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_debrid_job_state_locked(job) }
}

fn save_identity(job: *mut c_void, id: i64, listed: bool) -> bool {
    let _lock = OrbitLock::acquire();
    let mut state = unsafe { orbit_debrid_job_state_locked(job) };
    state.id = id;
    if listed {
        state.submitted = true;
        state.submitted_at = now();
    }
    unsafe {
        orbit_debrid_set_job_state_locked(job, &state);
        state_save_locked() == 0
    }
}

enum Submission {
    Send,
    Listing,
    Uncovered,
    Exhausted,
    SaveFailed,
    Wait(time_t),
}

fn reserve_submission(job: *mut c_void, route: &Release) -> Submission {
    let _lock = OrbitLock::acquire();
    let previous = unsafe { orbit_debrid_job_state_locked(job) };
    let clock = unsafe { orbit_debrid_submission_clock_locked() };
    let time = now();
    // A lost response may still have reached TorBox. Give the fresh list time
    // to show it before issuing another create request.
    if previous.submitted && time < previous.submitted_at.saturating_add(SUBMIT_GRACE) {
        return Submission::Listing;
    }
    if !debrid_link_covered_locked(route) {
        return Submission::Uncovered;
    }
    if previous.submitted && previous.attempts >= clock.retries {
        return Submission::Exhausted;
    }
    if time < clock.next {
        // Give the queued job its retry window before considering optional work.
        cache_queue().protect_foreground(clock.next);
        return Submission::Wait(clock.next);
    }
    let mut state = previous;
    state.attempts += c_uint::from(state.submitted);
    state.submitted = true;
    state.submitted_at = time;
    unsafe {
        orbit_debrid_set_job_state_locked(job, &state);
        orbit_debrid_set_next_create_locked(time.saturating_add(CREATE_INTERVAL));
        if state_save_locked() != 0 {
            orbit_debrid_set_job_state_locked(job, &previous);
            orbit_debrid_set_next_create_locked(clock.next);
            return Submission::SaveFailed;
        }
    }
    Submission::Send
}

fn rejected(query: &mut Query<'_>, mut outcome: Outcome) -> Option<Outcome> {
    let _lock = OrbitLock::acquire();
    let mut state = unsafe { orbit_debrid_job_state_locked(query.job) };
    let clock = unsafe { orbit_debrid_submission_clock_locked() };
    state.submitted = false;
    if outcome == Outcome::RetryCreate {
        if state.attempts < clock.retries {
            state.attempts += 1;
            outcome = Outcome::Processing;
            *query.retry = (*query.retry).max(clock.next);
        } else {
            outcome = Outcome::Failed;
        }
    }
    unsafe {
        orbit_debrid_set_job_state_locked(query.job, &state);
        orbit_debrid_set_next_create_locked(clock.next.max(*query.retry));
        (state_save_locked() == 0).then_some(outcome)
    }
}

fn submit(query: &mut Query<'_>, route: &Release, url: &CStr, submitted: bool) -> Outcome {
    if submitted {
        match query.queued(url) {
            Ok(true) => {
                {
                    let _lock = OrbitLock::acquire();
                    let mut state = unsafe { orbit_debrid_job_state_locked(query.job) };
                    state.submitted_at = now();
                    unsafe { orbit_debrid_set_job_state_locked(query.job, &state) };
                }
                *query.retry = now().saturating_add(QUEUE_INTERVAL);
                return Outcome::Processing;
            }
            Ok(false) => {}
            Err(outcome) => return outcome,
        }
    }
    match reserve_submission(query.job, route) {
        Submission::Send => {}
        Submission::Listing => return Outcome::Processing,
        Submission::Uncovered => return query.failed(UNAVAILABLE),
        Submission::Exhausted => {
            query.message(NO_IDENTITY);
            return Outcome::Transient;
        }
        Submission::SaveFailed => {
            return query.failed(
                /* i18n */ c"Could not save the TorBox submission state.",
            );
        }
        Submission::Wait(next) => {
            *query.retry = next;
            return Outcome::Processing;
        }
    }
    let outcome = match query.call(c"/webdl/createwebdownload", Some(url)) {
        Ok(reply) => {
            let id = Node::document(&reply)
                .and_then(|node| node.member(c"data"))
                .and_then(|data| data.number(c"webdownload_id"));
            if let Some(id) = id {
                if !save_identity(query.job, id, false) {
                    return query.failed(IDENTITY_SAVE_ERROR);
                }
                *query.retry = now().saturating_add(POLL_INTERVAL);
                return Outcome::Processing;
            }
            Outcome::Transient
        }
        Err(outcome) => outcome,
    };
    // Reconcile a lost, incomplete, or duplicate create before falling back.
    let result = if outcome == Outcome::Transient {
        Outcome::Processing
    } else if let Some(outcome) = rejected(query, outcome) {
        outcome
    } else {
        return query.failed(/* i18n */ c"Could not save the TorBox retry state.");
    };
    if query.cap != 0 && unsafe { *query.error } == 0 {
        query.message(NO_IDENTITY);
    }
    result
}

fn stalled(job: *mut c_void, item: Node<'_>) -> bool {
    let number = |key| {
        item.member(key)
            .filter(
                |node| unsafe { json::cJSON_IsNumber(node.0) } != 0 && node.0.number.is_finite(),
            )
            .map_or(0.0, |node| node.0.number)
    };
    let progress = number(c"progress");
    let moving = number(c"download_speed") > 0.0 || number(c"upload_speed") > 0.0;
    let waiting = contains(item.string(c"download_state"), 127, &[b"queue", b"pause"]);
    let time = now();
    let _lock = OrbitLock::acquire();
    let mut state = unsafe { orbit_debrid_job_state_locked(job) };
    if state.watch == 0 || progress > state.progress || moving || waiting || progress >= 1.0 {
        state.progress = progress;
        state.watch = time;
        unsafe { orbit_debrid_set_job_state_locked(job, &state) };
        return false;
    }
    time.saturating_sub(state.watch) >= stall_limit()
}

fn resolve_item(
    query: &mut Query<'_>,
    route: &Release,
    resolved: *mut Release,
    url: &CStr,
) -> Outcome {
    let mut current = state(query.job);
    let mut reply = match query.download(current, url) {
        Ok(reply) => reply,
        Err(outcome) => return outcome,
    };
    if current.direct_missing
        && current.fallback == Outcome::Transient
        && !current.submitted
        && current.id < 0
        && reply.0.is_null()
    {
        query.message(
            /* i18n */ c"TorBox does not have a download for this source.",
        );
        return Outcome::Transient;
    }
    if current.id < 0
        && let Some(item) = Node::document(&reply)
    {
        let Some(id) = item.number(c"id") else {
            return Outcome::Failed;
        };
        if !save_identity(query.job, id, true) {
            return query.failed(IDENTITY_SAVE_ERROR);
        }
        current = state(query.job);
        if item.ready()
            && !item_failed(item)
            && item.member(c"files").is_none_or(|files| files.len() == 0)
        {
            reply = match query.detail(id) {
                Ok(reply) => reply,
                Err(outcome) => return outcome,
            };
        }
    }
    if current.id < 0 {
        return submit(query, route, url, current.submitted);
    }
    let Some(item) = Node::document(&reply) else {
        return if current.submitted_at != 0
            && now() < current.submitted_at.saturating_add(SUBMIT_GRACE)
        {
            Outcome::Processing
        } else {
            query.failed(
                /* i18n */ c"This download is no longer in your TorBox account.",
            )
        };
    };
    if item.number(c"id") != Some(current.id) || item.string(c"original_url") != url {
        return query.failed(
            /* i18n */ c"TorBox returned a different download identity.",
        );
    }
    if item_failed(item) {
        if source_removed(item.string(c"error")) || source_removed(item.string(c"download_state")) {
            query.message(REMOVED);
            return Outcome::Missing;
        }
        return query.failed(
            /* i18n */
            c"TorBox could not prepare this file. Check its status in your TorBox account.",
        );
    }
    if !item.ready() {
        if stalled(query.job, item) {
            return query.failed(/* i18n */ c"TorBox could not download this file from its source. The source may be offline or the file removed. Choose another download option.");
        }
        *query.retry = now().saturating_add(POLL_INTERVAL);
        return Outcome::Processing;
    }
    let mirror = unsafe { CStr::from_ptr(orbit_debrid_job_release_id(query.job)) } != route.id();
    Handoff {
        item: item.0,
        route: if mirror { route } else { ptr::null() },
        resolved,
        job_id: current.id,
    }
    .execute(query)
}

fn resolve(
    job: *mut c_void,
    route: &Release,
    resolved: *mut Release,
    retry: &mut time_t,
    error: ErrorBuffer,
) -> Outcome {
    let fail = |message: &CStr| {
        unsafe { copy_text(error.output, error.capacity, message.to_bytes()) };
        Outcome::Failed
    };
    let processing = |retry: &mut time_t| {
        *retry = now().saturating_add(POLL_INTERVAL);
        Outcome::Processing
    };
    let mut key = Secret::<KEY_CAP>::EMPTY;
    let (connected, checking, allowed_size, covered, current) = {
        let _lock = OrbitLock::acquire();
        let view = orbit_debrid_account_locked();
        let matching = account_matches(job, &view.account);
        let connected = view.connected && matching;
        if connected {
            unsafe { orbit_debrid_copy_key_locked(key.0.as_mut_ptr().cast()) };
        }
        (
            connected,
            (view.busy || (!connected && view.scheduled)) && view.has_key && matching,
            size_allowed(route),
            source_enabled(route) && debrid_link_covered_locked(route),
            unsafe { orbit_debrid_job_state_locked(job) },
        )
    };
    if !connected && !checking {
        return fail(
            /* i18n */
            c"Reconnect the original TorBox account before resuming this download.",
        );
    }
    if !connected {
        return processing(retry);
    }
    if !allowed_size {
        return fail(SMALL_FILE);
    }
    if !covered && current.id < 0 && !current.submitted {
        return if checking {
            processing(retry)
        } else {
            fail(UNAVAILABLE)
        };
    }
    if halted(job) {
        return Outcome::Failed;
    }
    let curl = Easy::unconfigured();
    let mut canonical = [0; 2048];
    let url = unsafe { CStr::from_ptr(provider_torbox_url(route, canonical.as_mut_ptr())) };
    let mut query = Query {
        curl: curl.as_ref().map_or(ptr::null_mut(), Easy::ptr),
        key: key.text(),
        job,
        retry,
        error: error.output,
        cap: error.capacity,
    };
    resolve_item(&mut query, route, resolved, url)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_resolve(
    job: *mut c_void,
    route: *const Release,
    resolved: *mut Release,
    retry: *mut time_t,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let (route, retry) = unsafe { (&*route, &mut *retry) };
    let outcome = resolve(
        job,
        route,
        resolved,
        retry,
        ErrorBuffer {
            output: error,
            capacity: cap,
        },
    );
    if outcome == Outcome::Processing {
        *retry = (*retry).max(now().saturating_add(POLL_INTERVAL));
    }
    outcome as c_int
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE: i64 = 40_000_000_000;

    fn delivery(choice: AutoDelivery) -> &'static CStr {
        AutoPlan {
            choice,
            cache: None,
        }
        .delivery()
    }

    #[test]
    fn auto_delivery_uses_the_torbox_cache_or_downloads_directly() {
        // auto delivery uses the torbox cache first
        {
            assert_eq!(choose_auto(true, true, Some(LARGE)), AutoDelivery::Cached);
            // Unknown cached size is still a usable cached copy.
            assert_eq!(choose_auto(true, true, Some(0)), AutoDelivery::Cached);
            assert_eq!(delivery(AutoDelivery::Cached), c"torbox");
        }
        // auto delivery caches supported hosts then downloads directly
        {
            assert_eq!(choose_auto(true, true, None), AutoDelivery::CacheThenDirect);
            assert_eq!(delivery(AutoDelivery::CacheThenDirect), c"direct");
        }
        // auto delivery goes direct when torbox cannot handle the file
        {
            assert_eq!(choose_auto(true, false, None), AutoDelivery::Direct);
            assert_eq!(choose_auto(true, false, Some(LARGE)), AutoDelivery::Direct);
            // TorBox refuses cached files under its size floor.
            assert_eq!(
                choose_auto(true, true, Some(1_000_000)),
                AutoDelivery::Direct
            );
            assert_eq!(delivery(AutoDelivery::Direct), c"direct");
        }
        // Repeated routes in one account share an optional request. The
        // foreground reservation moves the dispatch time, never its deadline.
        {
            let mut queue = CacheQueue::new();
            let start = Instant::now();
            let url = c"https://example.org/Game.pkg";
            let request = CacheRequest::new(c"rs-first", url, 1, start).unwrap();
            assert!(queue.enqueue(request.clone(), start));
            assert!(!queue.enqueue(
                CacheRequest::new(c"rs-alias", url, 1, start).unwrap(),
                start,
            ));
            assert!(queue.enqueue(
                CacheRequest::new(c"rs-second", url, 2, start).unwrap(),
                start,
            ));
            queue.protect_foreground(161);
            assert_eq!(
                request.delay(start, 100, queue.foreground_until),
                Some(Duration::from_secs(66))
            );
            let later = start + Duration::from_secs(170);
            assert!(request.delay(later, 270, 281).is_none());
            assert!(request.delay(start + CACHE_WAIT_LIMIT, 280, 280).is_none());
            let fresh = CacheRequest::new(c"rs-new", url, 2, later).unwrap();
            assert!(queue.enqueue(fresh.clone(), start + CACHE_WAIT_LIMIT));
            assert!(queue.current(&fresh));
            queue.stopped = true;
            assert!(!queue.current(&fresh));
            assert!(!queue.enqueue(fresh, start + CACHE_WAIT_LIMIT));
        }
        // auto delivery without a key skips torbox
        {
            assert_eq!(choose_auto(false, true, Some(LARGE)), AutoDelivery::Direct);
            assert_eq!(choose_auto(false, true, None), AutoDelivery::Direct);
            assert_eq!(choose_auto(false, false, None), AutoDelivery::Direct);
        }
    }
}
