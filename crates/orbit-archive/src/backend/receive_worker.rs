use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::marker::PhantomData;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    json::{self, Json},
    receive_state::{
        commit_work_locked,
        io::{ChunkCost, Disk, FolderPin},
    },
    release::text,
    text::lower_hex,
};

pub(super) const MAX_CHUNK_BYTES: usize = 8 * 1024 * 1024;
pub(super) const WINDOW: usize = 4;
const CHECKPOINT: Duration = Duration::from_millis(250);
const STACK: usize = 1024 * 1024;
const SAVE_ERROR: &CStr = /* i18n */
    c"Could not persist transfer progress. Stop and check console storage.";
const VERIFY_ERROR: &CStr = /* i18n */
    c"Could not save verification progress. The partial file was retained.";
const UNAVAILABLE: &CStr = /* i18n */ c"Receiver unavailable.";
const CHUNK_METADATA: &CStr = /* i18n */ c"Invalid chunk metadata.";
const DISK_BUSY: &CStr = /* i18n */ c"Wait for the current disk operation.";
const OWNER_ERROR: &CStr = /* i18n */ c"This is not your active transfer.";
const PARTIAL_ERROR: &CStr = /* i18n */
    c"Verify the saved PS5 partial before continuing this transfer.";
const OFFSET_ERROR: &CStr = /* i18n */
    c"Read the accepted and durable offsets before sending another chunk.";
const BUFFER_FULL: &CStr = /* i18n */
    c"The receiver buffer is full. Wait for durable progress.";

pub(super) struct PipelineView {
    pub(super) started: bool,
    pub(super) stopping: bool,
    pub(super) working: bool,
    pub(super) buffered: usize,
    pub(super) accepted: i64,
}

#[repr(C)]
struct WorkInfo {
    id: [c_char; 33],
    offset: i64,
    size: i64,
    failed: bool,
    terminal: bool,
    recovery_proof: bool,
}

unsafe extern "C" {
    fn orbit_receive_lock();
    fn orbit_receive_unlock();
    fn orbit_receive_wait_locked(milliseconds: u32) -> bool;
    fn orbit_receive_wake_locked();
    fn orbit_receive_clone_locked() -> *mut c_void;
    fn orbit_receive_work_info(work: *const c_void) -> WorkInfo;
    fn orbit_receive_matches_locked(id: *const c_char, owner: *const c_char) -> bool;
    fn orbit_receive_chunk_started_locked();
    fn orbit_receive_work_save(work: *const c_void) -> bool;
    fn orbit_receive_work_fallback(work: *mut c_void, offset: i64, proof: bool);
    fn orbit_receive_work_clear_proof(work: *mut c_void);
    fn orbit_receive_work_fail(work: *mut c_void, message: *const c_char);
    fn orbit_backend_test_mode() -> bool;
}

pub(super) struct NativeLock(PhantomData<*mut ()>);

impl NativeLock {
    pub(super) fn acquire() -> Self {
        unsafe { orbit_receive_lock() };
        Self(PhantomData)
    }

    fn wait(&mut self, duration: Duration) -> bool {
        let ms = duration.as_millis().max(1).min(u128::from(u32::MAX)) as u32;
        unsafe { orbit_receive_wait_locked(ms) }
    }
}

impl Drop for NativeLock {
    fn drop(&mut self) {
        unsafe { orbit_receive_unlock() };
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Chunk,
    Begin,
    Resume,
    Finish,
    CheckComplete,
    Cancel,
    Abandon,
}

#[derive(Clone, Copy)]
struct Command {
    action: Action,
    proof: [u8; 65],
}

struct Chunk {
    bytes: NonNull<u8>,
    length: usize,
    hash: [u8; 65],
}

// The HTTP thread transfers its malloc allocation before the disk worker can read it.
unsafe impl Send for Chunk {}

impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe { libc::free(self.bytes.as_ptr().cast()) };
    }
}

#[derive(Default)]
struct Timing {
    id: [u8; 32],
    wait: f64,
    hash: f64,
    write: f64,
    sync: f64,
    journal: f64,
    checkpoints: u32,
}

struct Pipeline {
    started: bool,
    stopping: bool,
    next: Option<Command>,
    pending: VecDeque<Chunk>,
    writing: bool,
    accepted: i64,
    timing: Timing,
    checkpoint_count: u32,
}

