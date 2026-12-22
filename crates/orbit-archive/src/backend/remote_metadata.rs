use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    catalog_view::provider_changed_locked,
    release::{Release, set, text},
    remote_catalog::pspkg_platform,
    remote_mirrors::{Metadata as MirrorMetadata, rebuild_mirrors_locked},
    remote_routes::LiveCatalog,
    remote_saved::{provider_link_url, remote_metadata_option},
    state_lock::OrbitLock,
};

include!(concat!(env!("OUT_DIR"), "/remote_metadata.rs"));

pub(super) const CAPACITY: usize = 512;

unsafe extern "C" {
    fn archive_account_signed_in() -> bool;
    fn debrid_cache_revision_locked(release: *const Release) -> c_uint;
    fn debrid_link_covered_locked(release: *const Release) -> bool;
    fn debrid_size_allowed(size: i64) -> bool;
    fn debrid_web_metadata(
        release: *const Release,
        revision: c_uint,
        check_account_list: bool,
        size: *mut i64,
        retry_at: *mut libc::time_t,
    ) -> bool;
    fn remote_download_metadata(release: *const Release, file: *mut FileMetadata) -> bool;
    fn remote_archive_url(url: *const c_char) -> bool;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn orbit_state_stopping_locked() -> bool;
    fn orbit_remote_clear_rows_locked();
}

impl FileMetadata {
    pub(super) const EMPTY: Self = unsafe { std::mem::zeroed() };
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Empty,
    Queued,
    Loading,
    Done,
}

use Phase::{Done, Empty, Loading, Queued};

#[derive(Clone, Copy)]
pub(super) struct Request {
    id: [c_char; 24],
    pub(super) phase: Phase,
    sequence: u32,
    expires: libc::time_t,
    pub(super) file: FileMetadata,
    mirror_size: i64,
    torbox_phase: Phase,
    torbox_revision: c_uint,
    retry_at: libc::time_t,
    torbox_cached: bool,
    torbox_size: i64,
}

impl Request {
    const EMPTY: Self = Self {
        id: [0; 24],
        phase: Empty,
        sequence: 0,
        expires: 0,
        file: FileMetadata::EMPTY,
        mirror_size: 0,
        torbox_phase: Empty,
        torbox_revision: 0,
        retry_at: 0,
        torbox_cached: false,
        torbox_size: 0,
    };

    fn id(&self) -> &CStr {
        text(&self.id)
    }

    fn current(&self, now: libc::time_t) -> bool {
        self.phase == Done && self.expires > now
    }

    fn missing(&self, now: libc::time_t) -> bool {
        self.current(now) && self.file.status == Status::Missing
    }
}

struct Cache {
    entries: [Request; CAPACITY],
    sequence: u32,
    next_missing_expiry: libc::time_t,
}

impl Cache {
    const EMPTY: Self = Self {
        entries: [Request::EMPTY; CAPACITY],
        sequence: 0,
        next_missing_expiry: 0,
    };

    // Expiry alone can make a hidden row visible again. Recompute the
    // deadline once when due, leaving ordinary generation reads constant-time.
    fn expire_missing(&mut self, now: libc::time_t) -> bool {
        if self.next_missing_expiry == 0 || self.next_missing_expiry > now {
            return false;
        }
        self.next_missing_expiry = self.entries.iter()
            .filter(|entry| entry.missing(now))
            .map(|entry| entry.expires)
            .min()
            .unwrap_or(0);
        true
    }

    fn cached(&self, id: &CStr, now: libc::time_t) -> Option<(usize, Request)> {
        self.entries
            .iter()
            .copied()
            .enumerate()
            .find(|(_, request)| request.current(now) && request.id() == id)
    }

    fn enqueue(&mut self, id: &CStr, now: libc::time_t) -> Option<(usize, Request, Effects)> {
        self.lookup_or_enqueue(id, now, || true)
    }

