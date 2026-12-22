use std::ffi::{CStr, CString, c_char, c_int};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::ptr;
use std::sync::{Mutex, PoisonError};

use super::{
    extract::copy_text,
    fs,
    http_response::Revision,
    json::{self, Json},
    library_projection::{Owned, Row, add, add_text, current_title_id, flag, number, success},
    library_state::State,
};

unsafe extern "C" {
    fn orbit_library_lock();
    fn orbit_library_unlock();
    fn orbit_library_state_locked() -> State;
    fn orbit_library_request_locked(storage: bool, attempted: i64);
    fn orbit_library_scan_busy_locked(occupied: bool);
    fn orbit_library_follow_scan();
    fn shadowmount_port() -> c_int;
    fn shadowmount_request(
        port: c_int,
        route: *const c_char,
        data: *const c_char,
        bytes: usize,
        error: *mut c_char,
        cap: usize,
    ) -> *mut Json;
    fn library_replacement_snapshot() -> *mut Json;
    fn orbit_state_dir() -> RawFd;
}

impl State {
    fn running(&self) -> bool {
        self.started && !self.stopping
    }

    fn status(&self) -> &CStr {
        super::release::text(&self.status)
    }

    fn can_request(&self, storage: bool) -> bool {
        self.running()
            && if storage {
                !self.storage_busy && !self.storage_pending
            } else {
                !self.busy && !self.pending
            }
    }

    fn request_if_due(&mut self, storage: bool, refresh: bool, now: i64) {
        let last = if storage {
            self.storage_attempted
        } else {
            self.attempted
        };
        let gap = if refresh { 5 } else { 30 };
        if self.can_request(storage) && (last == 0 || now - last >= gap) {
            unsafe { orbit_library_request_locked(storage, now) };
            if storage {
                self.storage_pending = true;
                self.storage_attempted = now;
            } else {
                self.pending = true;
                self.attempted = now;
            }
        }
    }
}

pub(super) struct LibraryLock(std::marker::PhantomData<*mut ()>);

impl LibraryLock {
    pub(super) fn acquire() -> Self {
        unsafe { orbit_library_lock() };
        Self(std::marker::PhantomData)
    }

    pub(super) fn ready(&self) -> bool {
        self.state().status() == c"ready"
    }

    fn state(&self) -> State {
        unsafe { orbit_library_state_locked() }
    }
}

impl Drop for LibraryLock {
    fn drop(&mut self) {
        unsafe { orbit_library_unlock() };
    }
}

pub(super) fn monotonic_seconds() -> i64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::zeroed();
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) };
    unsafe { time.assume_init() }.tv_sec
}

const DISMISSED: &CStr = c"library-dismissed.txt";
const DISMISSED_TEMP: &CStr = c"library-dismissed.txt.tmp";
const KEY_LIMIT: usize = 1199;
static DISMISSED_JOB: Mutex<Vec<u8>> = Mutex::new(Vec::new());

fn job_key(job: Row) -> Vec<u8> {
    let id = (job.member(c"id").number().unwrap_or_default() as i64).to_string();
    let mut key = [
        id.as_bytes(),
        b"|",
        job.text(c"operation").to_bytes(),
        b"|",
        job.text(c"source").to_bytes(),
        b"|",
        job.text(c"destination").to_bytes(),
    ]
    .concat();
    key.truncate(KEY_LIMIT);
    key
}