// Coordination with the native transfer state always takes NativeLock first.
// Only the lifecycle handle uses its own mutex across a thread join.
static PIPELINE: Mutex<Pipeline> = Mutex::new(Pipeline {
    started: false,
    stopping: false,
    next: None,
    pending: VecDeque::new(),
    writing: false,
    accepted: 0,
    timing: Timing {
        id: [0; 32],
        wait: 0.0,
        hash: 0.0,
        write: 0.0,
        sync: 0.0,
        journal: 0.0,
        checkpoints: 0,
    },
    checkpoint_count: 0,
});
static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn pipeline() -> MutexGuard<'static, Pipeline> {
    PIPELINE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pipeline {
    fn buffered(&self) -> usize {
        self.pending.len() + usize::from(self.writing)
    }

    fn view(&self) -> PipelineView {
        PipelineView {
            started: self.started,
            stopping: self.stopping,
            working: self.next.is_some(),
            buffered: self.buffered(),
            accepted: self.accepted,
        }
    }
}

pub(super) fn view() -> PipelineView {
    pipeline().view()
}

pub(super) fn set_accepted(offset: i64) {
    pipeline().accepted = offset;
}

fn fixed(value: &CStr) -> [u8; 65] {
    let mut fixed = [0; 65];
    let bytes = value.to_bytes();
    let len = bytes.len().min(fixed.len() - 1);
    fixed[..len].copy_from_slice(&bytes[..len]);
    fixed
}

pub(super) fn schedule(action: Action, proof: &CStr) {
    pipeline().next = Some(Command {
        action,
        proof: fixed(proof),
    });
    unsafe { orbit_receive_wake_locked() };
}

pub(super) fn add_stats(output: *mut Json, current_id: &CStr) {
    let state = pipeline();
    if current_id.to_bytes() != state.timing.id {
        return;
    }
    let stats = unsafe { json::cJSON_AddObjectToObject(output, c"stats".as_ptr()) };
    for (key, number) in [
        (c"waitSeconds", state.timing.wait),
        (c"hashSeconds", state.timing.hash),
        (c"writeSeconds", state.timing.write),
        (c"syncSeconds", state.timing.sync),
        (c"journalSeconds", state.timing.journal),
        (c"checkpoints", f64::from(state.timing.checkpoints)),
    ] {
        unsafe { json::cJSON_AddNumberToObject(stats, key.as_ptr(), number) };
    }
}

pub(super) fn checkpoint_count() -> u32 {
    pipeline().checkpoint_count
}

pub(super) fn test_enabled() -> bool {
    unsafe { orbit_backend_test_mode() }
}

pub(super) fn test_ms(name: &str, max: u64) -> Option<u64> {
    if !test_enabled() {
        return None;
    }
    std::env::var(name)
        .ok()?
        .parse()
        .ok()
        .filter(|ms| (1..=max).contains(ms))
}

fn delay(name: &str) {
    if let Some(ms) = test_ms(name, 2_000) {
        thread::sleep(Duration::from_millis(ms));
    }
}

struct Work(NonNull<c_void>);

impl Work {
    fn clone_current() -> Option<Self> {
        NonNull::new(unsafe { orbit_receive_clone_locked() }).map(Self)
    }

    fn info(&self) -> WorkInfo {
        unsafe { orbit_receive_work_info(self.0.as_ptr()) }
    }

    fn save(&self) -> bool {
        unsafe { orbit_receive_work_save(self.0.as_ptr()) }
    }

    fn fail(&mut self, message: &CStr) {
        unsafe { orbit_receive_work_fail(self.0.as_ptr(), message.as_ptr()) };
    }

    fn run(
        &mut self,
        disk: &mut Disk,
        folder: &FolderPin,
        command: Command,
        chunk: Option<&Chunk>,
    ) -> ChunkCost {
        let (bytes, proof) = chunk.map_or((&[][..], &command.proof), |chunk| {
            // The malloc allocation belongs to this chunk until its Drop.
            let bytes = unsafe { std::slice::from_raw_parts(chunk.bytes.as_ptr(), chunk.length) };
            (bytes, &chunk.hash)
        });
        let proof = CStr::from_bytes_until_nul(proof).expect("receiver SHA-256 has a terminator");
        // Work owns this native clone for the duration of the action.
        unsafe { disk.run(self.0.as_ptr(), folder, command.action, bytes, proof) }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr()) };
    }
}