    fn lookup_or_enqueue(
        &mut self,
        id: &CStr,
        now: libc::time_t,
        eligible: impl FnOnce() -> bool,
    ) -> Option<(usize, Request, Effects)> {
        let mut slot = None;
        for (index, request) in self.entries.iter().enumerate() {
            if request.id() == id {
                if request.current(now) {
                    return Some((index, *request, Effects::NONE));
                }
                if request.phase != Done {
                    return eligible().then_some((index, *request, Effects::NONE));
                }
                slot = Some(index);
                break;
            }
            if request.phase == Empty
                || (request.phase == Done
                    && slot.is_none_or(|previous| {
                        let previous: &Request = &self.entries[previous];
                        previous.phase != Empty && request.expires < previous.expires
                    }))
            {
                slot = Some(index);
            }
        }
        if !eligible() {
            return None;
        }
        let index = slot?;
        let request = &mut self.entries[index];
        let mut effects = Effects {
            wake: true,
            invalidate: request.missing(now) || request.file.archive_requires_login,
            rebuild: false,
        };
        let same = request.id() == id;
        self.sequence = self.sequence.wrapping_add(1);
        let mut queued = Request {
            phase: Queued,
            sequence: self.sequence,
            ..Request::EMPTY
        };
        set(&mut queued.id, id.to_bytes());
        if same {
            queued.file = request.file;
            queued.mirror_size = request.mirror_size;
        } else {
            effects.rebuild = request.mirror_size != 0 || request.file.filename[0] != 0;
        }
        *request = queued;
        Some((index, queued, effects))
    }

    fn complete(&mut self, index: usize, file: FileMetadata, now: libc::time_t) -> Effects {
        let request = &mut self.entries[index];
        let size_changed =
            file.status == Status::Found && file.size > 0 && request.mirror_size != file.size;
        let rebuild = request.id().to_bytes().starts_with(b"rs-")
            && (size_changed
                || request.file.exact != file.exact
                || request.file.size != file.size
                || text(&request.file.filename) != text(&file.filename)
                || text(&request.file.format) != text(&file.format)
                || text(&request.file.compression) != text(&file.compression));
        if size_changed {
            request.mirror_size = file.size;
        }
        let access_changed = request.file.archive_requires_login != file.archive_requires_login
            || (request.file.status == Status::ArchiveLogin)
                != (file.status == Status::ArchiveLogin);
        request.file = file;
        let missing = file.status == Status::Missing;
        request.expires = now
            + if file.size != 0 || file.filename[0] != 0 || missing {
                1800
            } else {
                300
            };
        request.phase = Done;
        if missing && (self.next_missing_expiry == 0 || request.expires < self.next_missing_expiry)
        {
            self.next_missing_expiry = request.expires;
        }
        Effects {
            rebuild,
            invalidate: missing || access_changed,
            wake: false,
        }
    }

    fn select(&mut self, now: libc::time_t) -> Selection {
        let mut torbox = None;
        let mut wake = None;
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.phase == Queued {
                self.entries[index].phase = Loading;
                return Selection::Probe(index, self.entries[index]);
            }
            if entry.phase == Done && entry.torbox_phase == Queued {
                if entry.retry_at > now {
                    wake = Some(wake.map_or(entry.retry_at, |previous: libc::time_t| {
                        previous.min(entry.retry_at)
                    }));
                } else if torbox.is_none() {
                    torbox = Some(index);
                }
            }
        }
        if let Some(index) = torbox {
            self.entries[index].torbox_phase = Loading;
            Selection::Torbox(index, self.entries[index])
        } else {
            Selection::Wait(wake)
        }
    }
}

static CACHE: Mutex<Cache> = Mutex::new(Cache::EMPTY);
static GENERATION: AtomicUsize = AtomicUsize::new(0);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn now() -> libc::time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

fn invalidate(id: Option<&CStr>, provider: bool, mirrors: bool) {
    GENERATION.fetch_add(1, Ordering::Relaxed);
    provider_changed_locked(id, provider, mirrors);
}

struct Effects {
    rebuild: bool,
    invalidate: bool,
    wake: bool,
}

impl Effects {
    const NONE: Self = Self {
        rebuild: false,
        invalidate: false,
        wake: false,
    };

