//! TorBox account lifecycle and host coverage. The caller holds Orbit's state lock
//! when borrowing account data for a queue or metadata operation.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    os::fd::RawFd,
    ptr::{self, NonNull},
    sync::{Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
};

use libc::time_t;
use sha2::{Digest, Sha256};

use super::{
    debrid_resolve::Outcome,
    debrid_transport::Api,
    extract::copy_text,
    http_response::Request,
    json::{self, Json, integer},
    private_state::{self, Document, Secret},
    queue,
    release::{Release, set, text},
    remote_release::hex,
    remote_saved::remote_link_host,
    state_lock::OrbitLock,
    transfer_curl::Easy,
};

const FILE: &CStr = c"debrid.json";
const SECRETS: &[&CStr] = &[c"key"];
pub(super) const KEY_CAP: usize = 513;
const HOST_TTL: time_t = 600;
const SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const HOST_SOURCES: [&CStr; 5] = [
    c"archive",
    c"vikingfile",
    c"datanodes",
    c"1fichier",
    c"akirabox",
];

const BAD_ACTION: &CStr = /* i18n */ c"Choose connect, refresh or disconnect.";
const BAD_KEY: &CStr = /* i18n */ c"Enter a valid TorBox API key.";
const UNAVAILABLE: &CStr = /* i18n */ c"TorBox integration is unavailable.";
const BUSY: &CStr = c"A TorBox account check is already running.";
const REMOVE_FAILED: &CStr = /* i18n */ c"Could not remove the saved TorBox connection.";
const DISCONNECT_SAVE: &CStr = /* i18n */
    c"TorBox was disconnected, but download state could not be saved.";
const WAIT: &CStr = /* i18n */ c"Wait before checking TorBox again.";
const CONNECT: &CStr = /* i18n */ c"Connect TorBox first.";
const INVALID_ACCOUNT: &CStr = /* i18n */ c"TorBox returned an invalid account response.";
const INVALID_HOSTS: &CStr = /* i18n */ c"TorBox returned invalid host availability.";
const ALLOC_HOSTS: &CStr = /* i18n */ c"Could not store TorBox host availability.";
const PAUSE_FAILED: &CStr = /* i18n */
    c"Could not pause downloads before changing TorBox accounts.";
const SAVE_FAILED: &CStr = /* i18n */ c"Could not save the TorBox connection on this console.";

#[repr(C)]
struct PauseJob {
    delivery: *const c_char,
    status: *const c_char,
    present: bool,
    retry_worker: bool,
}

#[repr(C)]
pub(super) struct AccountView {
    pub(super) account: [c_char; 65],
    pub(super) connected: bool,
    pub(super) busy: bool,
    pub(super) fresh: bool,
    pub(super) scheduled: bool,
    pub(super) has_key: bool,
    pub(super) cache_retry_at: time_t,
}

unsafe extern "C" {
    fn orbit_debrid_pause_view_locked(job: *const c_void) -> PauseJob;
    fn orbit_debrid_pause_write_locked(job: *mut c_void, status: *const c_char);
    fn orbit_debrid_last_delivery_locked() -> *const c_char;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_queue_stopping() -> bool;
    fn orbit_state_dir() -> RawFd;
    fn orbit_state_wait_until_locked(deadline: time_t);
    fn orbit_state_wake_workers_locked();
    fn state_save_locked() -> c_int;
    fn remote_torbox_changed_locked();
    fn remote_link_archive_requires_login_locked(release: *const Release) -> bool;
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn json_int(input: *const Json, key: *const c_char) -> i64;
}

#[derive(Clone, Copy, Default)]
struct Host {
    available: bool,
    limit: i64,
}

struct Domain {
    name: CString,
    host: Host,
}

#[derive(Default)]
struct Hosts {
    standard: [Host; 5],
    community: Vec<Domain>,
}

impl Hosts {
    const EMPTY: Self = Self {
        standard: [Host {
            available: false,
            limit: 0,
        }; 5],
        community: Vec::new(),
    };

    fn cover(&self, host: &[u8]) -> bool {
        self.community
            .iter()
            .filter(|entry| {
                let domain = entry.name.to_bytes();
                host.strip_suffix(domain)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(b"."))
            })
            .max_by_key(|entry| entry.name.count_bytes())
            .is_some_and(|entry| entry.host.available && entry.host.limit >= 0)
    }
}

