//! Install a PKG straight from its download link.
//!
//! ShadowMountPlus's `packages/stream` hands the PS5 installer a stream source
//! instead of a file. The installer asks for byte ranges, and Orbit answers them
//! from 8 MiB provider blocks fetched ahead on several HTTP Range connections.
//! No package file is written
//! to the drive: the only copy is the one the installer writes into
//! `/user/app/<title>/app.pkg`.
//!
//! Wire protocol (ShadowMountPlus 1.8, docs/api.md "packages/stream"):
//!   POST packages/stream           {"name","size"}  -> {"job_id","token","chunk_bytes"}
//!   POST packages/stream/request   {"token","client"} -> {"id","offset","size"}; id 0 = none yet
//!   POST packages/stream/chunk?token=..&id=..  octet-stream body of exactly `size` bytes
//!   POST games/storage/status      {"job_id"} -> state preparing|installing|finalizing|completed|failed|cancelled
//!   POST games/storage/cancel      {"job_id"}

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{
    json::{self, Json},
    package_platform::{Progress, package_platform_submit, poll_with, stream_port},
    package_ws::{Message, Socket, WINDOW_REQUEST},
    release::Release,
    shadowmount_transport::Reader,
    state_lock::OrbitLock,
    transfer_curl::{Easy, response_status},
};

type Job = c_void;
type Transfer = c_void;

/// Provider reads are larger than installer ranges so one HTTPS round trip
/// answers several 1 MiB requests.
const WINDOW: i64 = 8 * 1024 * 1024;
/// The largest range ShadowMountPlus asks for (`chunk_bytes`).
const RANGE_LIMIT: i64 = 4 * 1024 * 1024;
const CLIENT: c_int = 1;
const IDLE: Duration = Duration::from_millis(40);
const POLL_EVERY: Duration = Duration::from_secs(1);
/// ShadowMountPlus fails a job after 15 minutes without progress; give up a
/// little later so its own reason is the one reported.
const SILENCE: Duration = Duration::from_secs(16 * 60);
/// Unanswered status polls in a row, one a second, before a finishing
/// installation is given up (ShadowMountPlus allows 30 seconds of the same).
const FINISH_UNANSWERED: u32 = 45;
/// Failed fetches of one block, once down to a single connection, before the
/// installation stops. Each waits longer (`backoff`), about two minutes in all.
const FETCH_ATTEMPTS: u32 = 8;
const HICCUP_LIMIT: u32 = 50;

pub(super) const INSTALLING: &CStr = /* i18n */ c"Installing on PS5 from the link…";
pub(super) const INSTALLED: &CStr =
    /* i18n */
    c"Installed on PS5 from the link. No package file was saved.";
const UNAVAILABLE: &CStr = /* i18n */
    c"Enable the local API on a ShadowMountPlus version that supports installing from a link.";
const UNCONFIRMED: &CStr = /* i18n */
    c"ShadowMountPlus did not confirm the installation. Check its installation status.";
const SOURCE_FAILED: &CStr = /* i18n */
    c"The download link stopped answering while the PS5 was installing. Select Retry download.";
const ENDED: &CStr = /* i18n */ c"ShadowMountPlus ended the installation.";
const STALLED: &CStr = /* i18n */ c"The PS5 installer stopped asking for data.";
const WAITING: &CStr = /* i18n */ c"Waiting for the PS5 installer…";
/// How often a waiting installation checks the installer slot and its chain.
const TURN_POLL: Duration = Duration::from_secs(1);
const FAILED: &CStr = /* i18n */ c"The PS5 could not install this package.";

unsafe extern "C" {
    fn shadowmount_port() -> c_int;
    fn shadowmount_request_with_handle(
        handle: *mut c_void,
        port: c_int,
        route: *const c_char,
        body: *const c_char,
        bytes: usize,
        error: *mut c_char,
        capacity: usize,
    ) -> *mut Json;
    fn orbit_transfer_controlled(transfer: *mut Transfer) -> bool;
    fn orbit_transfer_install_after_locked(job: *const Job) -> *const c_char;
    fn orbit_transfer_set_received_locked(job: *mut Job, received: i64);
    fn orbit_transfer_delivery_phase_locked(job: *mut Job, phase: *const c_char);
    fn package_platform_available(stream: bool) -> bool;
}

/// How a link installation ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Installed,
    /// Pause or cancel from Orbit; ShadowMountPlus was asked to stop.
    Stopped,
    /// The provider no longer has the file. Another mirror may.
    Source(Vec<u8>),
    /// The provider stopped answering for now. The same link is retried and
    /// the retry starts a new installation.
    Interrupted(Vec<u8>),
    Failed(Vec<u8>),
}

/// What an installation stream reads from: provider blocks fetched over HTTP,
/// or a package file already on the drive.
pub(super) trait RangeSource {
    /// Put `offset..offset+size` in `out()` if it is available now; otherwise
    /// start getting it and return false.
    fn ready(&mut self, offset: i64, size: i64) -> Result<bool, Vec<u8>>;
    /// The bytes of the last range `ready` returned true for.
    fn out(&self) -> &[u8];
    /// Sleep until more data may be ready, or `timeout` passes.
    fn wait(&self, timeout: Duration);
    /// The source is gone for good (another mirror may have it).
    fn gone(&self) -> bool {
        false
    }
}

/// Who an installation stream runs for: a download job or a downloaded package.
pub(super) trait Host {
    /// Orbit asked this installation to stop.
    fn stopped(&self) -> bool;
    /// Bytes handed to the installer so far, and the phase to show.
    fn progress(&self, served: i64, phase: &CStr);
}

/// A link installation runs for its download job.
struct JobHost {
    transfer: *mut Transfer,
    job: *mut Job,
}

impl Host for JobHost {
    fn stopped(&self) -> bool {
        unsafe { orbit_transfer_controlled(self.transfer) }
    }

    fn progress(&self, served: i64, phase: &CStr) {
        set_progress(self.job, served, phase);
    }
}

/// Wait until `offset..offset+size` is in `source.out()`.
fn read(
    source: &mut dyn RangeSource,
    host: &dyn Host,
    offset: i64,
    size: i64,
) -> Result<(), Vec<u8>> {
    loop {
        if source.ready(offset, size)? {
            return Ok(());
        }
        if host.stopped() {
            return Err(b"Stopped.".to_vec());
        }
        source.wait(Duration::from_millis(250));
    }
}

struct Reply(*mut Json);

impl Reply {
    fn ok(&self) -> bool {
        !self.0.is_null()
    }

    fn int(&self, key: &CStr) -> Option<i64> {
        let node = unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()) };
        if node.is_null() || unsafe { json::cJSON_IsNumber(node) } == 0 {
            return None;
        }
        let value = unsafe { (*node).number };
        (value.fract() == 0.0 && (0.0..9_007_199_254_740_992.0).contains(&value))
            .then_some(value as i64)
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { json::cJSON_Delete(self.0) };
        }
    }
}

/// One loopback connection to ShadowMountPlus, reused for every request.
struct Api {
    easy: Easy,
    port: c_int,
}

impl Api {
    fn new() -> Option<Self> {
        let port = unsafe { shadowmount_port() };
        (port != 0).then_some(())?;
        Some(Self {
            easy: Easy::unconfigured()?,
            port,
        })
    }

    fn post(&self, route: &CStr, body: &[u8], binary: bool, error: &mut [c_char]) -> Reply {
        // JSON bodies are NUL-terminated; binary bodies pass their length.
        let owned;
        let (pointer, bytes) = if binary {
            (body.as_ptr().cast::<c_char>(), body.len())
        } else {
            owned = CString::new(body).expect("JSON body has no NUL");
            (owned.as_ptr(), 0)
        };
        if let Some(first) = error.first_mut() {
            *first = 0;
        }
        Reply(unsafe {
            shadowmount_request_with_handle(
                self.easy.ptr(),
                self.port,
                route.as_ptr(),
                pointer,
                bytes,
                error.as_mut_ptr(),
                error.len(),
            )
        })
    }

    fn cancel(&self, job: i64) {
        let mut error = [0; 64];
        let body = format!("{{\"job_id\":{job}}}");
        drop(self.post(c"games/storage/cancel", body.as_bytes(), false, &mut error));
    }
}

pub(super) fn session_gone(error: &CStr) -> bool {
    let error = error.to_bytes();
    [b"(HTTP 404)".as_slice(), b"(HTTP 410)"]
        .iter()
        .any(|code| error.windows(code.len()).any(|part| part == *code))
}

pub(super) fn request_body(token: &CStr) -> Vec<u8> {
    format!(
        "{{\"token\":\"{}\",\"client\":{CLIENT}}}",
        token.to_string_lossy()
    )
    .into_bytes()
}

pub(super) fn chunk_route(token: &CStr, id: i64) -> CString {
    CString::new(format!(
        "packages/stream/chunk?token={}&id={id}",
        token.to_string_lossy()
    ))
    .expect("hex token and decimal id")
}

/// A block a connection has taken to fetch.
pub(super) struct Claim {
    spare: Vec<u8>,
    start: i64,
    length: i64,
    /// The installer is waiting on it; shared with the pool's block.
    urgent: std::sync::Arc<AtomicBool>,
}