fn wait_for_command(lock: &mut NativeLock) -> Option<Command> {
    let abandon_ms = test_ms("ORBIT_TEST_RECEIVE_ABANDON_MS", 600_000).unwrap_or(600_000);
    let interval = Duration::from_millis(if abandon_ms < 60_000 { 100 } else { 30_000 });
    loop {
        let state = pipeline();
        if let Some(next) = state.next {
            return Some(next);
        }
        if state.stopping {
            return None;
        }
        drop(state);
        if lock.wait(interval) {
            super::receive_state::try_abandon(abandon_ms);
        }
    }
}

fn batch(
    mut lock: NativeLock,
    work: &mut Work,
    disk: &mut Disk,
    folder: &FolderPin,
    command: Command,
    before: &WorkInfo,
    idle: f64,
) {
    let deadline = Instant::now() + CHECKPOINT;
    let id = text(&before.id).to_bytes();
    {
        let mut state = pipeline();
        if state.timing.id == id {
            state.timing.wait += idle;
        } else if let Ok(id) = id.try_into() {
            state.timing = Timing {
                id,
                ..Timing::default()
            };
        }
    }

    loop {
        let waiting = Instant::now();
        loop {
            let state = pipeline();
            if !state.pending.is_empty() || state.stopping || Instant::now() >= deadline {
                break;
            }
            drop(state);
            lock.wait(deadline.saturating_duration_since(Instant::now()));
        }
        let mut state = pipeline();
        state.timing.wait += waiting.elapsed().as_secs_f64();
        let Some(chunk) = state.pending.pop_front() else {
            break;
        };
        state.writing = true;
        drop(state);
        drop(lock);
        delay("ORBIT_TEST_RECEIVE_DELAY_MS");
        let cost = work.run(disk, folder, command, Some(&chunk));
        drop(chunk);
        lock = NativeLock::acquire();
        let mut state = pipeline();
        state.writing = false;
        state.timing.hash += cost.hash;
        state.timing.write += cost.write;
        let progress = work.info();
        if progress.failed
            || progress.offset == progress.size
            || state.stopping
            || progress.offset - before.offset >= (MAX_CHUNK_BYTES * WINDOW) as i64
            || Instant::now() >= deadline
        {
            break;
        }
    }
    drop(lock);
    if work.info().offset > before.offset {
        delay("ORBIT_TEST_CHECKPOINT_DELAY_MS");
    }
    let syncing = Instant::now();
    if work.info().offset > before.offset && disk.sync().is_err() {
        unsafe {
            orbit_receive_work_fallback(work.0.as_ptr(), before.offset, before.recovery_proof)
        };
        work.fail(SAVE_ERROR);
    }
    let synced = syncing.elapsed().as_secs_f64();
    let _lock = NativeLock::acquire();
    let mut state = pipeline();
    state.timing.sync += synced;
    if work.info().offset > before.offset {
        state.timing.checkpoints = state.timing.checkpoints.saturating_add(1);
    }
    state.checkpoint_count = state.checkpoint_count.saturating_add(1);
}