struct Account {
    thread: Option<JoinHandle<()>>,
    started: bool,
    stop: bool,
    busy: bool,
    connected: bool,
    key: Secret<KEY_CAP>,
    pending: Option<Secret<KEY_CAP>>,
    account: [c_char; 65],
    error: [c_char; 256],
    checked: time_t,
    retry_at: time_t,
    next_check: time_t,
    cache_retry_at: time_t,
    revision: c_uint,
    hosts: Hosts,
}

impl Account {
    fn fresh(&self, now: time_t) -> bool {
        self.connected && now < self.checked.saturating_add(HOST_TTL)
    }

    fn has_key(&self) -> bool {
        !self.key.text().is_empty()
    }

    fn schedule(&mut self, key: Secret<KEY_CAP>) {
        self.busy = true;
        self.pending = Some(key);
    }
}

static STATE: Mutex<Account> = Mutex::new(Account {
    thread: None,
    started: false,
    stop: false,
    busy: false,
    connected: false,
    key: Secret::EMPTY,
    pending: None,
    account: [0; 65],
    error: [0; 256],
    checked: 0,
    retry_at: 0,
    next_check: 0,
    cache_retry_at: 0,
    revision: 0,
    hosts: Hosts::EMPTY,
});

fn account() -> MutexGuard<'static, Account> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn cache_backoff() -> time_t {
    account().cache_retry_at
}

pub(super) fn now() -> time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

fn valid_key(key: &CStr) -> bool {
    (16..KEY_CAP).contains(&key.count_bytes())
        && key
            .to_bytes()
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.=".contains(byte))
}

fn key_secret(key: &CStr) -> Secret<KEY_CAP> {
    let mut secret = Secret::EMPTY;
    secret.replace(key.to_bytes());
    secret
}

fn load() -> Option<(Secret<KEY_CAP>, [c_char; 65])> {
    let document = private_state::load::<2048>(unsafe { orbit_state_dir() }, FILE, SECRETS)?;
    let input = &document.input;
    let schema = unsafe { json_int(input.0, c"schema".as_ptr()) };
    let key = input.text(c"key");
    let account = input.text(c"account");
    if schema != 1 || !valid_key(key) || account.count_bytes() != 64 {
        return None;
    }
    let mut id = [0; 65];
    set(&mut id, account.to_bytes());
    Some((key_secret(key), id))
}

fn persist(key: &CStr, identity: &CStr) -> std::io::Result<()> {
    let raw = unsafe { json::cJSON_CreateObject() };
    let document = Document::new(Request(raw), SECRETS);
    let complete = unsafe {
        !json::cJSON_AddNumberToObject(raw, c"schema".as_ptr(), 1.0).is_null()
            && !json::cJSON_AddStringToObject(raw, c"key".as_ptr(), key.as_ptr()).is_null()
            && !json::cJSON_AddStringToObject(raw, c"account".as_ptr(), identity.as_ptr()).is_null()
    };
    if !complete {
        return Err(std::io::ErrorKind::OutOfMemory.into());
    }
    private_state::save(unsafe { orbit_state_dir() }, FILE, "debrid", document)
}

fn member(object: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()) }
}

fn identity(user: &Request) -> Option<[c_char; 65]> {
    let field = member(user.field(c"data"), c"id");
    let string = unsafe { json::cJSON_GetStringValue(field) };
    let usable_string =
        !string.is_null() && (1..=128).contains(&unsafe { CStr::from_ptr(string) }.count_bytes());
    if !usable_string && unsafe { json::cJSON_IsNumber(field) } == 0 {
        return None;
    }
    let serialized = NonNull::new(unsafe { json::cJSON_PrintUnformatted(field) })?;
    let bytes = unsafe { CStr::from_ptr(serialized.as_ptr()) }.to_bytes();
    let digest = Sha256::digest(bytes);
    unsafe { json::cJSON_free(serialized.as_ptr().cast()) };
    let mut result = Vec::with_capacity(64);
    hex(digest, &mut result);
    let mut account = [0; 65];
    set(&mut account, &result);
    Some(account)
}

fn standard_host(domain: &[u8]) -> Option<usize> {
    match domain {
        b"archive.org" => Some(0),
        b"vikingfile.com" | b"vik1ngfile.site" => Some(1),
        b"datanodes.to" => Some(2),
        b"1fichier.com" => Some(3),
        b"akirabox.com" | b"akirabox.to" => Some(4),
        _ => None,
    }
}

