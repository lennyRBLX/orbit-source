//! Per-attempt transfer state. The queue owns native jobs, while Rust owns the
//! attempt, probes, range pieces, and scratch response and validator state.
use std::{
    ffi::{CStr, c_char, c_int, c_long, c_uint, c_void},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    download_policy::{DownloadHealth, Policy},
    release::{Release, set, text},
    state_lock::OrbitLock,
    transfer_attempt::{Frame, orbit_transfer_attempt},
    transfer_curl::{
        RequestInput, SocketInput, effective, orbit_transfer_address_allowed,
        orbit_transfer_guarded, range,
    },
    transfer_disk::Disk,
    transfer_http::{BodyContext, Context, ProgressContext, Response},
    transfer_mirror::Request,
    transfer_probe::{Kind, State},
    transfer_ranges::{Layout, Range, RetryPolicy},
    transfer_writer::{BUFFER_BYTES, TransferWriter, transfer_writer_failed},
};

const MAX_RANGES: usize = 64;
const DIRECT_CAPACITY: usize = 8192;

#[repr(C)]
struct JobRoute {
    etag: *const c_char,
    modified: *const c_char,
    torbox: bool,
}

#[repr(C)]
struct JobDisk {
    filename: *const c_char,
    durable: *const i64,
    archive_ready: bool,
    segmented: bool,
    resume_recorded: bool,
    keep_packed: bool,
    mirror: bool,
}

#[repr(C)]
struct JobSeed {
    release: *const Release,
    ranges: *const i64,
    policy: Policy,
}

#[repr(C)]
struct Settings {
    agent: *const c_char,
    viking_agent: *const c_char,
    use_socket_callback: bool,
    allow_test_http: bool,
}

unsafe extern "C" {
    fn orbit_transfer_job_route(job: *const c_void) -> JobRoute;
    fn orbit_transfer_job_disk(job: *const c_void) -> JobDisk;
    fn orbit_transfer_job_seed_locked(job: *mut c_void) -> JobSeed;
    fn orbit_transfer_job_stopped(job: *const c_void) -> bool;
    fn orbit_transfer_options() -> Settings;
    fn orbit_transfer_job_ranges(job: *const c_void) -> c_uint;
    fn orbit_transfer_job_connections(job: *const c_void) -> c_uint;
    fn orbit_transfer_job_retry_policy_locked(job: *const c_void) -> RetryPolicy;
    fn orbit_transfer_range_attempt_locked(job: *mut c_void, attempts: c_uint);
    fn orbit_transfer_job_save_layout_locked(job: *mut c_void, count: c_uint, offset: i64)
    -> c_int;
    fn orbit_transfer_job_fetch_size_locked(job: *mut c_void, length: i64) -> c_int;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn transfer_writer_start(
        job: *mut c_void,
        fd: c_int,
        started: f64,
        error: *mut c_char,
        cap: usize,
    ) -> *mut c_void;
    fn OPENSSL_cleanse(pointer: *mut c_void, length: usize);
}

struct StorageUrl(Box<[c_char]>);

impl Drop for StorageUrl {
    fn drop(&mut self) {
        unsafe { OPENSSL_cleanse(self.0.as_mut_ptr().cast(), self.0.len()) };
    }
}

pub(super) struct Transfer {
    job: *mut c_void,
    release: *mut Release,
    fd: c_int,
    response: Response,
    offset: i64,
    written: i64,
    limit: i64,
    live: [i64; MAX_RANGES],
    writer: *mut TransferWriter,
    window: *mut u8,
    connections: c_uint,
    owner: *mut Transfer,
    segment: c_int,
    probe: bool,
    range_probe: bool,
    capture_probe: bool,
    link_probe: bool,
    cancel: *const AtomicBool,
    handle: *mut c_void,
    started: f64,
    policy: Policy,
    health: DownloadHealth,
    network_bytes: i64,
    stalled: bool,
    direct: Option<StorageUrl>,
    via_direct: bool,
    benchmark: Option<Box<Benchmark>>,
    socket_before: c_int,
    socket_after: c_int,
    socket_error: c_int,
}

impl Default for Transfer {
    fn default() -> Self {
        Self {
            job: ptr::null_mut(),
            release: ptr::null_mut(),
            fd: -1,
            response: Response::default(),
            offset: 0,
            written: 0,
            limit: 0,
            live: [0; MAX_RANGES],
            writer: ptr::null_mut(),
            window: ptr::null_mut(),
            connections: 0,
            owner: ptr::null_mut(),
            segment: 0,
            probe: false,
            range_probe: false,
            capture_probe: false,
            link_probe: false,
            cancel: ptr::null(),
            handle: ptr::null_mut(),
            started: 0.0,
            policy: Policy::EMPTY,
            health: DownloadHealth {
                since: 0.0,
                bytes: 0,
            },
            network_bytes: 0,
            stalled: false,
            direct: None,
            via_direct: false,
            benchmark: None,
            socket_before: 0,
            socket_after: 0,
            socket_error: 0,
        }
    }
}