/// One connection's fetch state. A request covers a run of contiguous blocks
/// (`run`); each is handed to the pool as soon as its last byte arrives, so
/// one long reply feeds the installer block by block.
pub(super) struct Window {
    /// Blocks the current request still has to fill, in order; the first is
    /// being filled.
    run: std::collections::VecDeque<Claim>,
    /// Bytes held of the first block in `run`.
    data: Vec<u8>,
    /// Bytes the current request may still send.
    left: usize,
    /// Bytes kept from the current request.
    got: usize,
    /// The request asks for the whole file, so a 200 reply is the range.
    whole: bool,
    /// Whether the current reply carries the range asked for, decided at its
    /// first byte; error pages and replies that ignore the range are discarded.
    trusted: Option<bool>,
    /// Bytes of an untrusted reply read and dropped.
    discarded: usize,
    /// Completed blocks, when no pool takes them (tests).
    done: Vec<(i64, Vec<u8>)>,
    pool: *const Pool,
    handle: *mut c_void,
    transfer: *mut Transfer,
    /// When the provider last sent bytes for the current request.
    heard: Instant,
    /// Start of the current speed sample and `got` then.
    sample: (Instant, usize),
    /// Since when the first block in `run` has been the one being filled.
    block_began: Instant,
    /// Since when, and from how many held bytes, the first block's speed is measured.
    mark: (Instant, usize),
    /// Pool-wide speed and starvation signals; null in tests.
    signals: *const Signals,
    /// Why `stop` cut the last request short.
    cut: Option<Cut>,
    /// The provider sent more than the range asked for; the extra bytes were
    /// dropped and the request ended once the range was held.
    overflow: bool,
}

/// Why a provider request was cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cut {
    /// Nothing arrived for `STALL`.
    Silent,
    /// Far slower than the pool's other connections (`too_slow`).
    Slow,
}

/// What every connection of one pool reads to judge its own speed.
#[derive(Default)]
pub(super) struct Signals {
    /// Recent bytes per second of one connection, from finished blocks.
    rate: AtomicU64,
    /// A block the installer is waiting on has not been picked up by any
    /// connection: slow fetches of blocks it is not waiting on make way.
    starving: AtomicBool,
    /// The pool is closing: requests in flight end at once.
    halt: AtomicBool,
    /// Provider requests made, replies that ended short of the range asked
    /// for, and refusals (`refused`), reported with a failure.
    requests: AtomicU64,
    short: AtomicU64,
    refusals: AtomicU64,
}

impl Signals {
    /// " (N requests, M short replies, K refusals)" for a failure message.
    fn summary(&self) -> String {
        format!(
            " ({} requests, {} short replies, {} refusals)",
            self.requests.load(Ordering::Relaxed),
            self.short.load(Ordering::Relaxed),
            self.refusals.load(Ordering::Relaxed),
        )
    }
}

/// Bytes of an error page or a reply that ignored the range read to its end,
/// so the connection stays open for the next request, before giving up on it.
const DISCARD_LIMIT: usize = 64 * 1024;

impl Window {
    fn new(transfer: *mut Transfer) -> Self {
        Self {
            run: std::collections::VecDeque::new(),
            data: Vec::new(),
            left: 0,
            got: 0,
            whole: false,
            trusted: None,
            discarded: 0,
            done: Vec::new(),
            pool: ptr::null(),
            handle: ptr::null_mut(),
            transfer,
            heard: Instant::now(),
            sample: (Instant::now(), 0),
            block_began: Instant::now(),
            mark: (Instant::now(), 0),
            signals: ptr::null(),
            cut: None,
            overflow: false,
        }
    }

    fn next_buffer(run: &mut std::collections::VecDeque<Claim>) -> Vec<u8> {
        let Some(claim) = run.front_mut() else {
            return Vec::new();
        };
        let mut buffer = std::mem::take(&mut claim.spare);
        buffer.reserve_exact(claim.length as usize);
        buffer
    }

    /// Take `run` as the blocks to fetch next.
    fn begin(&mut self, run: std::collections::VecDeque<Claim>) {
        self.run = run;
        self.data = Self::next_buffer(&mut self.run);
        self.block_began = Instant::now();
    }

    /// Prepare the request for the rest of the run: `(from, end)`.
    fn request(&mut self, total: i64) -> Option<(i64, i64)> {
        let first = self.run.front()?;
        let from = first.start + self.data.len() as i64;
        let end = self.run.back().map_or(from, |last| last.start + last.length);
        let now = Instant::now();
        self.left = (end - from) as usize;
        self.got = 0;
        self.whole = from == 0 && end == total;
        self.trusted = None;
        self.discarded = 0;
        self.heard = now;
        self.sample = (now, 0);
        self.mark = (now, self.data.len());
        self.cut = None;
        self.overflow = false;
        Some((from, end))
    }

    fn urgent(&self) -> bool {
        self.run
            .front()
            .is_some_and(|claim| claim.urgent.load(Ordering::Relaxed))
    }

    /// The first block of the run is complete: hand it over.
    fn complete(&mut self) {
        let Some(claim) = self.run.pop_front() else {
            return;
        };
        let data = std::mem::replace(&mut self.data, Self::next_buffer(&mut self.run));
        let now = Instant::now();
        if let Some(signals) = unsafe { self.signals.as_ref() } {
            let seconds = self.mark.0.elapsed().as_secs_f64().max(0.001);
            let rate = (data.len().saturating_sub(self.mark.1) as f64 / seconds) as u64;
            let old = signals.rate.load(Ordering::Relaxed);
            signals.rate.store(smooth(old, rate), Ordering::Relaxed);
        }
        self.block_began = now;
        self.mark = (now, 0);
        match unsafe { self.pool.as_ref() } {
            Some(pool) => pool.arrive(claim.start, data),
            None => self.done.push((claim.start, data)),
        }
    }

    /// Close the speed sample once it is `SAMPLE` long and judge it.
    fn slow(&mut self) -> bool {
        let elapsed = self.sample.0.elapsed();
        if elapsed < SAMPLE {
            return false;
        }
        let gained = self.got.saturating_sub(self.sample.1);
        self.sample = (Instant::now(), self.got);
        let Some(signals) = (unsafe { self.signals.as_ref() }) else {
            return false;
        };
        let remaining = self
            .run
            .front()
            .map_or(0, |claim| (claim.length as usize).saturating_sub(self.data.len()));
        too_slow(
            gained as f64 / elapsed.as_secs_f64(),
            remaining,
            signals.rate.load(Ordering::Relaxed) as f64,
            self.urgent(),
            signals.starving.load(Ordering::Relaxed),
        )
    }
}

/// How long one speed sample of a provider connection lasts.
const SAMPLE: Duration = Duration::from_secs(5);
/// A block the installer waits on should arrive well inside its 60 seconds.
const PROJECTED: Duration = Duration::from_secs(20);

/// Whether a connection moving `rate` bytes per second should reconnect.
/// Only a connection under half the pool's usual per-connection speed
/// (`typical`) qualifies, so a provider that is slow everywhere is left
/// alone. It reconnects when the installer waits on its block and the rest
/// would take longer than `PROJECTED`, or when it holds a connection that a
/// block the installer waits on still needs (`starving`).
pub(super) fn too_slow(
    rate: f64,
    remaining: usize,
    typical: f64,
    urgent: bool,
    starving: bool,
) -> bool {
    if typical <= 0.0 || rate * 2.0 >= typical {
        return false;
    }
    if urgent {
        remaining as f64 > rate * PROJECTED.as_secs_f64()
    } else {
        starving
    }
}

/// A provider connection that sends nothing for this long is dropped and the
/// block fetched again. ShadowMountPlus fails the whole installation when one
/// 1 MiB read waits 60 seconds (`sm_pkg_stream_read`), so a hung connection
/// must never hold a block that long.
const STALL: Duration = Duration::from_secs(12);
/// Time one block may spend failing and retrying before the installation is
/// handed back for a fresh attempt, inside ShadowMountPlus's 60 seconds.
const BLOCK_BUDGET: Duration = Duration::from_secs(40);

/// The provider range to fetch so that `offset..offset+size` and the bytes after
/// it are held, never past the end of the file.
pub(super) fn plan(offset: i64, size: i64, total: i64) -> Option<(i64, i64)> {
    if offset < 0 || size <= 0 || size > RANGE_LIMIT || offset.checked_add(size)? > total {
        return None;
    }
    let length = WINDOW.max(size).min(total - offset);
    Some((offset, length))
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let window = unsafe { &mut *context.cast::<Window>() };
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    // Only a 206, or a 200 that is the whole file asked for, holds the range.
    let trusted = *window.trusted.get_or_insert_with(|| {
        let status = if window.handle.is_null() {
            206
        } else {
            response_status(window.handle)
        };
        status == 206 || (status == 200 && window.whole)
    });
    if !trusted {
        window.discarded = window.discarded.saturating_add(length);
        return if window.discarded > DISCARD_LIMIT { 0 } else { length };
    }
    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) };
    // Keep what the range asked for; a server that sends past its end has
    // still delivered the run, and the request stops there.
    let kept = length.min(window.left);
    let mut rest = &bytes[..kept];
    while let Some(claim) = window.run.front() {
        if rest.is_empty() {
            break;
        }
        let need = (claim.length as usize).saturating_sub(window.data.len());
        let take = need.min(rest.len());
        window.data.extend_from_slice(&rest[..take]);
        rest = &rest[take..];
        if window.data.len() >= claim.length as usize {
            window.complete();
        }
    }
    window.left -= kept;
    window.got += kept;
    if kept > 0 {
        window.heard = Instant::now();
    }
    if kept < length {
        window.overflow = true;
        return 0;
    }
    length
}

unsafe extern "C" fn stop(context: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    let window = unsafe { &mut *context.cast::<Window>() };
    if controlled(window.transfer) {
        return 1;
    }
    if unsafe { window.signals.as_ref() }.is_some_and(|signals| signals.halt.load(Ordering::Relaxed)) {
        return 1;
    }
    window.cut = if window.heard.elapsed() >= STALL {
        Some(Cut::Silent)
    } else if window.slow() {
        Some(Cut::Slow)
    } else {
        None
    };
    c_int::from(window.cut.is_some())
}

/// What one provider reply means for the block it was fetching.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fetched {
    /// The block is complete.
    Done,
    /// A complete reply that held only part of the range (hosts that cap
    /// each reply): ask for the rest at once.
    Partial,
    /// Anything else: refusals, cuts, errors and servers ignoring the range.
    Failed,
}