    fn apply(self, id: Option<&CStr>) {
        let changed = self.rebuild && rebuild_mirrors_locked();
        if self.invalidate || changed {
            invalidate(id, self.invalidate, changed);
        }
        if self.wake {
            signal(false);
        }
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn remote_sources_generation_locked() -> c_ulong {
    if lock(&CACHE).expire_missing(now()) {
        invalidate(None, true, false);
    }
    GENERATION.load(Ordering::Relaxed) as c_ulong
}

#[unsafe(no_mangle)]
extern "C" fn remote_torbox_changed_locked() {
    if lock(&CACHE).next_missing_expiry != 0 {
        invalidate(None, true, false);
    }
}

pub(super) fn cached(id: &CStr, now: libc::time_t) -> Option<(usize, Request)> {
    lock(&CACHE).cached(id, now)
}

/// Defer URL parsing until a miss. Even a full cache keeps an eligible
/// option pending so the next request can try for a slot.
pub(super) fn lookup_option(
    route: &Release,
    now: libc::time_t,
) -> (Option<(usize, Request)>, bool) {
    let mut pending = false;
    let entry = lock(&CACHE).lookup_or_enqueue(route.id(), now, || {
        pending = unsafe { remote_metadata_option(route) };
        pending
    });
    let request = entry.map(|(index, request, effects)| {
        effects.apply(None);
        (index, request)
    });
    (request, pending)
}

fn enqueue(id: &CStr, now: libc::time_t) -> Option<(usize, Request)> {
    let (index, request, effects) = lock(&CACHE).enqueue(id, now)?;
    effects.apply(None);
    Some((index, request))
}

pub(super) fn running() -> bool {
    WORKER_COUNT.load(Ordering::Relaxed) != 0
}

pub(super) fn active_release(id: &CStr, output: &mut Release) -> bool {
    let r = unsafe { release_find_into_locked(id.as_ptr(), output) };
    if !unsafe { source_enabled_locked(r.cast()) } {
        return false;
    }
    // The native lookup may return the caller's buffer or the live record.
    if !ptr::eq(r, output) {
        *output = unsafe { *r };
    }
    true
}

pub(super) fn cache_revision(release: &Release) -> c_uint {
    unsafe { debrid_cache_revision_locked(release) }
}

pub(super) fn allowed_size(size: i64) -> bool {
    unsafe { debrid_size_allowed(size) }
}

pub(super) fn queue_torbox(index: usize, revision: c_uint) -> (bool, bool, bool) {
    let mut cache = lock(&CACHE);
    let entry = &mut cache.entries[index];
    let changed = entry.torbox_revision != revision;
    if changed {
        entry.torbox_revision = revision;
        entry.retry_at = 0;
        entry.torbox_cached = false;
        entry.torbox_size = 0;
        entry.torbox_phase = Queued;
    }
    let undersized = !allowed_size(entry.torbox_size);
    let outcome = (
        entry.torbox_phase != Done,
        entry.torbox_cached && !undersized,
        undersized,
    );
    drop(cache);
    if changed {
        signal(false);
    }
    outcome
}

fn canonical_id<'a>(catalog: &'a LiveCatalog, release: &'a Release) -> &'a CStr {
    if release.remote_alias[0] != 0
        && let Some(live) = catalog.find(release.id())
    {
        catalog.canonical(live).id()
    } else {
        release.id()
    }
}

pub(super) fn archive_blocked(request: Option<&Request>, now: libc::time_t) -> bool {
    request.is_some_and(|request| {
        request.file.archive_requires_login
            && (!unsafe { archive_account_signed_in() }
                || (request.current(now) && request.file.status == Status::ArchiveLogin))
    })
}

fn archive_request(release: &Release) -> Option<Request> {
    if !unsafe { remote_archive_url(provider_link_url(release)) } {
        return None;
    }
    let catalog = LiveCatalog;
    let id = canonical_id(&catalog, release);
    lock(&CACHE)
        .entries
        .iter()
        .find(|request| request.file.archive_requires_login && request.id() == id)
        .copied()
}

fn provider_missing(release: &Release, now: libc::time_t) -> bool {
    let catalog = LiveCatalog;
    let id = canonical_id(&catalog, release);
    let cache = lock(&CACHE);
    cache.next_missing_expiry != 0
        && cache
            .entries
            .iter()
            .any(|request| request.missing(now) && request.id() == id)
}

pub(super) fn torbox_size(release: &Release) -> Option<i64> {
    let catalog = LiveCatalog;
    let (_, request) = cached(catalog.canonical(release).id(), now())?;
    if !request.torbox_cached {
        return None;
    }
    let revision = cache_revision(release);
    (revision != 0 && request.torbox_revision == revision).then_some(request.torbox_size)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_torbox_size_locked(release: *const Release) -> i64 {
    torbox_size(unsafe { &*release }).unwrap_or(0)
}

pub(super) fn unsupported(release: &Release) -> bool {
    let catalog = LiveCatalog;
    cached(catalog.canonical(release).id(), now())
        .is_some_and(|(_, request)| request.file.status == Status::Unsupported)
}

pub(super) fn missing(release: &Release) -> bool {
    let now = now();
    archive_blocked(archive_request(release).as_ref(), now) || provider_missing(release, now)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_link_missing_locked(release: *const c_void) -> bool {
    missing(unsafe { &*release.cast::<Release>() })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_link_listed_locked(release: *const Release) -> bool {
    let release = unsafe { &*release };
    let now = now();
    !archive_blocked(archive_request(release).as_ref(), now)
        && (!provider_missing(release, now)
            || (unsafe { debrid_link_covered_locked(release) }
                && allowed_size(torbox_size(release).unwrap_or(0))))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_link_archive_requires_login_locked(release: *const Release) -> bool {
    archive_request(unsafe { &*release }).is_some()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_mark_missing_locked(release: *const Release) {
    if !unsafe { source_enabled_locked(release.cast()) } || unsafe { (*release).id[0] == 0 } {
        return;
    }
    let mut storage = Release::empty();
    let catalog = LiveCatalog;
    let live = unsafe { release_find_into_locked((*release).id.as_ptr(), &mut storage).as_ref() };
    let release = live.map_or(unsafe { &*release }, |live| catalog.canonical(live));
    let now = now();
    if let Some((index, request)) = enqueue(release.id(), now)
        && !request.missing(now)
    {
        let file = FileMetadata {
            status: Status::Missing,
            attempted: true,
            ..FileMetadata::EMPTY
        };
        let effects = lock(&CACHE).complete(index, file, now);
        effects.apply(Some(release.id()));
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_library_filename_locked(
    release: *const Release,
    request: bool,
) -> *const c_char {
    if !unsafe { remote_metadata_option(release) } {
        return c"".as_ptr();
    }
    let id = unsafe { &*release }.id();
    let now = now();
    let entry = if request && running() {
        enqueue(id, now)
    } else {
        cached(id, now)
    };
    if let Some((index, entry)) = entry
        && entry.phase == Done
    {
        return lock(&CACHE).entries[index].file.filename.as_ptr();
    }
    c"".as_ptr()
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn remote_archive_account_changed_locked() {
    let mut rebuild = false;
    for index in 0..CAPACITY {
        let entry = lock(&CACHE).entries[index];
        if entry.phase == Empty {
            continue;
        }
        let mut storage = Release::empty();
        let r = unsafe { release_find_into_locked(entry.id.as_ptr(), &mut storage).as_ref() };
        if !r.is_some_and(|r| unsafe { remote_archive_url(provider_link_url(r)) }) {
            continue;
        }
        let mut cache = lock(&CACHE);
        rebuild |= entry.mirror_size > 0;
        let request = &mut cache.entries[index];
        *request = Request::EMPTY;
        if entry.file.archive_requires_login {
            request.id = entry.id;
            request.phase = Done;
            request.file.archive_requires_login = true;
        }
    }
    Effects {
        rebuild,
        invalidate: true,
        wake: false,
    }
    .apply(None);
}

pub(super) fn mirror_size(release: &Release) -> i64 {
    if release.size != 0 {
        return release.size;
    }
    lock(&CACHE)
        .entries
        .iter()
        .find(|request| request.id() == release.id())
        .map_or(0, |request| request.mirror_size)
}

pub(super) fn exact_mirror(id: &CStr) -> Option<FileMetadata> {
    lock(&CACHE)
        .entries
        .iter()
        .find(|request| {
            let file = &request.file;
            request.id() == id
                && file.status == Status::Found
                && file.exact
                && file.size > 0
                && file.filename[0] != 0
                && file.format[0] != 0
        })
        .map(|request| request.file)
}

pub(super) fn mirror_metadata(out: &mut [std::mem::MaybeUninit<MirrorMetadata>]) -> usize {
    let cache = lock(&CACHE);
    let mut used = 0;
    for request in &cache.entries {
        let file = &request.file;
        if request.mirror_size == 0 && file.filename[0] == 0 {
            continue;
        }
        let Some(slot) = out.get_mut(used) else { break };
        slot.write(MirrorMetadata {
            id: request.id.as_ptr(),
            filename: file.filename.as_ptr(),
            format: file.format.as_ptr(),
            compression: file.compression.as_ptr(),
            size: file.size,
            exact: file.exact,
        });
        used += 1;
    }
    used
}

enum Selection {
    Probe(usize, Request),
    Torbox(usize, Request),
    Wait(Option<libc::time_t>),
}

static SIGNAL: Mutex<u64> = Mutex::new(0);
static CHANGED: Condvar = Condvar::new();
static STOP: AtomicBool = AtomicBool::new(false);
static WORKER_COUNT: AtomicUsize = AtomicUsize::new(0);
static WORKERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

pub(super) fn signal(all: bool) {
    let mut revision = lock(&SIGNAL);
    *revision = revision.wrapping_add(1);
    if all {
        CHANGED.notify_all();
    } else {
        CHANGED.notify_one();
    }
}

fn wait_for_work(ticket: u64, wake: Option<libc::time_t>) {
    let expiry = super::remote_probe::expire_metadata(Some(Instant::now()));
    let timeout = wake
        .map(|time| Duration::from_secs(time.saturating_sub(now()).max(0) as u64))
        .into_iter()
        .chain(expiry.map(|time| time.saturating_duration_since(Instant::now())))
        .min();
    let revision = lock(&SIGNAL);
    let unchanged = |value: &mut u64| *value == ticket && !STOP.load(Ordering::Relaxed);
    if let Some(timeout) = timeout {
        drop(
            CHANGED
                .wait_timeout_while(revision, timeout, unchanged)
                .unwrap_or_else(PoisonError::into_inner),
        );
    } else {
        drop(
            CHANGED
                .wait_while(revision, unchanged)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

fn probe(index: usize, request: Request, lock_held: OrbitLock) {
    let mut release = Release::empty();
    let enabled = active_release(request.id(), &mut release)
        && pspkg_platform(text(&release.remote_catalog_id)).is_none();
    drop(lock_held);
    let mut file = FileMetadata::EMPTY;
    if enabled {
        unsafe { remote_download_metadata(&release, &mut file) };
    }
    let _lock = OrbitLock::acquire();
    let mut cache = lock(&CACHE);
    let current = &cache.entries[index];
    if current.phase == Loading && current.sequence == request.sequence {
        let effects = cache.complete(index, file, now());
        drop(cache);
        effects.apply(Some(request.id()));
    }
}

fn check_torbox(index: usize, request: Request, lock_held: OrbitLock) {
    let mut release = Release::empty();
    let enabled = request.expires > now() && active_release(request.id(), &mut release);
    let check_account_list = release.size == 0 && !request.file.exact;
    if release.size == 0 && request.file.exact {
        release.size = request.file.size;
    }
    if release.filename[0] == 0 {
        release.filename = request.file.filename;
    }
    drop(lock_held);
    let mut size = 0;
    let mut retry_at = 0;
    let cached = enabled
        && unsafe {
            debrid_web_metadata(
                &release,
                request.torbox_revision,
                check_account_list,
                &mut size,
                &mut retry_at,
            )
        };
    let _lock = OrbitLock::acquire();
    let mut cache = lock(&CACHE);
    let current = &mut cache.entries[index];
    if current.sequence == request.sequence && current.torbox_revision == request.torbox_revision {
        current.retry_at = retry_at;
        current.torbox_phase = if retry_at == 0 { Done } else { Queued };
        current.torbox_cached = cached;
        current.torbox_size = size;
        let missing = current.missing(now());
        drop(cache);
        if missing && !allowed_size(size) {
            invalidate(Some(request.id()), true, false);
        }
    }
}

fn worker() {
    loop {
        let guard = OrbitLock::acquire();
        if STOP.load(Ordering::Relaxed) || unsafe { orbit_state_stopping_locked() } {
            return;
        }
        let next = lock(&CACHE).select(now());
        match next {
            Selection::Probe(index, request) => probe(index, request, guard),
            Selection::Torbox(index, request) => check_torbox(index, request, guard),
            Selection::Wait(wake) => {
                let ticket = *lock(&SIGNAL);
                drop(guard);
                wait_for_work(ticket, wake);
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn remote_sources_start() -> c_int {
    let mut workers = lock(&WORKERS);
    if !workers.is_empty() {
        return 0;
    }
    let _guard = OrbitLock::acquire();
    STOP.store(false, Ordering::Relaxed);
    for index in 0..2 {
        if let Ok(worker) = Builder::new()
            .name(format!("orbit-metadata-{index}"))
            .stack_size(1024 * 1024)
            .spawn(worker)
        {
            workers.push(worker);
        }
    }
    WORKER_COUNT.store(workers.len(), Ordering::Relaxed);
    if workers.is_empty() { -1 } else { 0 }
}

#[unsafe(no_mangle)]
extern "C" fn remote_sources_stop() {
    let mut workers = lock(&WORKERS);
    STOP.store(true, Ordering::Relaxed);
    signal(true);
    for worker in workers.drain(..) {
        let _ = worker.join();
    }
    super::remote_probe::expire_metadata(None);
    let _guard = OrbitLock::acquire();
    WORKER_COUNT.store(0, Ordering::Relaxed);
    lock(&CACHE).entries.fill(Request::EMPTY);
    unsafe { orbit_remote_clear_rows_locked() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_or_missing_metadata_is_invalidated_and_probed_again() {
        // an expired request reuses its slot and retains verified size until the next probe
        {
            let mut cache = Cache::EMPTY;
            let (index, first, _) = cache.enqueue(c"rs-example", 100).unwrap();
            let file = FileMetadata {
                status: Status::Found,
                size: 1024,
                ..FileMetadata::EMPTY
            };
            assert!(cache.complete(index, file, 100).rebuild);
            assert!(cache.cached(c"rs-example", 1899).is_some());
            let (next, queued, effects) = cache.enqueue(c"rs-example", 1900).unwrap();
            assert_eq!(next, index);
            assert_ne!(queued.sequence, first.sequence);
            assert_eq!(queued.mirror_size, 1024);
            assert!(queued.phase == Queued);
            assert!(effects.wake);
        }
        // Repeat pending and completed polls without waking a second worker.
        {
            let mut cache = Cache::EMPTY;
            let (index, _, _) = cache.enqueue(c"rs-poll", 100).unwrap();
            assert!(cache.lookup_or_enqueue(c"rs-poll", 100, || false).is_none());
            let (_, request, effects) = cache.enqueue(c"rs-poll", 101).unwrap();
            assert!(request.phase == Queued && !effects.wake);
            assert!(matches!(cache.select(101), Selection::Probe(_, _)));
            let (_, request, effects) = cache.enqueue(c"rs-poll", 102).unwrap();
            assert!(request.phase == Loading && !effects.wake);
            for (position, slot) in cache.entries.iter_mut().enumerate() {
                if position != index {
                    slot.phase = Loading;
                    set(&mut slot.id, format!("rs-busy-{position}").as_bytes());
                }
            }
            assert!(cache.enqueue(c"rs-full", 102).is_none());
            cache.complete(index, FileMetadata::EMPTY, 103);
            let (_, request, effects) = cache
                .lookup_or_enqueue(c"rs-poll", 104, || panic!("unneeded eligibility check"))
                .unwrap();
            assert!(request.phase == Done && !effects.wake);
        }
        // marking a provider missing expires and invalidates its view
        {
            let mut cache = Cache::EMPTY;
            let (index, _, _) = cache.enqueue(c"rs-missing", 50).unwrap();
            let file = FileMetadata {
                status: Status::Missing,
                attempted: true,
                ..FileMetadata::EMPTY
            };
            let effects = cache.complete(index, file, 50);
            assert!(effects.invalidate);
            assert_eq!(cache.next_missing_expiry, 1850);
            assert!(cache.entries[index].missing(1849));
            assert!(!cache.entries[index].missing(1850));
            // Expiry is observable without another probe or an unrelated change.
            assert!(!cache.expire_missing(1849));
            assert!(cache.expire_missing(1850));
            assert!(!cache.expire_missing(1851));
        }
    }

    #[test]
    fn provider_probes_precede_torbox_work_and_backoff_has_a_wake_deadline() {
        let mut cache = Cache::EMPTY;
        let (index, _, _) = cache.enqueue(c"rs-torbox", 100).unwrap();
        cache.complete(index, FileMetadata::EMPTY, 100);
        cache.entries[index].torbox_phase = Queued;
        cache.entries[index].retry_at = 120;
        let (probe, _, _) = cache.enqueue(c"rs-provider", 100).unwrap();
        assert!(matches!(cache.select(121), Selection::Probe(selected, _) if selected == probe));
        assert!(matches!(cache.select(119), Selection::Wait(Some(120))));
        assert!(matches!(cache.select(120), Selection::Torbox(selected, _) if selected == index));
    }
}