impl Transfer {
    fn job(&self) -> JobRoute {
        // Synthetic header probes have no queue job.
        unsafe { orbit_transfer_job_route(self.job) }
    }

    fn release(&self) -> &Release {
        // Request allocation is always paired with an owner of the Release.
        unsafe { &*self.release }
    }

    fn span(&self) -> i64 {
        self.benchmark
            .as_ref()
            .filter(|bench| bench.span > 0)
            .map_or(self.release().size, |bench| bench.span)
    }

    fn guarded(&self, torbox: bool) -> bool {
        unsafe { orbit_transfer_guarded(self.release, torbox) }
    }

    fn remote(&self) -> bool {
        text(&self.release().source) == c"remote"
    }

    fn verified(&self) -> bool {
        text(&self.release().source) == c"direct-url" || self.remote() && self.release().remote_page
    }
}

fn owner(transfer: *mut Transfer) -> *mut Transfer {
    let owner = unsafe { (*transfer).owner };
    if owner.is_null() { transfer } else { owner }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_transfer_clock() -> f64 {
    let mut stamp = std::mem::MaybeUninit::<libc::timespec>::uninit();
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, stamp.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    let stamp = unsafe { stamp.assume_init() };
    stamp.tv_sec as f64 + stamp.tv_nsec as f64 / 1_000_000_000.0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_controlled(transfer: *mut Transfer) -> bool {
    let current = unsafe { &*transfer };
    if unsafe { orbit_transfer_job_stopped(current.job) }
        || unsafe { current.cancel.as_ref() }.is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return true;
    }
    let owner = unsafe { &*owner(transfer) };
    if owner
        .benchmark
        .as_ref()
        .is_some_and(|b| b.deadline > 0.0 && orbit_transfer_clock() >= b.deadline)
        || unsafe { transfer_writer_failed(owner.writer) }
    {
        return true;
    }
    if current.capture_probe {
        let _lock = OrbitLock::acquire();
        return !unsafe { source_enabled_locked(current.release.cast()) };
    }
    false
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_header_context(transfer: *mut Transfer) -> Context {
    let t = unsafe { &mut *transfer };
    let job = t.job();
    Context {
        guarded: t.guarded(job.torbox),
        torbox: job.torbox,
        has_owner: !t.owner.is_null(),
        response: &mut t.response,
        release: t.release,
        etag: job.etag,
        modified: job.modified,
        offset: t.offset,
        limit: t.limit,
        probe: t.probe,
        range_probe: t.range_probe,
        capture_probe: t.capture_probe,
        link_probe: t.link_probe,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_body_context(transfer: *mut Transfer) -> BodyContext {
    let root = owner(transfer);
    let span = unsafe { (&*root).span() };
    let t = unsafe { &*transfer };
    BodyContext {
        // Context fields are disjoint writes, even when the transfer is its own owner.
        response: unsafe { &raw mut (*transfer).response },
        owner_error: unsafe { (&*root).response.error.as_ptr() },
        written: unsafe { &raw mut (*transfer).written },
        network_bytes: unsafe { &raw mut (*root).network_bytes },
        live: unsafe { (&raw mut (*root).live).cast() },
        window: t.window,
        writer: unsafe { (*root).writer.cast() },
        health: unsafe { &raw mut (*root).health },
        offset: t.offset,
        limit: t.limit,
        span,
        range_count: unsafe { orbit_transfer_job_ranges(t.job) },
        segment: t.segment,
        range_probe: t.range_probe,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_progress_context(transfer: *mut Transfer) -> ProgressContext {
    let root = unsafe { &mut *owner(transfer) };
    ProgressContext {
        response: &mut root.response,
        health: &mut root.health,
        stalled: &mut root.stalled,
        policy: &root.policy,
        network_bytes: root.network_bytes,
        remaining: root.span() - root.offset,
        probe: root.probe,
        has_timeout: root.policy.timeout() != 0,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_request_input(transfer: *mut Transfer) -> RequestInput {
    let root = owner(transfer);
    let direct = unsafe { &(*root).direct }
        .as_ref()
        .map_or(ptr::null(), |s| s.0.as_ptr());
    let bench = unsafe { &(*root).benchmark }.as_ref();
    let t = unsafe { &*transfer };
    let settings = unsafe { orbit_transfer_options() };
    RequestInput {
        release: t.release,
        response: unsafe { &raw mut (*transfer).response },
        direct,
        handle: unsafe { &raw mut (*transfer).handle },
        via_direct: unsafe { &raw mut (*transfer).via_direct },
        agent: settings.agent,
        viking_agent: settings.viking_agent,
        deadline: bench.map_or(0.0, |b| b.deadline),
        buffer: bench.map_or(0, |b| b.curl_buffer),
        torbox: t.job().torbox,
        probe: t.probe,
        child: !t.owner.is_null(),
        use_socket_callback: settings.use_socket_callback,
        allow_test_http: settings.allow_test_http,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_socket_input(transfer: *mut Transfer) -> SocketInput {
    match unsafe { &(*owner(transfer)).benchmark } {
        Some(b) => SocketInput {
            requested: b.socket_buffer,
            before: unsafe { &raw mut (*transfer).socket_before },
            after: unsafe { &raw mut (*transfer).socket_after },
            error: unsafe { &raw mut (*transfer).socket_error },
        },
        None => SocketInput {
            requested: 1024 * 1024,
            before: ptr::null_mut(),
            after: ptr::null_mut(),
            error: ptr::null_mut(),
        },
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_probe_alloc(
    source: *const Transfer,
    release: *mut Release,
    cancel: *const AtomicBool,
    kind: Kind,
) -> *mut Transfer {
    let mut probe = Transfer {
        limit: 1,
        ..Transfer::default()
    };
    match kind {
        Kind::Range => {
            let source = unsafe { &*source };
            probe.job = source.job;
            probe.release = source.release;
            probe.range_probe = true;
            probe.capture_probe = source.capture_probe;
            probe.cancel = source.cancel;
        }
        Kind::Capture | Kind::Link => {
            probe.release = release;
            probe.probe = true;
            probe.capture_probe = matches!(kind, Kind::Capture);
            probe.link_probe = matches!(kind, Kind::Link);
            probe.cancel = cancel;
        }
    }
    let allocation =
        unsafe { std::alloc::alloc(std::alloc::Layout::new::<Transfer>()) }.cast::<Transfer>();
    if !allocation.is_null() {
        unsafe { allocation.write(probe) };
    }
    allocation
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_probe_free(probe: *mut Transfer) {
    drop(unsafe { Box::from_raw(probe) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_probe_state(probe: *mut Transfer) -> State {
    let probe = unsafe { &mut *probe };
    State {
        guarded: probe.guarded(probe.job().torbox),
        verified: probe.verified(),
        response: &mut probe.response,
        written: probe.written,
        probe: probe.probe,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_remember_storage(transfer: *mut Transfer, handle: *mut c_void) {
    let url = effective(handle);
    if url.is_null() {
        return;
    }
    let value = unsafe { CStr::from_ptr(url) };
    let t = unsafe { &*transfer };
    if value == text(&t.release().url)
        || value.count_bytes() >= DIRECT_CAPACITY
        || (t.guarded(t.job().torbox)
            && !unsafe { orbit_transfer_address_allowed(transfer.cast(), url) })
    {
        return;
    }

    let t = unsafe { &mut *transfer };
    if t.direct.is_none() {
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(DIRECT_CAPACITY).is_err() {
            return;
        }
        buffer.resize(DIRECT_CAPACITY, 0);
        t.direct = Some(StorageUrl(buffer.into_boxed_slice()));
    }
    if let Some(saved) = &mut t.direct {
        set(&mut saved.0, value.to_bytes());
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_forget_storage(transfer: *mut Transfer) {
    unsafe { (*transfer).direct = None };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_state(transfer: *mut Transfer) -> Range {
    let t = unsafe { &mut *transfer };
    Range {
        response: &mut t.response,
        offset: t.offset,
        written: t.written,
        limit: t.limit,
        via_storage: t.via_direct,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_policy(transfer: *const Transfer) -> RetryPolicy {
    unsafe { orbit_transfer_job_retry_policy_locked((*transfer).job) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_record_attempt(
    transfer: *mut Transfer,
    attempts: c_uint,
) {
    unsafe { orbit_transfer_range_attempt_locked((*transfer).job, attempts) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_restart(
    part: *mut Transfer,
    handle: *mut c_void,
    conditions: *mut c_void,
) {
    let t = unsafe { &mut *part };
    // A USB window stays uncommitted until all its segments validate.
    if t.window.is_null() {
        t.offset += t.written;
    }
    t.written = 0;
    t.response.accepted = false;
    t.response.error[0] = 0;
    range(handle, t.offset, t.limit, conditions);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_fallback(
    root: *mut Transfer,
    part: *mut Transfer,
    handle: *mut c_void,
) {
    if let Some(direct) = unsafe { &mut (*root).direct } {
        direct.0[0] = 0;
    }
    let t = unsafe { &mut *part };
    t.via_direct = false;
    super::transfer_curl::orbit_transfer_provider_url(handle, t.release().url.as_ptr());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_idle(transfer: *mut Transfer) {
    let t = unsafe { &mut *transfer };
    t.health = DownloadHealth {
        since: orbit_transfer_clock(),
        bytes: t.network_bytes,
    };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_layout(transfer: *mut Transfer) -> Layout {
    let t = unsafe { &mut *transfer };
    Layout {
        count: unsafe { orbit_transfer_job_ranges(t.job) },
        connections: unsafe { orbit_transfer_job_connections(t.job) }.max(1),
        requested: t.connections,
        byte_budget: BUFFER_BYTES,
        span: t.span(),
        live: t.live.as_mut_ptr(),
        writer: t.writer.cast(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_part_init(
    part: *mut Transfer,
    root: *mut Transfer,
    segment: c_uint,
    offset: i64,
    limit: i64,
    window: *mut u8,
) {
    let owner = unsafe { &*root };
    unsafe {
        *part = Transfer {
            job: owner.job,
            release: owner.release,
            fd: owner.fd,
            owner: root,
            segment: segment as c_int,
            offset,
            limit,
            window,
            ..Transfer::default()
        };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_mirror_request(transfer: *mut Transfer) -> Request {
    let t = unsafe { &mut *transfer };
    Request {
        job: t.job,
        release: t.release,
        response: &mut t.response,
        limit: &mut t.limit,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_disk(transfer: *mut Transfer) -> Disk {
    let t = unsafe { &mut *transfer };
    let disk = unsafe { orbit_transfer_job_disk(t.job) };
    Disk {
        job: t.job,
        release: t.release,
        filename: disk.filename,
        durable: disk.durable,
        verify_type: t.verified() || t.remote() && (t.job().torbox || disk.mirror),
        response: &mut t.response,
        fd: &mut t.fd,
        offset: &mut t.offset,
        live: t.live.as_mut_ptr(),
        live_count: t.live.len(),
        range_count: unsafe { orbit_transfer_job_ranges(t.job) },
        archive_ready: disk.archive_ready,
        segmented: disk.segmented,
        resume_recorded: disk.resume_recorded,
        keep_packed: disk.keep_packed,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_frame(transfer: *mut Transfer) -> Frame {
    let t = unsafe { &mut *transfer };
    Frame {
        release: t.release,
        response: &mut t.response,
        writer: (&raw mut t.writer).cast(),
        fd: &t.fd,
        offset: &t.offset,
        connections: &mut t.connections,
        stalled: &raw mut t.stalled,
        limit: &mut t.limit,
        debrid_retries: t.policy.retries(),
        debrid_delay: t.policy.delay(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_fetch_size_locked(
    transfer: *mut Transfer,
    length: i64,
) -> c_int {
    let t = unsafe { &mut *transfer };
    let result = unsafe { orbit_transfer_job_fetch_size_locked(t.job, length) };
    match result {
        0 => {
            unsafe { (*t.release).size = length };
            t.limit = length;
        }
        // A failed state write clears the tentative size from both copies.
        3 => {
            unsafe { (*t.release).size = 0 };
            t.limit = 0;
        }
        _ => {}
    }
    result
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_save_layout_locked(
    transfer: *mut Transfer,
    count: c_uint,
) -> c_int {
    let t = unsafe { &mut *transfer };
    t.live[0] = t.offset;
    unsafe { orbit_transfer_job_save_layout_locked(t.job, count, t.offset) }
}

impl Transfer {
    fn start_writer(&mut self) -> bool {
        self.writer = unsafe {
            transfer_writer_start(
                self.job,
                self.fd,
                self.started,
                self.response.error.as_mut_ptr(),
                self.response.error.len(),
            )
            .cast()
        };
        !self.writer.is_null()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_start_writer(transfer: *mut Transfer) -> bool {
    let t = unsafe { &mut *transfer };
    t.probe = false;
    t.started = orbit_transfer_clock();
    t.health = DownloadHealth {
        since: t.started,
        bytes: 0,
    };
    t.start_writer()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_run_job(job: *mut c_void) {
    let (mut release, seed, live) = {
        let _lock = OrbitLock::acquire();
        let seed = unsafe { orbit_transfer_job_seed_locked(job) };
        // A worker holds the job slot until this attempt finishes.
        let release = unsafe { seed.release.read() };
        let live = unsafe { seed.ranges.cast::<[i64; MAX_RANGES]>().read() };
        (release, seed, live)
    };
    let mut t = Transfer {
        job,
        limit: release.size,
        release: &mut release,
        live,
        probe: true,
        policy: seed.policy,
        ..Transfer::default()
    };
    t.response.reset(0);
    unsafe { orbit_transfer_attempt((&raw mut t).cast(), job) };
}

struct Benchmark {
    span: i64,
    deadline: f64,
    socket_buffer: c_long,
    curl_buffer: c_long,
    metrics: *mut super::json::Json,
    samples: *mut super::json::Json,
    last_sample: f64,
    enqueued: i64,
}

#[path = "transfer_benchmark.rs"]
mod benchmark;