fn bare_domain(domain: &[u8]) -> &[u8] {
    if domain
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"www."))
    {
        &domain[4..]
    } else {
        domain
    }
}

fn quota(limit: Option<i64>, used: Option<i64>) -> bool {
    limit.is_none_or(|limit| limit == 0 || used.is_some_and(|used| used < limit))
}

fn host_limits(host: *const Json) -> Host {
    let identifier = |key| integer(member(host, key), 0, SAFE_INTEGER);
    let per_link = identifier(c"per_link_size_limit").unwrap_or(0);
    let daily = identifier(c"daily_bandwidth_limit");
    let used = identifier(c"daily_bandwidth_used");
    let links = identifier(c"daily_link_limit");
    let used_links = identifier(c"daily_link_used");
    let available = quota(daily, used)
        && quota(links, used_links)
        && unsafe { json::cJSON_IsTrue(member(host, c"status")) } != 0;
    let remaining = daily.unwrap_or(0) - used.unwrap_or(0);
    let limit = if remaining > 0 && (per_link == 0 || remaining < per_link) {
        remaining
    } else {
        per_link
    };
    Host { available, limit }
}

fn domains(host: *const Json) -> *const Json {
    let domains = member(host, c"domains");
    if unsafe { json::cJSON_IsArray(domains) } != 0 {
        domains
    } else {
        ptr::null()
    }
}

fn parse_hosts(reply: &Request) -> Result<Hosts, &'static CStr> {
    let data = reply.field(c"data");
    if unsafe { json::cJSON_IsArray(data) } == 0 {
        return Err(INVALID_HOSTS);
    }
    let rows = || unsafe { json::children(data) };
    let count = rows()
        .map(|host| unsafe { json::cJSON_GetArraySize(domains(host)) } as usize)
        .sum();
    let mut hosts = Hosts::default();
    hosts
        .community
        .try_reserve_exact(count)
        .map_err(|_| ALLOC_HOSTS)?;
    for row in rows() {
        let host = host_limits(row);
        for item in unsafe { json::children(domains(row)) } {
            let value = unsafe { json::cJSON_GetStringValue(item) };
            if value.is_null() {
                continue;
            }
            let domain = bare_domain(unsafe { CStr::from_ptr(value) }.to_bytes());
            if let Some(index) = standard_host(domain).filter(|_| host.available) {
                hosts.standard[index] = host;
            }
            if !(1..254).contains(&domain.len())
                || !domain
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(byte))
            {
                continue;
            }
            let name = domain.to_ascii_lowercase();
            if let Some(entry) = hosts
                .community
                .iter_mut()
                .find(|entry| entry.name.to_bytes() == name)
            {
                entry.host = host;
            } else {
                hosts.community.push(Domain {
                    name: CString::new(name).expect("validated domain"),
                    host,
                });
            }
        }
    }
    Ok(hosts)
}

struct Check {
    outcome: Outcome,
    retry: time_t,
    error: [c_char; 256],
}

impl Check {
    fn request(&mut self, curl: Option<&Easy>, key: &CStr, hosts: bool) -> Option<Request> {
        let result = Api {
            curl: curl.map_or(ptr::null_mut(), Easy::ptr),
            key,
            job: ptr::null_mut(),
            retry: &mut self.retry,
            error: self.error.as_mut_ptr(),
            cap: self.error.len(),
        }
        .account(hosts);
        self.outcome = result.as_ref().err().copied().unwrap_or(Outcome::Transient);
        result.ok()
    }

    fn fetch(&mut self, key: &CStr) -> Option<([c_char; 65], Hosts)> {
        // The two calls share this operation's connection, never another key's handle.
        let curl = Easy::unconfigured();
        let Some(identity) = self
            .request(curl.as_ref(), key, false)
            .as_ref()
            .and_then(identity)
        else {
            if self.error[0] == 0 {
                set(&mut self.error, INVALID_ACCOUNT.to_bytes());
            }
            return None;
        };
        let hosts = self
            .request(curl.as_ref(), key, true)
            .as_ref()
            .ok_or(INVALID_HOSTS)
            .and_then(parse_hosts);
        match hosts {
            Ok(hosts) => Some((identity, hosts)),
            Err(error) => {
                if self.error[0] == 0 {
                    set(&mut self.error, error.to_bytes());
                }
                None
            }
        }
    }
}