/// Judge one reply. `before` and `after` are the bytes held before and after
/// it, `length` the block's size, `full` a 200 that is the whole file asked
/// for from its start.
#[allow(clippy::too_many_arguments)]
pub(super) fn judge(
    code: u32,
    status: c_long,
    overflow: bool,
    cut: Option<Cut>,
    before: usize,
    after: usize,
    length: usize,
    full: bool,
) -> Fetched {
    let complete = code == 0 || (overflow && cut.is_none());
    if complete && (status == 206 || full) && after == length {
        Fetched::Done
    } else if code == 0 && status == 206 && after > before && cut.is_none() {
        Fetched::Partial
    } else {
        Fetched::Failed
    }
}

/// Whether a failed request looks like the provider limiting parallel
/// downloads, which fewer connections avoid. Hung or slow connections that
/// Orbit cut itself (`Cut`) are not refusals.
pub(super) fn refused(status: c_long, code: u32) -> bool {
    matches!(status, 403 | 429 | 503 | 509) || (status == 0 && matches!(code, 7 | 35 | 52 | 56))
}

/// Per-connection speed after a block's last request, smoothed.
pub(super) fn smooth(old: u64, sample: u64) -> u64 {
    if old == 0 {
        sample
    } else {
        (old * 3 + sample) / 4
    }
}

/// Parallel provider connections. The installer reads a few sequential streams
/// at once (the start of the package and regions near its end); fetching ahead
/// of each on several connections keeps it from waiting on one HTTPS read.
/// Most provider connections one installation opens; the provider's own
/// recommended count (`connections`) is usually lower.
const CONNECTIONS: usize = 8;
/// Blocks fetched ahead of the block the installer is reading in each stream.
const AHEAD: usize = 5;
/// Blocks held in memory at most (each up to `WINDOW` bytes).
const BLOCK_LIMIT: usize = 16;
/// Contiguous blocks one provider request may cover. Fewer, longer requests
/// keep each connection reading instead of asking again every block: hosts
/// that limit requests (VikingFile answers 429) see a fraction of them.
const RUN: usize = AHEAD;

struct Block {
    // An evicted allocation belongs to one replacement, never an extra slot.
    spare: Vec<u8>,
    start: i64,
    length: i64,
    /// `None` while a connection is still fetching it.
    data: Option<Vec<u8>>,
    failed: Option<Vec<u8>>,
    /// The provider says the file is gone or changed (another mirror may have it).
    gone: bool,
    used: u64,
    /// The installer has read from it; unread blocks fetched ahead are kept longer.
    read: bool,
    /// The installer is waiting on it; shared with the connection fetching it.
    urgent: std::sync::Arc<AtomicBool>,
    /// A connection has picked it up.
    taken: bool,
    /// When the installer first waited on it while no connection had it.
    waiting: Option<Instant>,
}

/// A block the installer waits on that no connection has picked up for this
/// long makes slow fetches of other blocks give way.
const STARVE: Duration = Duration::from_secs(2);
/// Calm time after the connection limit last dropped before it rises by one.
const RECOVER: Duration = Duration::from_secs(30);

/// Grid-aligned block starts covering `offset..offset+size`.
pub(super) fn grid(offset: i64, size: i64) -> Vec<i64> {
    let first = offset - offset % WINDOW;
    let last = (offset + size - 1) - (offset + size - 1) % WINDOW;
    (0..=(last - first) / WINDOW)
        .map(|step| first + step * WINDOW)
        .collect()
}

/// The blocks to fetch after a stream's block ending at `end`, skipping starts
/// already held or queued.
pub(super) fn ahead(end: i64, total: i64, held: &[i64]) -> Vec<(i64, i64)> {
    (0..AHEAD as i64)
        .map(|step| end + step * WINDOW)
        .take_while(|&start| start < total)
        .filter(|start| !held.contains(start))
        .map(|start| (start, WINDOW.min(total - start)))
        .collect()
}

/// The fetched block to drop for room, from `(fetched, read, used)`: the least
/// recently used block already read, else the oldest unread one. A block still
/// being fetched is never dropped.
pub(super) fn evict(blocks: impl IntoIterator<Item = (bool, bool, u64)>) -> Option<usize> {
    blocks
        .into_iter()
        .enumerate()
        .filter(|(_, (ready, _, _))| *ready)
        .min_by_key(|(_, (_, read, used))| (!*read, *used))
        .map(|(index, _)| index)
}

struct Shared {
    blocks: Vec<Block>,
    queue: std::collections::VecDeque<(i64, i64)>,
    clock: u64,
    stop: bool,
    /// Connections allowed to fetch. Providers that refuse or throttle parallel
    /// requests lower it; it never drops below one, and climbs back to
    /// `connections` one at a time after `RECOVER` without a refusal.
    limit: usize,
    connections: usize,
    lowered: Instant,
    /// After a refusal no connection asks the provider again before this,
    /// so the pool backs off together instead of each connection retrying.
    cool_until: Option<Instant>,
    /// Refusals since the last block arrived; sets the next pause.
    refusals: u32,
    /// Connections holding blocks to fetch.
    busy: usize,
}

impl Shared {
    fn lower(&mut self) {
        if self.limit > 1 {
            self.limit = (self.limit / 2).max(1);
        }
        self.lowered = Instant::now();
        self.refusals = self.refusals.saturating_add(1);
        let until = Instant::now() + backoff(self.refusals);
        self.cool_until = Some(self.cool_until.map_or(until, |current| current.max(until)));
    }

    /// A block arrived: allow one more connection after a calm stretch.
    fn recover(&mut self) -> bool {
        self.refusals = 0;
        if self.limit < self.connections && self.lowered.elapsed() >= RECOVER {
            self.limit += 1;
            self.lowered = Instant::now();
            return true;
        }
        false
    }

    /// Take the queued block at `start` and the contiguous queued blocks after
    /// it, up to `RUN`, for one request. Blocks after the first are taken only
    /// while every idle connection allowed to fetch still finds one queued,
    /// so long requests never cost parallel ones. None when the block is no
    /// longer wanted or another connection has it.
    fn claim(&mut self, start: i64, length: i64) -> Option<std::collections::VecDeque<Claim>> {
        let first = self
            .blocks
            .iter_mut()
            .find(|block| block.start == start && block.data.is_none() && !block.taken)?;
        first.taken = true;
        first.waiting = None;
        let urgent = first.urgent.load(Ordering::Relaxed);
        let mut run = std::collections::VecDeque::from([Claim {
            spare: std::mem::take(&mut first.spare),
            start,
            length,
            urgent: std::sync::Arc::clone(&first.urgent),
        }]);
        self.busy += 1;
        let idle = self.limit.saturating_sub(self.busy);
        while run.len() < RUN && self.queue.len() > idle {
            let next = run.back().map_or(start, |last| last.start + last.length);
            let Some(position) = self.queue.iter().position(|&(at, _)| at == next) else {
                break;
            };
            let Some(block) = self
                .blocks
                .iter_mut()
                .find(|block| block.start == next && block.data.is_none() && !block.taken)
            else {
                break;
            };
            // A read-ahead request never holds up a block the installer waits on.
            if !urgent && block.urgent.load(Ordering::Relaxed) {
                break;
            }
            block.taken = true;
            block.waiting = None;
            run.push_back(Claim {
                spare: std::mem::take(&mut block.spare),
                start: next,
                length: block.length,
                urgent: std::sync::Arc::clone(&block.urgent),
            });
            self.queue.remove(position);
        }
        Some(run)
    }

    /// Put a block back in the queue for another connection.
    fn requeue(&mut self, claim: Claim, front: bool) {
        let Claim {
            start,
            length,
            spare,
            ..
        } = claim;
        if let Some(block) = self
            .blocks
            .iter_mut()
            .find(|block| block.start == start && block.data.is_none())
        {
            block.taken = false;
            block.spare = spare;
        }
        if front {
            self.queue.push_front((start, length));
        } else {
            self.queue.push_back((start, length));
        }
    }
}

struct Pool {
    state: std::sync::Mutex<Shared>,
    changed: std::sync::Condvar,
    signals: Signals,
}

/// Raw pointers the connections share: the transfer (for stop checks) and the
/// job's If-Match header list. Both outlive the pool, which joins its threads.
#[derive(Clone, Copy)]
struct Raw(*mut c_void);
unsafe impl Send for Raw {}
struct Connection(Easy);
unsafe impl Send for Connection {}

impl Pool {
    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue a block; urgent ones jump the queue. Makes room by dropping old blocks.
    fn want(&self, shared: &mut Shared, start: i64, length: i64, urgent: bool) {
        let mut spare = Vec::new();
        if shared.blocks.len() >= BLOCK_LIMIT {
            let ages = shared
                .blocks
                .iter()
                .map(|block| (block.data.is_some(), block.read, block.used));
            if let Some(index) = evict(ages) {
                spare = shared.blocks.swap_remove(index).data.unwrap_or_default();
                spare.clear();
            } else if shared.blocks.iter().filter(|b| b.failed.is_none()).count() >= BLOCK_LIMIT {
                // Every byte slot is in use. A completion wakes the reader to
                // retry this demand. Failed entries only hold error details.
                return;
            }
        }
        shared.clock += 1;
        shared.blocks.push(Block {
            spare,
            start,
            length,
            data: None,
            failed: None,
            gone: false,
            used: shared.clock,
            read: false,
            urgent: std::sync::Arc::new(AtomicBool::new(urgent)),
            taken: false,
            waiting: urgent.then(Instant::now),
        });
        if urgent {
            shared.queue.push_front((start, length));
        } else {
            shared.queue.push_back((start, length));
        }
        self.changed.notify_all();
    }