fn worker() {
    let mut disk = Disk::default();
    loop {
        let mut lock = NativeLock::acquire();
        let idle = Instant::now();
        let Some(command) = wait_for_command(&mut lock) else {
            break;
        };
        let Some(mut work) = Work::clone_current() else {
            // The native state remains valid. Drop queued buffers and retry from its durable offset.
            let failed = unsafe { orbit_receive_work_info(ptr::null()) };
            unsafe { orbit_receive_work_fail(ptr::null_mut(), SAVE_ERROR.as_ptr()) };
            let mut state = pipeline();
            state.pending.clear();
            state.next = None;
            state.accepted = failed.offset;
            continue;
        };
        let folder = FolderPin::current_locked();
        let before = work.info();
        let chunking = matches!(command.action, Action::Chunk);
        if chunking {
            batch(
                lock,
                &mut work,
                &mut disk,
                &folder,
                command,
                &before,
                idle.elapsed().as_secs_f64(),
            );
        } else {
            drop(lock);
            if matches!(command.action, Action::Finish) && !work.save() {
                work.fail(VERIFY_ERROR);
            } else {
                work.run(&mut disk, &folder, command, None);
            }
        }
        if matches!(command.action, Action::Resume | Action::CheckComplete) && !work.info().failed {
            unsafe { orbit_receive_work_clear_proof(work.0.as_ptr()) };
        }
        let journal = Instant::now();
        if !work.save() {
            unsafe {
                orbit_receive_work_fallback(work.0.as_ptr(), before.offset, before.recovery_proof)
            };
            work.fail(SAVE_ERROR);
        }
        let journal = journal.elapsed().as_secs_f64();
        let saved = work.info();
        if saved.failed || saved.terminal {
            disk.close();
        }
        let _lock = NativeLock::acquire();
        if chunking {
            pipeline().timing.journal += journal;
        }
        let queued = !pipeline().pending.is_empty();
        let failed = unsafe { commit_work_locked(work.0.as_ptr(), queued) };
        let mut state = pipeline();
        if failed {
            state.pending.clear();
        }
        if state.pending.is_empty() {
            state.next = None;
            state.accepted = saved.offset;
        }
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_receive_start_worker() -> c_int {
    let mut thread = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if thread.is_some() {
        return 0;
    }
    let _lock = NativeLock::acquire();
    pipeline().stopping = false;
    match thread::Builder::new().stack_size(STACK).spawn(worker) {
        Ok(handle) => {
            *thread = Some(handle);
            pipeline().started = true;
            0
        }
        Err(error) => error.raw_os_error().unwrap_or(libc::EAGAIN),
    }
}

#[unsafe(no_mangle)]
extern "C" fn receive_stop() {
    let mut thread = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(handle) = thread.take() else { return };
    {
        let _lock = NativeLock::acquire();
        pipeline().stopping = true;
        unsafe { orbit_receive_wake_locked() };
    }
    let _ = handle.join();
    let _lock = NativeLock::acquire();
    pipeline().started = false;
}

#[unsafe(no_mangle)]
extern "C" fn receive_available() -> bool {
    let _lock = NativeLock::acquire();
    let state = pipeline();
    state.started && !state.stopping
}

fn offset(value: &CStr) -> Option<i64> {
    if value.is_empty() {
        return None;
    }
    let mut end = ptr::null_mut();
    errno::set_errno(errno::Errno(0));
    let parsed = unsafe { libc::strtoll(value.as_ptr(), &mut end, 10) };
    (parsed >= 0 && errno::errno().0 == 0 && unsafe { *end == 0 }).then_some(parsed)
}

/// Accepts a submitted HTTP body only after both paired identity and the pipeline agree.
pub(super) unsafe fn submit(
    id: *const c_char,
    cursor: *const c_char,
    hash: *const c_char,
    data: *mut *mut u8,
    len: usize,
    owner: &CStr,
) -> Result<(), (c_int, &'static CStr)> {
    let _lock = NativeLock::acquire();
    let mut state = pipeline();
    if !state.started || state.stopping {
        return Err((503, UNAVAILABLE));
    }
    if id.is_null() || cursor.is_null() || hash.is_null() || !(1..=MAX_CHUNK_BYTES).contains(&len) {
        return Err((400, CHUNK_METADATA));
    }
    let (id, cursor, hash) = unsafe {
        (
            CStr::from_ptr(id),
            CStr::from_ptr(cursor),
            CStr::from_ptr(hash),
        )
    };
    let at = offset(cursor)
        .filter(|_| lower_hex(id.to_bytes(), 32) && lower_hex(hash.to_bytes(), 64))
        .ok_or((400, CHUNK_METADATA))?;
    if state
        .next
        .is_some_and(|next| !matches!(next.action, Action::Chunk))
    {
        return Err((409, DISK_BUSY));
    }
    if !unsafe { orbit_receive_matches_locked(id.as_ptr(), owner.as_ptr()) } {
        return Err((409, OWNER_ERROR));
    }
    let current = unsafe { orbit_receive_work_info(ptr::null()) };
    if current.recovery_proof {
        return Err((409, PARTIAL_ERROR));
    }
    if at != state.accepted || len as i64 > current.size - state.accepted {
        return Err((409, OFFSET_ERROR));
    }
    if state.buffered() >= WINDOW {
        return Err((429, BUFFER_FULL));
    }
    let bytes = NonNull::new(unsafe { *data }).ok_or((400, CHUNK_METADATA))?;
    state.pending.push_back(Chunk {
        bytes,
        length: len,
        hash: fixed(hash),
    });
    unsafe { data.write(ptr::null_mut()) };
    state.accepted += len as i64;
    state.next = Some(Command {
        action: Action::Chunk,
        proof: [0; 65],
    });
    unsafe { orbit_receive_chunk_started_locked() };
    Ok(())
}