fn pause_jobs_locked() {
    for index in 0..unsafe { orbit_queue_action_count() } {
        let job = unsafe { orbit_queue_action_at(index) };
        let view = unsafe { orbit_debrid_pause_view_locked(job) };
        let status = unsafe { CStr::from_ptr(view.status) }.to_bytes();
        if view.present
            && unsafe { CStr::from_ptr(view.delivery) } == c"torbox"
            && !matches!(status, b"complete" | b"cancelled")
        {
            let status = if queue::active(status, view.retry_worker) {
                ptr::null()
            } else {
                c"paused".as_ptr()
            };
            unsafe { orbit_debrid_pause_write_locked(job, status) };
        }
    }
}

fn finish_check(key: Secret<KEY_CAP>, mut check: Check, mut result: Option<([c_char; 65], Hosts)>) {
    let _orbit = OrbitLock::acquire();
    let (stop, changed) = {
        let state = account();
        (
            state.stop,
            result
                .as_ref()
                .is_some_and(|(id, _)| state.account[0] != 0 && text(id) != text(&state.account)),
        )
    };
    if changed && !stop {
        pause_jobs_locked();
        if unsafe { state_save_locked() } != 0 {
            result = None;
            set(&mut check.error, PAUSE_FAILED.to_bytes());
        }
    }
    if let Some((identity, _)) = result.as_ref().filter(|_| !stop)
        && persist(key.text(), text(identity)).is_err()
    {
        result = None;
        set(&mut check.error, SAVE_FAILED.to_bytes());
    }
    let ok = result.is_some();
    let mut state = account();
    if let Some((identity, hosts)) = result.filter(|_| !stop) {
        if state.key.text() != key.text() {
            state.cache_retry_at = 0;
        }
        state.key = key.clone();
        state.account = identity;
        state.connected = true;
        state.checked = now();
        state.hosts = hosts;
        state.revision = state.revision.wrapping_add(1);
    } else if !ok {
        state.checked = 0;
        for host in &mut state.hosts.standard {
            host.available = false;
        }
        state.revision = state.revision.wrapping_add(1);
    }
    state.error = check.error;
    state.retry_at = state.retry_at.max(check.retry);
    let retry_saved =
        state.has_key() && (check.outcome != Outcome::Failed || key.text() != state.key.text());
    state.next_check = if ok || retry_saved {
        now()
            .saturating_add(if ok { HOST_TTL - 60 } else { 60 })
            .max(state.retry_at)
    } else {
        0
    };
    state.busy = false;
    drop(state);
    super::debrid_web::clear_cache();
    super::debrid_resolve::clear_cache_requests();
    unsafe { remote_torbox_changed_locked() };
}

fn worker() {
    loop {
        let orbit = OrbitLock::acquire();
        let key = {
            let mut state = account();
            if state.stop || unsafe { orbit_queue_stopping() } {
                return;
            }
            if !state.busy && state.next_check != 0 && state.has_key() && now() >= state.next_check
            {
                let key = state.key.clone();
                state.schedule(key);
            }
            state.pending.take()
        };
        let Some(key) = key else {
            unsafe { orbit_state_wait_until_locked(now().saturating_add(1)) };
            continue;
        };
        drop(orbit);
        let mut check = Check {
            outcome: Outcome::Untried,
            retry: 0,
            error: [0; 256],
        };
        let result = check.fetch(key.text());
        finish_check(key, check, result);
    }
}