    /// A block's last byte arrived.
    fn arrive(&self, start: i64, data: Vec<u8>) {
        let mut shared = self.lock();
        if let Some(block) = shared
            .blocks
            .iter_mut()
            .find(|block| block.start == start && block.data.is_none())
        {
            block.data = Some(data);
        }
        shared.recover();
        self.changed.notify_all();
    }

    /// Give the blocks of `window`'s run after its first back to the queue, or
    /// with `all` the first too, for other connections to fetch.
    fn give_back(&self, window: &mut Window, all: bool, front: bool) {
        let keep = usize::from(!all);
        if window.run.len() <= keep {
            return;
        }
        if all {
            window.data.clear();
            window.run[0].spare = std::mem::take(&mut window.data);
        }
        let given = window.run.drain(keep..);
        let mut shared = self.lock();
        if front {
            for claim in given.rev() {
                shared.requeue(claim, true);
            }
        } else {
            for claim in given {
                shared.requeue(claim, false);
            }
        }
        self.changed.notify_all();
    }

    fn work(
        &self,
        index: usize,
        connection: Connection,
        transfer: Raw,
        conditions: Raw,
        total: i64,
    ) {
        let easy = connection.0;
        let mut window = Box::new(Window::new(transfer.0));
        window.signals = &raw const self.signals;
        window.pool = ptr::from_ref(self);
        window.handle = easy.ptr();
        easy.capture(collect, stop, ptr::from_mut(window.as_mut()).cast());
        loop {
            let run = {
                let mut shared = self.lock();
                loop {
                    if shared.stop {
                        return;
                    }
                    if index < shared.limit
                        && let Some((start, length)) = shared.queue.pop_front()
                    {
                        // A block dropped after a failed read is no longer wanted.
                        if let Some(run) = shared.claim(start, length) {
                            break run;
                        }
                        continue;
                    }
                    shared = self
                        .changed
                        .wait(shared)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            window.begin(run);
            let failed = self.fetch(&mut window, index, &easy, transfer, conditions, total);
            if let Some((reason, gone)) = failed {
                // Other connections may still fetch the rest of the run.
                self.give_back(&mut window, false, true);
                let start = window.run.front().map(|claim| claim.start);
                let mut shared = self.lock();
                if let Some(block) = shared
                    .blocks
                    .iter_mut()
                    .find(|block| Some(block.start) == start && block.data.is_none())
                {
                    window.data = Vec::new();
                    block.failed = Some(reason);
                    block.gone = gone;
                }
            }
            window.run.clear();
            window.data.clear();
            let mut shared = self.lock();
            shared.busy = shared.busy.saturating_sub(1);
            self.changed.notify_all();
        }
    }

    /// Fetch `window`'s run. Blocks reach the pool as they complete. Returns
    /// the reason the first block left could not be fetched and whether the
    /// file is gone, or None once the run is done or handed back.
    fn fetch(
        &self,
        window: &mut Window,
        index: usize,
        easy: &Easy,
        transfer: Raw,
        conditions: Raw,
        total: i64,
    ) -> Option<(Vec<u8>, bool)> {
        let mut failures = 0;
        loop {
            // After a refusal the whole pool waits before asking again.
            let cool = self.lock().cool_until;
            if let Some(until) = cool {
                let wait = until
                    .saturating_duration_since(Instant::now())
                    .min(BLOCK_BUDGET.saturating_sub(window.block_began.elapsed()));
                if !wait.is_zero() && !self.rest(transfer.0, wait) {
                    return Some((b"Stopped.".to_vec(), false));
                }
            }
            // A retry asks only for the bytes still missing.
            let (from, end) = window.request(total)?;
            let requested = (end - from) as usize;
            easy.range(from, end, conditions.0);
            self.signals.requests.fetch_add(1, Ordering::Relaxed);
            let code = easy.perform();
            let status: c_long = easy.response_code();
            let verdict = judge(
                code,
                status,
                window.overflow,
                window.cut,
                0,
                window.got,
                requested,
                window.whole && status == 200,
            );
            if verdict == Fetched::Done || window.run.is_empty() {
                return None;
            }
            let progressed = window.got > 0;
            let reason = format!(
                "Provider range failed (HTTP {status}, curl {code}){}.",
                self.signals.summary()
            )
            .into_bytes();
            if controlled(transfer.0) || self.signals.halt.load(Ordering::Relaxed) {
                return Some((reason, false));
            }
            // The file is gone or changed: no wait or fewer connections helps.
            if matches!(status, 404 | 410 | 412) {
                return Some((reason, true));
            }
            // A complete reply that held only part of the range (hosts that
            // cap each reply) is progress, not a failure: ask for the rest
            // at once.
            if verdict == Fetched::Partial {
                self.signals.short.fetch_add(1, Ordering::Relaxed);
                if window.block_began.elapsed() < BLOCK_BUDGET {
                    continue;
                }
                return Some((reason, false));
            }
            // Cut or failed: the rest of the run goes back to the queue for
            // other connections, and this one retries only its first block.
            self.give_back(window, false, true);
            match window.cut {
                // A slow fetch the installer is not waiting on makes way
                // for one it is; its block goes to the back of the queue.
                Some(Cut::Slow) if !window.urgent() => {
                    self.give_back(window, true, false);
                    return None;
                }
                // A fresh connection often takes a faster route; keep the
                // bytes already here and reconnect at once.
                Some(Cut::Slow) => {
                    if window.block_began.elapsed() >= BLOCK_BUDGET {
                        return Some((reason, false));
                    }
                    continue;
                }
                Some(Cut::Silent) => {}
                None => {
                    // Refused or throttled: hosts that limit parallel
                    // downloads answer extra connections this way.
                    if refused(status, code) {
                        self.signals.refusals.fetch_add(1, Ordering::Relaxed);
                        let limit = {
                            let mut shared = self.lock();
                            shared.lower();
                            self.changed.notify_all();
                            shared.limit
                        };
                        if index >= limit {
                            self.give_back(window, true, true);
                            return None;
                        }
                    }
                }
            }
            failures = if progressed { 1 } else { failures + 1 };
            if failures >= FETCH_ATTEMPTS {
                return Some((reason, status == 403));
            }
            // Past this the installer gives up on its read; start over instead.
            if window.block_began.elapsed() + backoff(failures) >= BLOCK_BUDGET {
                return Some((reason, false));
            }
            if !self.rest(transfer.0, backoff(failures)) {
                return Some((reason, false));
            }
        }
    }

    /// Wait before fetching again; false when the job or the pool stops.
    fn rest(&self, transfer: *mut Transfer, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        loop {
            let shared = self.lock();
            if shared.stop || controlled(transfer) {
                return false;
            }
            let now = Instant::now();
            if now >= until {
                return true;
            }
            let step = (until - now).min(Duration::from_millis(500));
            drop(
                self.changed
                    .wait_timeout(shared, step)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }
}

/// The job stopped or its transfer was told to stop.
#[cfg(not(test))]
fn controlled(transfer: *mut Transfer) -> bool {
    unsafe { orbit_transfer_controlled(transfer) }
}

/// Tests run the pool without a job.
#[cfg(test)]
fn controlled(_: *mut Transfer) -> bool {
    false
}

/// 1, 2, then 4 seconds between fetches of a failing block.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.saturating_sub(1).min(2))
}

/// Fetches provider ranges with the job's own route (URL, TorBox or provider
/// headers, cookies and the If-Match/If-Unmodified-Since identity check) on
/// several connections, ahead of where the installer is reading.
struct Source {
    pool: std::sync::Arc<Pool>,
    threads: Vec<std::thread::JoinHandle<()>>,
    total: i64,
    out: Vec<u8>,
    /// The failed fetch found the file gone or changed at the provider.
    gone: bool,
}

impl Source {
    fn new(
        transfer: *mut Transfer,
        total: i64,
        conditions: *mut c_void,
        connections: usize,
    ) -> Option<Self> {
        let count = connections.clamp(1, CONNECTIONS);
        // Each handle is configured here, on the transfer's thread.
        let connections: Vec<Connection> = (0..count)
            .map(|_| Easy::new(transfer).map(Connection))
            .collect::<Option<_>>()?;
        Self::start(Raw(transfer), Raw(conditions), total, connections)
    }

    /// Run one fetching thread for each of `connections`.
    fn start(
        shared_transfer: Raw,
        shared_conditions: Raw,
        total: i64,
        connections: Vec<Connection>,
    ) -> Option<Self> {
        let count = connections.len();
        let pool = std::sync::Arc::new(Pool {
            state: std::sync::Mutex::new(Shared {
                blocks: Vec::new(),
                queue: std::collections::VecDeque::new(),
                clock: 0,
                stop: false,
                limit: count,
                connections: count,
                lowered: Instant::now(),
                cool_until: None,
                refusals: 0,
                busy: 0,
            }),
            changed: std::sync::Condvar::new(),
            signals: Signals::default(),
        });
        let mut threads = Vec::new();
        for (index, connection) in connections.into_iter().enumerate() {
            let pool = std::sync::Arc::clone(&pool);
            let spawned = std::thread::Builder::new()
                .name("orbit-pkg-stream".into())
                .spawn(move || {
                    pool.work(index, connection, shared_transfer, shared_conditions, total)
                });
            match spawned {
                Ok(thread) => threads.push(thread),
                Err(_) if !threads.is_empty() => break,
                Err(_) => return None,
            }
        }
        Some(Self {
            pool,
            threads,
            total,
            out: Vec::new(),
            gone: false,
        })
    }

    /// Put `offset..offset+size` in `out` if its blocks have arrived; otherwise
    /// make sure they are being fetched and return false.
    fn ready(&mut self, offset: i64, size: i64) -> Result<bool, Vec<u8>> {
        if plan(offset, size, self.total).is_none() {
            return Err(b"The PS5 installer asked for a range outside the package.".to_vec());
        }
        // Blocks sit on a fixed grid, so streams reading near each other share them.
        let starts = grid(offset, size);
        let mut shared = self.pool.lock();
        let mut ready = true;
        for &start in &starts {
            let index = shared.blocks.iter().position(|block| block.start == start);
            match index {
                None => {
                    let length = WINDOW.min(self.total - start);
                    self.pool.want(&mut shared, start, length, true);
                    ready = false;
                }
                Some(index) if shared.blocks[index].failed.is_some() => {
                    let reason = shared.blocks[index].failed.clone().unwrap_or_default();
                    self.gone = shared.blocks[index].gone;
                    shared.blocks.swap_remove(index);
                    return Err(reason);
                }
                Some(index) if shared.blocks[index].data.is_some() => {}
                Some(index) => {
                    ready = false;
                    // The installer waits on it now: ahead of read-ahead blocks.
                    let block = &mut shared.blocks[index];
                    block.urgent.store(true, Ordering::Relaxed);
                    if !block.taken {
                        block.waiting.get_or_insert_with(Instant::now);
                        let length = block.length;
                        if let Some(queued) = shared.queue.iter().position(|&(at, _)| at == start)
                            && queued > 0
                        {
                            shared.queue.remove(queued);
                            shared.queue.push_front((start, length));
                            self.pool.changed.notify_all();
                        }
                    }
                }
            }
        }
        let starving = shared.blocks.iter().any(|block| {
            !block.taken
                && block.data.is_none()
                && block.waiting.is_some_and(|since| since.elapsed() >= STARVE)
        });
        self.pool
            .signals
            .starving
            .store(starving, Ordering::Relaxed);
        if !ready {
            return Ok(false);
        }
        self.out.clear();
        for &start in &starts {
            shared.clock += 1;
            let clock = shared.clock;
            let Some(block) = shared.blocks.iter_mut().find(|block| block.start == start) else {
                continue;
            };
            block.used = clock;
            block.read = true;
            let data = block.data.as_deref().unwrap_or_default();
            let from = (offset.max(start) - start) as usize;
            let to = ((offset + size).min(start + block.length) - start) as usize;
            self.out.extend_from_slice(&data[from..to]);
        }
        let end = starts.last().copied().unwrap_or(0) + WINDOW;
        let held: Vec<i64> = shared.blocks.iter().map(|block| block.start).collect();
        for (next, length) in ahead(end, self.total, &held) {
            self.pool.want(&mut shared, next, length, false);
        }
        if self.out.len() == size as usize {
            Ok(true)
        } else {
            Err(b"The provider returned a short range.".to_vec())
        }
    }

    /// Sleep until a connection finishes a block, or `timeout` passes.
    fn wait(&self, timeout: Duration) {
        let shared = self.pool.lock();
        drop(self.pool.changed.wait_timeout(shared, timeout));
    }
}

impl RangeSource for Source {
    fn ready(&mut self, offset: i64, size: i64) -> Result<bool, Vec<u8>> {
        Source::ready(self, offset, size)
    }

    fn out(&self) -> &[u8] {
        &self.out
    }

    fn wait(&self, timeout: Duration) {
        Source::wait(self, timeout)
    }

    fn gone(&self) -> bool {
        self.gone
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        {
            let mut shared = self.pool.lock();
            shared.stop = true;
            shared.queue.clear();
        }
        self.pool.signals.halt.store(true, Ordering::Relaxed);
        self.pool.changed.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn set_progress(job: *mut Job, served: i64, phase: &CStr) {
    let _lock = OrbitLock::acquire();
    unsafe {
        orbit_transfer_set_received_locked(job, served);
        orbit_transfer_delivery_phase_locked(job, phase.as_ptr());
    }
}

fn text(buffer: &[c_char]) -> &CStr {
    CStr::from_bytes_until_nul(unsafe {
        std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), buffer.len())
    })
    .unwrap_or_default()
}

/// What the installer's status means for the stream.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Running,
    Installed,
    Failed,
}

pub(super) fn verdict(state: &CStr) -> Verdict {
    match state.to_bytes() {
        b"completed" => Verdict::Installed,
        b"failed" | b"cancelled" => Verdict::Failed,
        _ => Verdict::Running,
    }
}

/// ShadowMountPlus gave up waiting on the provider (`pkg_stream_lost`): the
/// link is retried like a stalled download. Other failures are the package's.
fn installer_failed(progress: &Progress) -> Outcome {
    let message = text(&progress.message).to_bytes();
    if message
        .windows(STREAM_LOST.len())
        .any(|part| part == STREAM_LOST)
    {
        Outcome::Interrupted(failure(progress))
    } else {
        Outcome::Failed(failure(progress))
    }
}

/// ShadowMountPlus's text for `pkg_stream_lost`.
const STREAM_LOST: &[u8] = b"streaming source stopped responding";

fn failure(progress: &Progress) -> Vec<u8> {
    let message = text(&progress.message);
    let mut out = if message.is_empty() {
        FAILED.to_bytes().to_vec()
    } else {
        [b"ShadowMount: ", message.to_bytes()].concat()
    };
    if progress.error != 0 {
        out.extend_from_slice(format!(" (0x{:08X})", progress.error as u32).as_bytes());
    }
    out
}

/// Sleep for `time` unless the installation stops first. Returns false when stopped.
fn pause(host: &dyn Host, time: Duration) -> bool {
    let until = Instant::now() + time;
    while Instant::now() < until {
        if host.stopped() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    !host.stopped()
}

pub(super) fn installer_busy(error: &CStr) -> bool {
    let error = error.to_bytes();
    [b"storage_busy".as_slice(), b"already running"]
        .iter()
        .any(|needle| error.windows(needle.len()).any(|part| part == *needle))
}

/// Set while an Orbit link installation holds ShadowMountPlus's single
/// installation slot; the package installer waits for it too.
static STREAMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn streaming() -> bool {
    STREAMING.load(std::sync::atomic::Ordering::Acquire)
}

/// This installation's hold on the installer slot, released when dropped.
pub(super) struct Turn;

impl Turn {
    /// Wait for the slot. A link installation also waits for the package
    /// installer's own submissions; `package` is set when the package
    /// installer itself takes the slot.
    pub(super) fn take(host: &dyn Host, package: bool) -> Option<Self> {
        let mut shown = false;
        loop {
            let free = STREAMING
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                )
                .is_ok();
            // The package installer's own submissions finish before a stream starts.
            if free
                && (package
                    || !crate::backend::package_receipts::installation::packages_installing())
            {
                return Some(Self);
            }
            if free {
                STREAMING.store(false, std::sync::atomic::Ordering::Release);
            }
            if !shown {
                host.progress(0, WAITING);
                shown = true;
            }
            if !pause(host, TURN_POLL) {
                return None;
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        STREAMING.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Wait while the chain item before this job is still on its way. Returns the
/// outcome when the job stops or the chain is broken.
fn wait_for_chain(host: &JobHost) -> Option<Outcome> {
    let job = host.job;
    let after = {
        let _lock = OrbitLock::acquire();
        unsafe { CStr::from_ptr(orbit_transfer_install_after_locked(job)) }.to_owned()
    };
    if after.is_empty() {
        return None;
    }
    let mut shown = false;
    loop {
        match crate::backend::package_receipts::installation::dependency(&after) {
            (crate::backend::package_receipts::installation::Dependency::Ready, _) => return None,
            (crate::backend::package_receipts::installation::Dependency::Blocked, title) => {
                let mut message = b"Install ".to_vec();
                message.extend_from_slice(title.to_bytes());
                message.extend_from_slice(b" first, then retry this download.");
                return Some(Outcome::Failed(message));
            }
            (crate::backend::package_receipts::installation::Dependency::Waiting, title) => {
                if !shown {
                    let mut phase = b"Installs after ".to_vec();
                    phase.extend_from_slice(title.to_bytes());
                    phase.push(b'.');
                    if let Ok(phase) = CString::new(phase) {
                        set_progress(job, 0, &phase);
                    }
                    shown = true;
                }
            }
        }
        if !pause(host, TURN_POLL * 2) {
            return Some(Outcome::Stopped);
        }
    }
}

/// Whether a new download of `release` to `storage` installs from its link by
/// default: one PKG file for the internal drive, with a ShadowMountPlus that
/// accepts streamed installations. Library replacements keep their own flow.
/// Before ShadowMountPlus has answered a capability check (Orbit or the PS5
/// just started), the job is marked anyway and the transfer asks again when
/// it starts, downloading normally only if streaming really isn't available.
pub(super) fn default_for(release: &Release, storage: &CStr, replacement: bool) -> bool {
    !replacement
        && storage == c"internal"
        && matches!(
            super::release::text(&release.format).to_bytes(),
            b"PKG" | b"FPKG"
        )
        && release.compression[0] == 0
        && !release.archive_unverified
        && (unsafe { package_platform_available(true) }
            || !super::library_state::package_caps_known())
}

/// Whether ShadowMountPlus can take a streamed installation now. The regular
/// check runs every 15 seconds; when it hasn't reported streaming, ask again
/// before giving up on the link installation.
pub(super) fn platform_ready() -> bool {
    if unsafe { package_platform_available(true) } {
        return true;
    }
    for wait in [0, 2, 5] {
        if wait > 0 {
            std::thread::sleep(std::time::Duration::from_secs(wait));
        }
        if super::library_worker::refresh_package_caps() {
            break;
        }
    }
    unsafe { package_platform_available(true) }
}

/// Whether the resolved file can still be fed to the installer: its size is
/// known and its name, when known, is a package.
pub(super) fn resolved_streamable(name: &CStr, size: i64) -> bool {
    let name = name.to_bytes().to_ascii_lowercase();
    size > 0 && (name.is_empty() || name.ends_with(b".pkg") || name.ends_with(b".fpkg"))
}

/// Run one link installation. `name` is the package's display name and
/// `conditions` the job's validator header list (may be null).
pub(super) fn install(
    transfer: *mut Transfer,
    job: *mut Job,
    name: &CStr,
    total: i64,
    conditions: *mut c_void,
    connections: usize,
) -> Outcome {
    if total <= 0 || !unsafe { package_platform_available(true) } {
        return Outcome::Failed(UNAVAILABLE.to_bytes().to_vec());
    }
    let host = JobHost { transfer, job };
    // A patch or add-on in an ordered chain waits for the item before it.
    if let Some(outcome) = wait_for_chain(&host) {
        return outcome;
    }
    // ShadowMountPlus runs one installation at a time.
    let waiting = Instant::now();
    let Some(_turn) = Turn::take(&host, false) else {
        return Outcome::Stopped;
    };
    super::diagnostics::stage_ms(c"stream-turn", true, waiting);
    let Some(mut source) = Source::new(transfer, total, conditions, connections) else {
        return Outcome::Failed(b"Could not initialize transfer.".to_vec());
    };
    serve(&host, &mut source, name, total, INSTALLING)
}

/// Hand `source` to the PS5 installer through ShadowMountPlus and answer its
/// range requests until the installation ends. The caller holds the `Turn`.
pub(super) fn serve(
    host: &dyn Host,
    source: &mut dyn RangeSource,
    name: &CStr,
    total: i64,
    phase: &'static CStr,
) -> Outcome {
    let Some(api) = Api::new() else {
        return Outcome::Failed(UNAVAILABLE.to_bytes().to_vec());
    };
    host.progress(0, phase);
    let mut id = 0;
    let mut token = [0 as c_char; 33];
    let mut error = [0 as c_char; 256];
    let submitting = Instant::now();
    loop {
        let submitted = unsafe {
            package_platform_submit(
                c"".as_ptr(),
                name.as_ptr(),
                total,
                &mut id,
                ptr::from_mut(&mut token),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        match submitted {
            0 => {
                super::diagnostics::stage_ms(c"stream-submit", true, submitting);
                break;
            }
            1 => {
                super::diagnostics::stage_ms(c"stream-submit", false, submitting);
                return Outcome::Failed(UNCONFIRMED.to_bytes().to_vec());
            }
            // Another installation or file operation holds the installer.
            _ if installer_busy(text(&error)) => {
                host.progress(0, WAITING);
                if !pause(host, TURN_POLL * 5) {
                    return Outcome::Stopped;
                }
                host.progress(0, phase);
            }
            _ => {
                let reason = text(&error);
                let reason = if reason.is_empty() {
                    UNAVAILABLE
                } else {
                    reason
                };
                return Outcome::Failed(reason.to_bytes().to_vec());
            }
        }
    }
    let token = text(&token).to_owned();
    let mut run = Run {
        host,
        name,
        total,
        id,
        api: &api,
        status: Reader::default(),
        source,
        phase,
        served: 0,
        progress: unsafe { std::mem::zeroed() },
        submitted: Some(Instant::now()),
    };
    // The WebSocket channel keeps up to four ranges outstanding; the HTTP
    // routes are the fallback for a server that does not offer it.
    let port = stream_port();
    let socket = (port != 0)
        .then(|| Socket::connect(port, &token.to_string_lossy()))
        .flatten();
    let outcome = match socket {
        Some(socket) => run.serve_socket(socket),
        None => run.serve_http(&token),
    };
    if matches!(outcome, Outcome::Installed) {
        host.progress(total, c"");
    }
    outcome
}

/// One installation in progress.
struct Run<'a> {
    host: &'a dyn Host,
    name: &'a CStr,
    total: i64,
    id: i64,
    api: &'a Api,
    status: Reader,
    source: &'a mut dyn RangeSource,
    phase: &'static CStr,
    /// Bytes handed to the installer; it reads the package out of order.
    served: i64,
    progress: Progress,
    /// When ShadowMountPlus accepted the stream, until the first range is served.
    submitted: Option<Instant>,
}

impl Run<'_> {
    fn stopped(&self) -> bool {
        self.host.stopped()
    }

    fn source_failed(&self, reason: Vec<u8>) -> Outcome {
        self.api.cancel(self.id);
        if self.stopped() {
            return Outcome::Stopped;
        }
        let mut message = SOURCE_FAILED.to_bytes().to_vec();
        message.push(b' ');
        message.extend_from_slice(&reason);
        // Only a link that is gone moves to the next mirror; a slow or busy
        // provider is retried like any other download.
        if self.source.gone() {
            Outcome::Source(message)
        } else {
            Outcome::Interrupted(message)
        }
    }

    fn delivered(&mut self, size: i64) {
        if let Some(submitted) = self.submitted.take() {
            super::diagnostics::stage_ms(c"stream-first-range", true, submitted);
        }
        self.served += size;
        self.host.progress(self.served.min(self.total), self.phase);
    }

    /// The connection is gone: the installer's own state decides the outcome.
    fn finish(&mut self) -> Outcome {
        settle(
            &mut self.status,
            self.id,
            self.name,
            &mut self.progress,
            true,
        )
        .unwrap_or_else(|| Outcome::Failed(ENDED.to_bytes().to_vec()))
    }

    fn serve_socket(&mut self, mut socket: Socket) -> Outcome {
        let mut pending = std::collections::VecDeque::<(u64, i64, i64)>::new();
        let mut widened = false;
        let mut last_poll = Instant::now();
        let mut last_activity = Instant::now();
        loop {
            if self.stopped() {
                self.api.cancel(self.id);
                return Outcome::Stopped;
            }
            loop {
                match socket.next() {
                    Ok(None) => break,
                    Ok(Some(Message::Ready { max_window })) if max_window >= 4 && !widened => {
                        widened = true;
                        if socket.send_text(WINDOW_REQUEST).is_err() {
                            return self.finish();
                        }
                    }
                    Ok(Some(Message::Range { id, offset, size })) => {
                        pending.push_back((id, offset, size))
                    }
                    Ok(Some(Message::Closed)) => return self.finish(),
                    Ok(Some(_)) => {}
                    Err(()) => {
                        self.api.cancel(self.id);
                        return Outcome::Failed(
                            b"ShadowMountPlus sent an invalid stream message.".to_vec(),
                        );
                    }
                }
            }
            // Answer whichever outstanding range has its bytes first.
            let mut sent = false;
            for index in 0..pending.len() {
                let (id, offset, size) = pending[index];
                match self.source.ready(offset, size) {
                    Ok(false) => {}
                    Ok(true) => {
                        if socket.send_range(id, self.source.out()).is_err() {
                            return self.finish();
                        }
                        pending.remove(index);
                        self.delivered(size);
                        last_activity = Instant::now();
                        sent = true;
                        break;
                    }
                    Err(reason) => return self.source_failed(reason),
                }
            }
            if sent {
                continue;
            }
            if !pending.is_empty() {
                self.source.wait(Duration::from_millis(20));
            }
            let wait = if pending.is_empty() {
                Duration::from_millis(100)
            } else {
                Duration::ZERO
            };
            match socket.receive(wait) {
                Ok(true) => {}
                Ok(false) | Err(_) => return self.finish(),
            }
            if last_poll.elapsed() >= POLL_EVERY {
                last_poll = Instant::now();
                if let Some(outcome) = settle(
                    &mut self.status,
                    self.id,
                    self.name,
                    &mut self.progress,
                    false,
                ) {
                    return outcome;
                }
                if self.progress.received != 0 {
                    last_activity = Instant::now();
                }
            }
            if last_activity.elapsed() >= SILENCE {
                self.api.cancel(self.id);
                return Outcome::Failed(STALLED.to_bytes().to_vec());
            }
        }
    }

    fn serve_http(&mut self, token: &CStr) -> Outcome {
        let request = request_body(token);
        let mut error = [0 as c_char; 256];
        let mut last_poll = Instant::now();
        let mut last_activity = Instant::now();
        let mut hiccups = 0;
        loop {
            if self.stopped() {
                self.api.cancel(self.id);
                return Outcome::Stopped;
            }
            let range = self
                .api
                .post(c"packages/stream/request", &request, false, &mut error);
            // HTTP 404/410: the session is gone. Anything else is a loopback hiccup.
            let ended = !range.ok() && session_gone(text(&error));
            if !range.ok() && !ended {
                hiccups += 1;
                if hiccups >= HICCUP_LIMIT {
                    self.api.cancel(self.id);
                    return Outcome::Failed(ENDED.to_bytes().to_vec());
                }
                std::thread::sleep(IDLE * 5);
                continue;
            }
            hiccups = 0;
            let next = range.int(c"id").unwrap_or(0);
            if next > 0 {
                let (Some(offset), Some(size)) = (range.int(c"offset"), range.int(c"size")) else {
                    self.api.cancel(self.id);
                    return Outcome::Failed(b"ShadowMountPlus sent an invalid range.".to_vec());
                };
                drop(range);
                if let Err(reason) = read(&mut *self.source, self.host, offset, size) {
                    return self.source_failed(reason);
                }
                let bytes = self.source.out();
                let reply = self
                    .api
                    .post(&chunk_route(token, next), bytes, true, &mut error);
                // HTTP 409: the range was already taken after a lost reply.
                if !reply.ok() && !text(&error).to_bytes().windows(8).any(|w| w == b"HTTP 409") {
                    drop(reply);
                    return self.finish();
                }
                self.delivered(size);
                last_activity = Instant::now();
                continue;
            }
            drop(range);
            if ended || last_poll.elapsed() >= POLL_EVERY {
                last_poll = Instant::now();
                if let Some(outcome) = settle(
                    &mut self.status,
                    self.id,
                    self.name,
                    &mut self.progress,
                    ended,
                ) {
                    return outcome;
                }
                if self.progress.received != 0 {
                    last_activity = Instant::now();
                }
            }
            if last_activity.elapsed() >= SILENCE {
                self.api.cancel(self.id);
                return Outcome::Failed(STALLED.to_bytes().to_vec());
            }
            std::thread::sleep(IDLE);
        }
    }
}

/// Poll the installer once. `ended`: the stream session is gone, so a running
/// state is not expected to finish on its own.
fn settle(
    reader: &mut Reader,
    id: i64,
    name: &CStr,
    progress: &mut Progress,
    ended: bool,
) -> Option<Outcome> {
    let polled = unsafe { poll_with(reader, id, true, name.as_ptr(), progress) };
    if polled != 0 {
        return ended.then(|| Outcome::Failed(ENDED.to_bytes().to_vec()));
    }
    match verdict(text(&progress.state)) {
        Verdict::Installed => Some(Outcome::Installed),
        Verdict::Failed => Some(installer_failed(progress)),
        Verdict::Running if ended => {
            // The installer keeps writing and finalizing after the last chunk,
            // which takes minutes for a large package. The job completes (and
            // a shutdown after it may begin) only once ShadowMountPlus reports
            // the installation complete. Give up only when it stops making
            // progress or stops answering.
            let mut last = (progress.received, Instant::now());
            let mut unanswered = 0;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if unsafe { poll_with(reader, id, true, name.as_ptr(), progress) } != 0 {
                    unanswered += 1;
                    if unanswered >= FINISH_UNANSWERED {
                        break;
                    }
                    continue;
                }
                unanswered = 0;
                match verdict(text(&progress.state)) {
                    Verdict::Installed => return Some(Outcome::Installed),
                    Verdict::Failed => return Some(installer_failed(progress)),
                    Verdict::Running => {}
                }
                if progress.received != last.0 {
                    last = (progress.received, Instant::now());
                } else if last.1.elapsed() >= SILENCE {
                    break;
                }
            }
            Some(Outcome::Failed(ENDED.to_bytes().to_vec()))
        }
        Verdict::Running => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_sized_packages_and_judges_installer_replies() {
        // streams only sized package files
        {
            assert!(resolved_streamable(c"Game.PKG", 10));
            assert!(resolved_streamable(c"game.fpkg", 10));
            assert!(resolved_streamable(c"", 10));
            assert!(!resolved_streamable(c"game.rar", 10));
            assert!(!resolved_streamable(c"game.pkg", 0));
        }
        // builds shadowmount stream requests
        {
            let token = c"0123456789abcdef0123456789abcdef";
            assert_eq!(
                request_body(token),
                br#"{"token":"0123456789abcdef0123456789abcdef","client":1}"#
            );
            assert_eq!(
                chunk_route(token, 42).as_c_str(),
                c"packages/stream/chunk?token=0123456789abcdef0123456789abcdef&id=42"
            );
            assert!(chunk_route(token, i64::MAX).count_bytes() < 120);
        }
        // only 404 and 410 end the session
        {
            assert!(session_gone(
                c"ShadowMount: stream session is unavailable (HTTP 404)."
            ));
            assert!(session_gone(
                c"ShadowMount: stream session ended (HTTP 410)."
            ));
            assert!(!session_gone(
                c"Could not read ShadowMount inventory: Timeout was reached."
            ));
            assert!(!session_gone(c"ShadowMount: busy (HTTP 409)."));
        }
        // maps installer states
        {
            assert_eq!(verdict(c"completed"), Verdict::Installed);
            assert_eq!(verdict(c"failed"), Verdict::Failed);
            assert_eq!(verdict(c"cancelled"), Verdict::Failed);
            for state in [c"preparing", c"installing", c"finalizing", c""] {
                assert_eq!(verdict(state), Verdict::Running);
            }
        }
        // judges capped overlong refused and cut replies
        {
            let mib = 1024 * 1024;
            let block = 8 * mib;
            // A whole block, or a 200 that is the whole small file.
            assert_eq!(judge(0, 206, false, None, 0, block, block, false), Fetched::Done);
            assert_eq!(judge(0, 200, false, None, 0, block, block, true), Fetched::Done);
            // A host that caps each reply at 3 MiB: progress, ask for the rest.
            assert_eq!(judge(0, 206, false, None, 0, 3 * mib, block, false), Fetched::Partial);
            assert_eq!(judge(0, 206, false, None, 6 * mib, block, block, false), Fetched::Done);
            // A reply that ran past the range still completed the block (curl 23).
            assert_eq!(judge(23, 206, true, None, 0, block, block, false), Fetched::Done);
            // Refused, throttled or ignoring the range.
            assert_eq!(judge(0, 429, false, None, 0, 0, block, false), Fetched::Failed);
            assert_eq!(judge(0, 200, false, None, 0, block, block, false), Fetched::Failed);
            // A reply with nothing new, or one Orbit cut itself, is not progress.
            assert_eq!(judge(0, 206, false, None, mib, mib, block, false), Fetched::Failed);
            assert_eq!(judge(42, 206, false, Some(Cut::Slow), 0, mib, block, false), Fetched::Failed);
            assert_eq!(judge(23, 206, true, Some(Cut::Silent), 0, block, block, false), Fetched::Failed);
        }
    }

    #[test]
    fn reads_ahead_on_the_block_grid_without_repeats() {
        // plans a read ahead window inside the file
        {
            let mib = 1024 * 1024;
            assert_eq!(plan(0, mib, 100 * mib), Some((0, WINDOW)));
            assert_eq!(plan(95 * mib, mib, 100 * mib), Some((95 * mib, 5 * mib)));
            assert_eq!(plan(99 * mib, mib, 100 * mib), Some((99 * mib, mib)));
            assert_eq!(plan(99 * mib, 2 * mib, 100 * mib), None);
            assert_eq!(plan(-1, mib, 100 * mib), None);
            assert_eq!(plan(0, 0, 100 * mib), None);
            assert_eq!(plan(0, RANGE_LIMIT + 1, 100 * mib), None);
        }
        // fetches ahead of each stream without repeats
        {
            let total = 100 * WINDOW + 5;
            let steps = |from: i64| {
                (0..AHEAD as i64)
                    .map(|step| (from + step * WINDOW, WINDOW))
                    .collect::<Vec<_>>()
            };
            assert_eq!(ahead(0, total, &[]), steps(0));
            let mut skipped = steps(WINDOW);
            skipped.remove(1);
            assert_eq!(
                ahead(WINDOW, total, &[2 * WINDOW]),
                skipped,
                "a held block is not fetched again"
            );
            assert_eq!(
                ahead(100 * WINDOW, total, &[]),
                vec![(100 * WINDOW, 5)],
                "never past the end"
            );
            assert!(ahead(total, total, &[]).is_empty());
        }
        // aligns reads to the block grid
        {
            let mib = 1024 * 1024;
            assert_eq!(grid(3 * mib, mib), vec![0]);
            assert_eq!(
                grid(WINDOW - mib, 2 * mib),
                vec![0, WINDOW],
                "a straddling read uses both"
            );
            assert_eq!(grid(5 * WINDOW, mib), vec![5 * WINDOW]);
        }
        // evicts the oldest fetched block only
        {
            assert_eq!(
                evict([(true, true, 9), (false, false, 1), (true, true, 4)]),
                Some(2)
            );
            assert_eq!(
                evict([(true, false, 1), (true, true, 8)]),
                Some(1),
                "a block read already goes before one fetched ahead"
            );
            assert_eq!(
                evict([(false, false, 1), (false, false, 2)]),
                None,
                "blocks being fetched stay"
            );
        }
        // collect keeps the planned window and stops past it
        {
            let mut window = Window::new(ptr::null_mut());
            window.begin([claim(0, 4)].into());
            assert_eq!(window.request(100), Some((0, 4)));
            assert_eq!(feed(&mut window, b"abc"), 3);
            assert!(!window.overflow);
            // A server that sends past the range still delivered the block.
            assert_eq!(feed(&mut window, b"abc"), 0);
            assert_eq!(window.done, vec![(0, b"abca".to_vec())]);
            assert!(window.overflow);
            assert!(window.run.is_empty());
        }
        // one reply delivers each block of its run as it completes
        {
            let mut window = Window::new(ptr::null_mut());
            window.begin([claim(10, 3), claim(13, 3), claim(16, 2)].into());
            assert_eq!(window.request(100), Some((10, 18)));
            assert_eq!(feed(&mut window, b"abcd"), 4);
            assert_eq!(window.done, vec![(10, b"abc".to_vec())], "handed over before the reply ends");
            assert_eq!(window.data, b"d");
            // A cut reply: the retry asks only for what is missing.
            assert_eq!(window.request(100), Some((14, 18)));
            assert_eq!(feed(&mut window, b"efgh"), 4);
            assert_eq!(
                window.done,
                vec![(10, b"abc".to_vec()), (13, b"def".to_vec()), (16, b"gh".to_vec())]
            );
            assert!(window.run.is_empty());
            assert_eq!((window.got, window.left), (4, 0));
        }
        // runs take contiguous queued blocks while idle connections have work
        {
            let block = |start: i64| Block {
                spare: Vec::new(),
                start,
                length: 10,
                data: None,
                failed: None,
                gone: false,
                used: 0,
                read: false,
                urgent: std::sync::Arc::default(),
                taken: false,
                waiting: None,
            };
            let shared = |limit: usize, starts: &[i64]| Shared {
                blocks: starts.iter().map(|&start| block(start)).collect(),
                queue: starts.iter().map(|&start| (start, 10)).collect(),
                clock: 0,
                stop: false,
                limit,
                connections: 8,
                lowered: Instant::now(),
                cool_until: None,
                refusals: 0,
                busy: 0,
            };
            let starts = |run: std::collections::VecDeque<Claim>| -> Vec<i64> {
                run.iter().map(|claim| claim.start).collect()
            };
            // A recycled slot keeps its allocation through a partial reply and retry.
            let mut recycled = shared(1, &[0]);
            recycled.queue.pop_front();
            recycled.blocks[0].spare = Vec::with_capacity(10);
            let storage = recycled.blocks[0].spare.as_ptr();
            let mut window = Window::new(ptr::null_mut());
            window.begin(recycled.claim(0, 10).unwrap());
            assert_eq!(window.request(10), Some((0, 10)));
            assert_eq!(feed(&mut window, b"first"), 5);
            assert_eq!(window.request(10), Some((5, 10)));
            assert_eq!(feed(&mut window, b"again"), 5);
            assert_eq!(window.done[0].1.as_ptr(), storage);
            assert_eq!(window.done[0].1, b"firstagain");
            // One connection left (a host refused the rest): one long request.
            let mut alone = shared(1, &[0, 10, 20, 30, 40, 50, 60]);
            alone.queue.pop_front();
            assert_eq!(starts(alone.claim(0, 10).expect("wanted")), vec![0, 10, 20, 30, 40]);
            assert_eq!(alone.queue, vec![(50, 10), (60, 10)]);
            assert!(alone.blocks[..5].iter().all(|block| block.taken));
            assert_eq!(alone.busy, 1);
            assert!(alone.claim(10, 10).is_none(), "taken blocks are not taken twice");
            // Eight connections idle: each block keeps its own connection.
            let mut many = shared(8, &[0, 10, 20, 30]);
            many.queue.pop_front();
            assert_eq!(starts(many.claim(0, 10).expect("wanted")), vec![0]);
            // Two connections, a gap and a block the installer waits on.
            let mut gap = shared(2, &[0, 10, 30, 40, 50]);
            gap.blocks[4].urgent.store(true, Ordering::Relaxed);
            gap.queue.pop_front();
            assert_eq!(starts(gap.claim(0, 10).expect("wanted")), vec![0, 10]);
            gap.queue.pop_front();
            assert_eq!(starts(gap.claim(30, 10).expect("wanted")), vec![30, 40]);
            assert!(gap.claim(70, 10).is_none(), "a block nobody wants is skipped");
        }
    }

    fn claim(start: i64, length: i64) -> Claim {
        Claim {
            spare: Vec::new(),
            start,
            length,
            urgent: std::sync::Arc::default(),
        }
    }

    fn feed(window: &mut Window, bytes: &[u8]) -> usize {
        let mut chunk = bytes.to_vec();
        let context = ptr::from_mut(window).cast();
        unsafe { collect(chunk.as_mut_ptr().cast(), 1, chunk.len(), context) }
    }

    #[test]
    fn connections_adapt_to_speed_and_refusals() {
        // reconnects only connections far slower than the rest
        {
            let mib = 1024 * 1024;
            // No speed known yet, or about as fast as the others: leave it.
            assert!(!too_slow(10_000.0, 8 * mib, 0.0, true, false));
            assert!(!too_slow(3e6, 8 * mib, 4e6, true, false));
            // Waited on and the rest would take over 20 s.
            assert!(too_slow(100_000.0, 8 * mib, 4e6, true, false));
            // Waited on but nearly done.
            assert!(!too_slow(100_000.0, 512 * 1024, 4e6, true, false));
            // Read-ahead gives way only while a waited-on block has no connection.
            assert!(!too_slow(100_000.0, 8 * mib, 4e6, false, false));
            assert!(too_slow(100_000.0, 8 * mib, 4e6, false, true));
        }
        // only refusals lower the connection limit
        {
            for status in [403, 429, 503, 509] {
                assert!(refused(status, 22));
            }
            assert!(refused(0, 7));
            // Orbit's own cut (curl 42), timeouts and missing files are not refusals.
            assert!(!refused(0, 42));
            assert!(!refused(206, 42));
            assert!(!refused(0, 28));
            assert!(!refused(404, 22));
        }
        // connection limit climbs back after a calm stretch
        {
            let mut shared = Shared {
                blocks: Vec::new(),
                queue: std::collections::VecDeque::new(),
                clock: 0,
                stop: false,
                limit: 8,
                connections: 8,
                lowered: Instant::now(),
                cool_until: None,
                refusals: 0,
                busy: 0,
            };
            shared.lower();
            assert_eq!(shared.limit, 4);
            // A refusal pauses the whole pool, longer after each one.
            let first = shared.cool_until.expect("pool pauses after a refusal");
            assert!(first > Instant::now());
            assert_eq!(shared.refusals, 1);
            assert!(!shared.recover());
            shared.lowered -= RECOVER;
            assert!(shared.recover());
            assert_eq!(shared.limit, 5);
            shared.limit = 8;
            shared.lowered -= RECOVER;
            assert!(!shared.recover());
        }
        // smooths connection speed
        {
            assert_eq!(smooth(0, 400), 400);
            assert_eq!(smooth(400, 800), 500);
        }
    }

    /// A local provider for the fetch pool: Range replies on keep-alive
    /// connections, optionally capped, refusing past a number of replies in
    /// flight at once.
    mod provider {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        pub(super) fn byte(at: usize) -> u8 {
            (at.wrapping_mul(31) ^ (at >> 13)) as u8
        }

        #[derive(Default)]
        pub(super) struct Counts {
            pub(super) connections: AtomicUsize,
            pub(super) requests: AtomicUsize,
            pub(super) refused: AtomicUsize,
            active: AtomicUsize,
        }

        pub(super) struct Rules {
            pub(super) size: usize,
            /// Most bytes in one reply.
            pub(super) cap: usize,
            /// Replies in flight at once before 429.
            pub(super) parallel: usize,
        }

        pub(super) fn start(rules: Rules) -> (String, Arc<Counts>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!("http://{}/game.pkg", listener.local_addr().expect("address"));
            let counts = Arc::new(Counts::default());
            let rules = Arc::new(rules);
            let shared = Arc::clone(&counts);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    shared.connections.fetch_add(1, Ordering::Relaxed);
                    let (counts, rules) = (Arc::clone(&shared), Arc::clone(&rules));
                    std::thread::spawn(move || serve(stream, &counts, &rules));
                }
            });
            (url, counts)
        }

        fn serve(stream: TcpStream, counts: &Counts, rules: &Rules) {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut out = stream;
            loop {
                let mut range = None;
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let header = line.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    if let Some(value) = header.strip_prefix("Range: bytes=") {
                        let (first, last) = value.split_once('-').expect("range");
                        range = Some((
                            first.parse::<usize>().expect("first"),
                            last.parse::<usize>().expect("last"),
                        ));
                    }
                }
                counts.requests.fetch_add(1, Ordering::Relaxed);
                let (first, last) = range.expect("a range request");
                if counts.active.fetch_add(1, Ordering::SeqCst) >= rules.parallel {
                    counts.active.fetch_sub(1, Ordering::SeqCst);
                    counts.refused.fetch_add(1, Ordering::Relaxed);
                    let reply = "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 4\r\n\r\nbusy";
                    if out.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                    continue;
                }
                let last = last.min(first.saturating_add(rules.cap - 1)).min(rules.size - 1);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {first}-{last}/{}\r\n\r\n",
                    last + 1 - first,
                    rules.size
                );
                let mut sent = out.write_all(head.as_bytes()).is_ok();
                let mut at = first;
                while sent && at <= last {
                    let end = (at + 256 * 1024).min(last + 1);
                    let piece: Vec<u8> = (at..end).map(byte).collect();
                    sent = out.write_all(&piece).is_ok();
                    at = end;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                counts.active.fetch_sub(1, Ordering::SeqCst);
                if !sent {
                    return;
                }
            }
        }
    }

    /// Read the whole file through a pool of `connections` the way the
    /// installer does, 1 MiB at a time, and check every byte.
    fn install_through(rules: provider::Rules, connections: usize) -> std::sync::Arc<provider::Counts> {
        let size = rules.size;
        let (url, counts) = provider::start(rules);
        let url = CString::new(url).expect("url");
        let handles = (0..connections)
            .map(|_| Easy::plain(&url).map(Connection))
            .collect::<Option<Vec<_>>>()
            .expect("curl handles");
        let total = size as i64;
        let mut source = Source::start(Raw(ptr::null_mut()), Raw(ptr::null_mut()), total, handles)
            .expect("pool");
        let deadline = Instant::now() + Duration::from_secs(60);
        let mib = 1024 * 1024;
        let mut offset = 0;
        while offset < total {
            let length = mib.min(total - offset);
            loop {
                match source.ready(offset, length) {
                    Ok(true) => break,
                    Ok(false) => source.wait(Duration::from_millis(40)),
                    Err(reason) => panic!("{}", String::from_utf8_lossy(&reason)),
                }
                assert!(Instant::now() < deadline, "the pool stalled at {offset}");
            }
            let from = offset as usize;
            assert!(
                source
                    .out
                    .iter()
                    .enumerate()
                    .all(|(index, &value)| value == provider::byte(from + index)),
                "wrong bytes near {offset}"
            );
            offset += length;
        }
        drop(source);
        counts
    }

    #[test]
    fn pool_installs_from_local_providers_with_few_requests() {
        // one connection reads long ranges on one socket
        {
            let blocks = 12;
            let counts = install_through(
                provider::Rules {
                    size: blocks * WINDOW as usize + 12345,
                    cap: usize::MAX,
                    parallel: usize::MAX,
                },
                1,
            );
            let requests = counts.requests.load(Ordering::Relaxed);
            assert!(requests <= blocks / 2, "{requests} requests for {} blocks", blocks + 1);
            assert_eq!(counts.connections.load(Ordering::Relaxed), 1);
        }
        // a host that caps replies and refuses extra connections still installs
        {
            let counts = install_through(
                provider::Rules {
                    size: 10 * WINDOW as usize + 777,
                    cap: 3 * 1024 * 1024,
                    parallel: 2,
                },
                6,
            );
            assert!(counts.refused.load(Ordering::Relaxed) > 0, "the host never refused");
        }
    }
}