fn dismissed(job: Row) -> bool {
    if job.0.is_null() || job.flag(c"active") == Some(true) {
        return false;
    }
    let saved = DISMISSED_JOB.lock().unwrap_or_else(PoisonError::into_inner);
    !saved.is_empty() && *saved == job_key(job)
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_library_load_dismissed() {
    let dir = unsafe { orbit_state_dir() };
    let mut contents = Vec::new();
    if let Ok(file) = fs::open_at(
        dir,
        DISMISSED,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        if File::from(file)
            .take(KEY_LIMIT as u64)
            .read_to_end(&mut contents)
            .is_err()
        {
            contents.clear();
        }
        if let Some(end) = contents.iter().position(|&byte| byte == 0) {
            contents.truncate(end);
        }
    }
    *DISMISSED_JOB.lock().unwrap_or_else(PoisonError::into_inner) = contents;
}

fn save_dismissed(dir: RawFd, contents: &[u8]) -> io::Result<()> {
    let mut file = File::from(fs::open_at(
        dir,
        DISMISSED_TEMP,
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW,
        0o600,
    )?);
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    fs::rename(dir, DISMISSED_TEMP, dir, DISMISSED)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_dismiss(input: *const Json, error: *mut c_char, cap: usize) -> c_int {
    let fail = |code, message: &CStr| {
        unsafe { copy_text(error, cap, message.to_bytes()) };
        code
    };
    let Some(id) = Row(input).integer(c"jobId").filter(|&id| id > 0.0) else {
        return fail(
            400,
            /* i18n */ c"Expected a supported action and its current Library identifiers.",
        );
    };
    let locked = LibraryLock::acquire();
    let current = Row(locked.state().storage_job);
    // A result already gone or replaced by another job needs no write.
    if current.member(c"id").number() != Some(id) {
        return 202;
    }
    if current.flag(c"active") == Some(true) {
        return fail(
            409,
            /* i18n */ c"Another Library operation is in progress. Wait for it to finish.",
        );
    }
    let next = job_key(current);
    if save_dismissed(unsafe { orbit_state_dir() }, &next).is_err() {
        return fail(503, /* i18n */ c"Could not save history changes.");
    }
    *DISMISSED_JOB.lock().unwrap_or_else(PoisonError::into_inner) = next;
    202
}

/// File guards need the last known paths even while a refresh is pending.
pub(super) fn guarded_game_paths() -> Option<Vec<CString>> {
    let locked = LibraryLock::acquire();
    let mut state = locked.state();
    state.request_if_due(false, false, monotonic_seconds());
    let mut paths = Vec::new();
    for game in Row(state.games).rows() {
        if game.flag(c"installed") != Some(true) && game.flag(c"mounted") != Some(true) {
            continue;
        }
        let path = game.text(c"path");
        if !path.is_empty() {
            paths.try_reserve(1).ok()?;
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(path.to_bytes_with_nul().len())
                .ok()?;
            bytes.extend_from_slice(path.to_bytes_with_nul());
            paths.push(CString::from_vec_with_nul(bytes).ok()?);
        }
    }
    Some(paths)
}

fn snapshot(refresh: bool, requested: Option<&CStr>) -> Option<Owned> {
    let output = {
        let locked = LibraryLock::acquire();
        let now = monotonic_seconds();
        let mut state = locked.state();
        state.request_if_due(false, refresh, now);
        let output = Owned::object()?;
        let entry = output.ptr();
        let shown = if state.started {
            state.status()
        } else {
            c"unavailable"
        };
        let message = if state.started {
            super::release::text(&state.message)
        } else {
            /* i18n */
            c"Library is unavailable. Restart Orbit to try again."
        };
        add_text(
            entry,
            &[
                (c"status", shown),
                (c"message", message),
                (c"provider", c"ShadowMountPlus"),
                (c"providerVersion", super::release::text(&state.version)),
            ],
        );
        flag(entry, c"busy", state.busy || state.pending);
        flag(
            entry,
            c"stale",
            state.updated != 0 && (state.status() != c"ready" || now - state.refreshed >= 30),
        );
        number(entry, c"checkedAt", state.checked as f64);
        number(entry, c"updatedAt", state.updated as f64);
        let retry = if state.attempted != 0 {
            (5 - (now - state.attempted)).max(0)
        } else {
            0
        };
        number(entry, c"refreshAfter", retry as f64);
        if Revision::Inventory(state.inventory_revision).include(entry, requested)? {
            for (key, value) in [
                (c"games", state.games),
                (c"capabilities", state.capabilities),
            ] {
                add(
                    entry,
                    key,
                    if value.is_null() {
                        Owned::array()?
                    } else {
                        Row(value).duplicate()?
                    },
                )?;
            }
        }
        let action = if state.action.is_null() {
            Owned::null()?
        } else {
            Row(state.action).duplicate()?
        };
        add(entry, c"action", action)?;
        let job = Row(state.storage_job);
        let shown = if job.0.is_null() || dismissed(job) {
            Owned::null()?
        } else {
            job.duplicate()?
        };
        add(entry, c"storageJob", shown)?;
        add_text(
            entry,
            &[(c"storageError", super::release::text(&state.storage_error))],
        );
        flag(entry, c"storageBusy", state.monitor_job);
        flag(
            entry,
            c"scanning",
            state.scanning || (state.follow_until != 0 && now < state.follow_until),
        );
        flag(entry, c"measuring", state.measuring);
        output
    };
    // Replacement snapshots acquire the Orbit/package locks, so take them
    // after releasing the Library mutex.
    if let Some(replacement) = Owned::new(unsafe { library_replacement_snapshot() }) {
        add(output.ptr(), c"replacement", replacement)?;
    }
    Some(output)
}

#[unsafe(no_mangle)]
extern "C" fn library_snapshot(refresh: bool) -> *mut Json {
    inventory(refresh, None)
}

pub(super) fn inventory(refresh: bool, requested: Option<&CStr>) -> *mut Json {
    snapshot(refresh, if refresh { None } else { requested })
        .map_or(ptr::null_mut(), Owned::into_raw)
}

fn storage_snapshot(refresh: bool) -> Option<Owned> {
    let locked = LibraryLock::acquire();
    let now = monotonic_seconds();
    let mut state = locked.state();
    // The storage endpoint also requests a current library inventory.
    state.request_if_due(false, false, now);
    state.request_if_due(true, refresh, now);
    let entry = if state.storage.is_null() {
        let output = Owned::object()?;
        add(output.ptr(), c"drives", Owned::array()?)?;
        add(output.ptr(), c"destinations", Owned::array()?)?;
        output
    } else {
        Row(state.storage).duplicate()?
    };
    flag(
        entry.ptr(),
        c"busy",
        state.storage_busy || state.storage_pending,
    );
    flag(
        entry.ptr(),
        c"stale",
        state.storage_stale
            || (state.storage_attempted != 0 && now - state.storage_attempted >= 30),
    );
    number(entry.ptr(), c"updatedAt", state.storage_updated as f64);
    add_text(
        entry.ptr(),
        &[(c"error", super::release::text(&state.storage_error))],
    );
    Some(entry)
}

#[unsafe(no_mangle)]
extern "C" fn library_storage_snapshot(refresh: bool) -> *mut Json {
    storage_snapshot(refresh).map_or(ptr::null_mut(), Owned::into_raw)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_action_result(request: *const c_char) -> *mut Json {
    let locked = LibraryLock::acquire();
    let action = Row(locked.state().action);
    if action.0.is_null() || action.text(c"id") != unsafe { CStr::from_ptr(request) } {
        return ptr::null_mut();
    }
    action.duplicate().map_or(ptr::null_mut(), Owned::into_raw)
}

fn space_games(root: &CStr) -> Option<Owned> {
    let output = Owned::array()?;
    let locked = LibraryLock::acquire();
    let state = locked.state();
    let caps = Row(state.capabilities);
    if !state.running()
        || state.status() != c"ready"
        || !caps.has(c"delete_game_source")
        || !caps.has(c"storage_job_status")
    {
        return Some(output);
    }
    let can_unmount = caps.has(c"unmount_game");
    for game in Row(state.games).rows() {
        let mounted = game.flag(c"mounted") == Some(true);
        let path = game.text(c"path").to_bytes();
        // The app's own source must never be offered for removal.
        if game.text(c"titleId") == c"PPSA99177"
            || !path
                .strip_prefix(root.to_bytes())
                .is_some_and(|rest| rest.starts_with(b"/"))
            || ![c"onDrive", c"managed", c"canManageSource"]
                .iter()
                .all(|key| game.flag(key) == Some(true))
            || (mounted && !can_unmount)
        {
            continue;
        }
        let Some(size) = game
            .member(c"sizeBytes")
            .number()
            .filter(|&value| value > 0.0)
        else {
            continue;
        };
        let row = Owned::object()?;
        for field in [c"titleId", c"title", c"sourceKey", c"format", c"cover"] {
            add_text(row.ptr(), &[(field, game.text(field))]);
        }
        number(row.ptr(), c"sizeBytes", size);
        flag(
            row.ptr(),
            c"installed",
            game.flag(c"installed") == Some(true),
        );
        flag(row.ptr(), c"mounted", mounted);
        if unsafe { json::cJSON_AddItemToArray(output.ptr(), row.ptr()) } == 0 {
            return None;
        }
        row.into_raw();
    }
    Some(output)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_space_games(root: *const c_char) -> *mut Json {
    space_games(unsafe { CStr::from_ptr(root) }).map_or(ptr::null_mut(), Owned::into_raw)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_icon_url(
    id: *const c_char,
    output: *mut c_char,
    cap: usize,
) -> bool {
    let Some(id) = (unsafe { current_title_id(id) }) else {
        return false;
    };
    let revision = {
        let locked = LibraryLock::acquire();
        let state = locked.state();
        if !state.running() || state.status() != c"ready" {
            return false;
        }
        let Some(game) = Row(state.games)
            .rows()
            .find(|game| game.text(c"titleId") == id)
        else {
            return false;
        };
        let icon = game.text(c"icon").to_bytes();
        let icon = &icon[..icon.len().min(127)];
        let Some(equals) = icon.iter().position(|&byte| byte == b'=') else {
            return false;
        };
        icon[equals + 1..].to_vec()
    };
    let port = unsafe { shadowmount_port() };
    if port == 0 {
        return false;
    }
    // The fragment changes the cache identity without changing the provider request.
    let prefix = format!(
        "http://127.0.0.1:{port}/api/v1/games/icon?title_id={}&size=cover#",
        id.to_string_lossy()
    );
    let url = [prefix.as_bytes(), &revision].concat();
    unsafe { copy_text(output, cap, &url) };
    url.len() < cap
}

struct Scan;
impl Drop for Scan {
    fn drop(&mut self) {
        let _locked = LibraryLock::acquire();
        unsafe { orbit_library_scan_busy_locked(false) };
    }
}

fn start_scan() -> Result<Scan, (c_int, &'static CStr)> {
    let locked = LibraryLock::acquire();
    let state = locked.state();
    if !state.running() {
        return Err((
            -1,
            /* i18n */
            c"Start ShadowMount with its local API enabled, then select Scan with ShadowMount.",
        ));
    }
    if state.completion_scan_busy
        || state.has_command
        || state.monitor_job
        || state.storage_busy
        || matches!(
            Row(state.action).text(c"state").to_bytes(),
            b"queued" | b"running"
        )
    {
        return Err((
            2,
            /* i18n */
            c"Waiting for the current Library action before scanning with ShadowMount.",
        ));
    }
    unsafe { orbit_library_scan_busy_locked(true) };
    Ok(Scan)
}

fn read_api(
    port: c_int,
    route: &CStr,
    body: &CStr,
    message: *mut c_char,
    cap: usize,
) -> Option<Owned> {
    if port == 0 {
        return None;
    }
    Owned::new(unsafe { shadowmount_request(port, route.as_ptr(), body.as_ptr(), 0, message, cap) })
}

fn manual_request(path: &CStr) -> Option<CString> {
    let body = Owned::object()?;
    add_text(body.ptr(), &[(c"path", path)]);
    let printed = unsafe { json::cJSON_PrintUnformatted(body.ptr()) };
    if printed.is_null() {
        return None;
    }
    let result = unsafe { CStr::from_ptr(printed) }.to_owned();
    unsafe { json::cJSON_free(printed.cast()) };
    Some(result)
}

fn completed_scan(
    path: &CStr,
    request: bool,
    manual: bool,
    message: *mut c_char,
    cap: usize,
) -> c_int {
    let reply = |code, text: &CStr| {
        unsafe { copy_text(message, cap, text.to_bytes()) };
        code
    };
    let _scan = match start_scan() {
        Ok(scan) => scan,
        Err((code, message)) => return reply(code, message),
    };
    let port = unsafe { shadowmount_port() };
    let version = read_api(port, c"version", c"{}", ptr::null_mut(), 0);
    let version = version.as_ref().map_or(Row(ptr::null()), Owned::row);
    let caps = version.member(c"capabilities");
    let by_path = manual && caps.has(c"add_manual_source");
    let api = version.member(c"api_version").number().unwrap_or_default() as i64;
    let compatible =
        success(version) && api == 1 && caps.has(c"list_games") && (by_path || caps.has(c"rescan"));
    if !compatible {
        return reply(-1, /* i18n */ c"ShadowMount is unavailable. Start it with its local API enabled, then select Scan with ShadowMount.");
    }
    if manual
        && !by_path
        && !path
            .to_bytes()
            .windows(b"/homebrew/".len())
            .any(|part| part == b"/homebrew/")
    {
        return reply(-1, /* i18n */ c"This ShadowMount version adds games only from a homebrew folder. Update ShadowMount, or move the game into homebrew.");
    }
    if request {
        let response = if by_path {
            manual_request(path).and_then(|body| read_api(port, c"manual/add", &body, message, cap))
        } else {
            read_api(port, c"scan", c"{\"reset_attempts\":false}", message, cap)
        };
        if !response
            .as_ref()
            .is_some_and(|result| success(result.row()))
        {
            return reply(
                -1,
                if by_path {
                    /* i18n */
                    c"ShadowMount could not add this game. Check Library before trying again."
                } else {
                    /* i18n */
                    c"Could not confirm the ShadowMount scan. Check Library before trying again."
                },
            );
        }
        unsafe { orbit_library_follow_scan() };
    }

    let inventory = read_api(
        port,
        c"games",
        c"{\"include_size\":false}",
        ptr::null_mut(),
        0,
    );
    let inventory = inventory.as_ref().map_or(Row(ptr::null()), Owned::row);
    let registered = success(inventory)
        && inventory
            .member(c"games")
            .rows()
            .any(|game| game.text(c"path") == path && game.flag(c"installed") == Some(true));
    {
        let _locked = LibraryLock::acquire();
        unsafe { orbit_library_request_locked(false, -1) };
    }
    if registered {
        reply(
            0,
            /* i18n */ c"Registered by ShadowMount. Check your PS5 home screen.",
        )
    } else {
        reply(
            1,
            /* i18n */ c"Scan requested. Waiting for ShadowMount to register the game…",
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_scan_completed(
    path: *const c_char,
    request: bool,
    manual: bool,
    message: *mut c_char,
    cap: usize,
) -> c_int {
    completed_scan(
        unsafe { CStr::from_ptr(path) },
        request,
        manual,
        message,
        cap,
    )
}