#[unsafe(no_mangle)]
extern "C" fn debrid_start() -> c_int {
    let saved = load();
    let _orbit = OrbitLock::acquire();
    let mut state = account();
    if state.started {
        return 0;
    }
    if let Some((key, identity)) = saved {
        state.account = identity;
        state.key = key.clone();
        state.schedule(key);
    }
    match thread::Builder::new().stack_size(1024 * 1024).spawn(worker) {
        Ok(thread) => {
            state.thread = Some(thread);
            state.started = true;
            0
        }
        Err(_) => {
            state.pending = None;
            state.busy = false;
            -1
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn debrid_stop() {
    let thread = {
        let _orbit = OrbitLock::acquire();
        let mut state = account();
        state.stop = true;
        unsafe { orbit_state_wake_workers_locked() };
        state.thread.take()
    };
    super::debrid_resolve::stop_cache_requests();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
    {
        let _orbit = OrbitLock::acquire();
        let mut state = account();
        state.connected = false;
        state.key = Secret::EMPTY;
        state.pending = None;
        state.hosts.community.clear();
    }
    super::debrid_web::clear_cache();
}

#[unsafe(no_mangle)]
extern "C" fn debrid_status() -> *mut Json {
    let _orbit = OrbitLock::acquire();
    let state = account();
    let object = unsafe { json::cJSON_CreateObject() };
    let fresh = state.fresh(now());
    let delivery = unsafe { CStr::from_ptr(orbit_debrid_last_delivery_locked()) };
    let last_delivery = if delivery == c"torbox" {
        c"torbox"
    } else {
        c"direct"
    };
    unsafe {
        json::add_text(object, c"provider", c"torbox");
        json::cJSON_AddBoolToObject(object, c"connected".as_ptr(), state.connected.into());
        json::cJSON_AddBoolToObject(object, c"busy".as_ptr(), state.busy.into());
        json::cJSON_AddBoolToObject(object, c"available".as_ptr(), state.started.into());
        json::add_text(object, c"lastDelivery", last_delivery);
        json::add_text(object, c"error", text(&state.error));
        json::cJSON_AddNumberToObject(object, c"checkedAt".as_ptr(), state.checked as f64);
        json::cJSON_AddNumberToObject(object, c"retryAt".as_ptr(), state.retry_at as f64);
        json::cJSON_AddNumberToObject(object, c"revision".as_ptr(), f64::from(state.revision));
    }
    let hosts = unsafe { json::cJSON_AddArrayToObject(object, c"hosts".as_ptr()) };
    for (source, host) in HOST_SOURCES.into_iter().zip(state.hosts.standard) {
        let entry = unsafe { json::cJSON_CreateObject() };
        unsafe {
            json::add_text(entry, c"sourceId", source);
            json::cJSON_AddBoolToObject(
                entry,
                c"available".as_ptr(),
                (fresh && host.available).into(),
            );
            json::cJSON_AddNumberToObject(entry, c"maxFileSize".as_ptr(), host.limit as f64);
            if json::cJSON_AddItemToArray(hosts, entry) == 0 {
                json::cJSON_Delete(entry);
            }
        }
    }
    let domains = unsafe { json::cJSON_AddArrayToObject(object, c"domains".as_ptr()) };
    if fresh {
        for domain in state
            .hosts
            .community
            .iter()
            .filter(|entry| entry.host.available)
        {
            let item = unsafe { json::cJSON_CreateObject() };
            unsafe {
                if json::cJSON_AddStringToObject(item, c"host".as_ptr(), domain.name.as_ptr())
                    .is_null()
                    || json::cJSON_AddNumberToObject(
                        item,
                        c"maxFileSize".as_ptr(),
                        domain.host.limit as f64,
                    )
                    .is_null()
                    || json::cJSON_AddItemToArray(domains, item) == 0
                {
                    json::cJSON_Delete(item);
                }
            }
        }
    }
    object
}

type Failure = (c_int, &'static CStr);

fn action(input: *const Json) -> Result<(), Failure> {
    let action = unsafe { json::text(input, c"action") }.to_bytes();
    let key = unsafe { json::text(input, c"apiKey") };
    if !matches!(action, b"connect" | b"refresh" | b"disconnect") {
        return Err((400, BAD_ACTION));
    }
    if action == b"connect" && !valid_key(key) {
        return Err((400, BAD_KEY));
    }
    let _orbit = OrbitLock::acquire();
    let mut state = account();
    if !state.started || state.stop || unsafe { orbit_queue_stopping() } {
        return Err((503, UNAVAILABLE));
    }
    if state.busy {
        return Err((409, BUSY));
    }
    if action == b"disconnect" {
        private_state::remove(unsafe { orbit_state_dir() }, FILE)
            .map_err(|_| (503, REMOVE_FAILED))?;
        pause_jobs_locked();
        state.key = Secret::EMPTY;
        state.account[0] = 0;
        state.error[0] = 0;
        state.connected = false;
        state.checked = 0;
        state.revision = state.revision.wrapping_add(1);
        drop(state);
        super::debrid_web::clear_cache();
        super::debrid_resolve::clear_cache_requests();
        unsafe { remote_torbox_changed_locked() };
        return if unsafe { state_save_locked() } == 0 {
            Ok(())
        } else {
            Err((503, DISCONNECT_SAVE))
        };
    }
    let now = now();
    if state.retry_at > now {
        return Err((429, WAIT));
    }
    if action == b"refresh" && !state.has_key() {
        return Err((409, CONNECT));
    }
    let key = if action == b"connect" {
        key_secret(key)
    } else {
        state.key.clone()
    };
    state.schedule(key);
    state.error[0] = 0;
    state.retry_at = now.saturating_add(10);
    unsafe { orbit_state_wake_workers_locked() };
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_action(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    match action(input) {
        Ok(()) => 202,
        Err((code, message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            code
        }
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_debrid_account_locked() -> AccountView {
    let state = account();
    AccountView {
        account: state.account,
        connected: state.connected && state.has_key(),
        busy: state.busy,
        fresh: state.fresh(now()) && state.has_key(),
        scheduled: state.next_check != 0,
        has_key: state.has_key(),
        cache_retry_at: state.cache_retry_at,
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_debrid_copy_key_locked(output: *mut c_char) -> bool {
    let state = account();
    let key = state.key.text();
    unsafe { copy_text(output, KEY_CAP, key.to_bytes()) };
    !key.is_empty()
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_debrid_stopped_locked() -> bool {
    account().stop
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_debrid_invalidate_key_locked(key: *const c_char) {
    let mut state = account();
    if unsafe { CStr::from_ptr(key) } == state.key.text() {
        state.checked = 0;
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_debrid_cache_retry_locked(deadline: time_t) {
    let mut state = account();
    state.cache_retry_at = state.cache_retry_at.max(deadline);
}

fn release_domain(release: &Release) -> Option<[c_char; 254]> {
    if release.id() == c"orbit-network-check"
        || text(&release.source) == c"direct-url"
        || unsafe { remote_link_archive_requires_login_locked(release) }
        || (!release.pending()
            && !unsafe { provider_supported(ptr::from_ref(release).cast()) }
            && !unsafe { provider_browser_supported(ptr::from_ref(release).cast()) })
    {
        return None;
    }
    let mut host = [0; 254];
    unsafe { remote_link_host(release, host.as_mut_ptr(), host.len()) }.then_some(host)
}

fn coverage(release: *const Release, revision: bool) -> c_uint {
    {
        let state = account();
        if !state.fresh(now()) || !state.has_key() || (revision && state.busy) {
            return 0;
        }
    }
    let Some(host) = (unsafe { release.as_ref() }).and_then(release_domain) else {
        return 0;
    };
    let state = account();
    if !state.hosts.cover(text(&host).to_bytes()) {
        return 0;
    }
    if revision { state.revision } else { 1 }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn debrid_link_covered_locked(release: *const Release) -> bool {
    coverage(release, false) != 0
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn debrid_cache_revision_locked(release: *const Release) -> c_uint {
    coverage(release, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debrid_covers_specific_hosts_until_the_daily_limit() {
        // host coverage uses the most specific domain on a label boundary
        {
            let hosts = Hosts {
                community: vec![
                    Domain {
                        name: c"example.test".to_owned(),
                        host: Host {
                            available: true,
                            limit: 0,
                        },
                    },
                    Domain {
                        name: c"off.example.test".to_owned(),
                        host: Host {
                            available: false,
                            limit: 0,
                        },
                    },
                ],
                ..Hosts::default()
            };
            assert!(hosts.cover(b"example.test"));
            assert!(hosts.cover(b"other.example.test"));
            assert!(!hosts.cover(b"notexample.test"));
            assert!(!hosts.cover(b"example.test.attacker.test"));
            assert!(!hosts.cover(b"sub.off.example.test"));
            assert_eq!(bare_domain(b"WwW.archive.org"), b"archive.org");
        }
        // daily limits require reported usage below the cap
        {
            assert!(quota(None, None));
            assert!(quota(Some(0), None));
            assert!(quota(Some(1024), Some(1023)));
            assert!(!quota(Some(1024), None));
            assert!(!quota(Some(1024), Some(1024)));
        }
    }
}
