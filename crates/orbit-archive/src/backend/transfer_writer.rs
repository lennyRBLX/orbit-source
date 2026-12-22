use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::io;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::fs;

pub(super) const MAX_RANGES: usize = 64;
pub(super) const BUFFER_BYTES: usize = 8 * 1024 * 1024;
const WRITE_BYTES: usize = 256 * 1024;
const WAIT: Duration = Duration::from_millis(50);
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const WRITE_FAILED: &str = "Destination write failed. Partial file preserved.";
const FLUSH_FAILED: &str = "Downloaded bytes could not be flushed to disk.";

#[repr(C)]
#[derive(Default)]
pub(super) struct Stats {
    peak: u64,
    writes: u64,
    syncs: u64,
    wait_seconds: f64,
    write_seconds: f64,
    sync_seconds: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Driver {
    pub(super) context: *mut c_void,
    pub(super) cancelled: extern "C" fn(*mut c_void) -> bool,
    pub(super) connected: extern "C" fn(*mut c_void) -> bool,
    pub(super) progress: extern "C" fn(*mut c_void, i64, f64),
    pub(super) checkpoint: extern "C" fn(*mut c_void, *const i64, usize) -> c_int,
    pub(super) finished: extern "C" fn(*mut c_void, *const Stats),
}

// The transfer owns and pins the job until finish joins the worker. Its
// callbacks protect shared queue fields with the queue's native mutex and
// read stop flags atomically.
unsafe impl Send for Driver {}
unsafe impl Sync for Driver {}

#[derive(Default)]
struct Test {
    write_delay: Duration,
    sync_delay: Duration,
    fail_write: Option<u64>,
    fail_sync: Option<u64>,
    reject_gaps: bool,
}

impl Test {
    fn read(enabled: bool) -> Self {
        if !enabled {
            return Self::default();
        }
        let setting = |key| {
            std::env::var(key)
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
        };
        Self {
            write_delay: Duration::from_millis(setting("ORBIT_TEST_WRITER_WRITE_MS").unwrap_or(0)),
            sync_delay: Duration::from_millis(setting("ORBIT_TEST_WRITER_SYNC_MS").unwrap_or(0)),
            fail_write: setting("ORBIT_TEST_WRITER_FAIL_WRITE_AFTER"),
            fail_sync: setting("ORBIT_TEST_WRITER_FAIL_SYNC_AFTER"),
            reject_gaps: setting("ORBIT_TEST_WRITER_REJECT_GAPS") == Some(1),
        }
    }
}

// Each range owns a fixed byte budget, including the block currently on disk.
// Fill the tail in the curl callback and move full or drained blocks to the writer.
struct RangeQueue {
    blocks: VecDeque<Vec<u8>>,
    free: Vec<Vec<u8>>,
    available: usize,
}

impl RangeQueue {
    fn new(capacity: usize) -> io::Result<Self> {
        let count = capacity.div_ceil(WRITE_BYTES);
        let mut free = Vec::with_capacity(count);
        for i in 0..count {
            let size = capacity / count + usize::from(i < capacity % count);
            let mut block = Vec::new();
            block
                .try_reserve_exact(size)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            free.push(block);
        }
        Ok(Self {
            blocks: VecDeque::with_capacity(count),
            free,
            available: capacity,
        })
    }

    fn append(&mut self, mut bytes: &[u8]) {
        self.available -= bytes.len();
        while !bytes.is_empty() {
            if self.blocks.back().is_none_or(|b| b.len() == b.capacity()) {
                self.blocks
                    .push_back(self.free.pop().expect("reserved range capacity"));
            }
            let block = self.blocks.back_mut().unwrap();
            let n = bytes.len().min(block.capacity() - block.len());
            block.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
    }

    fn ready(&self, threshold: usize) -> bool {
        self.blocks
            .front()
            .is_some_and(|b| b.len() >= threshold || b.len() == b.capacity())
    }

    fn take(&mut self) -> Vec<u8> {
        let block = self.blocks.pop_front().unwrap();
        self.available -= block.capacity() - block.len();
        block
    }

    fn recycle(&mut self, mut block: Vec<u8>) {
        block.clear();
        self.available += block.capacity();
        self.free.push(block);
    }
}

struct Queue {
    ranges: Vec<RangeQueue>,
    draining: bool,
    buffered: usize,
    closing: bool,
    writing: bool,
    peak: usize,
    wait_seconds: f64,
}

struct Shared {
    driver: Driver,
    capacity: usize,
    queue: Mutex<Queue>,
    changed: Condvar,
    failed: AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, queue: MutexGuard<'a, Queue>) -> MutexGuard<'a, Queue> {
        self.changed
            .wait_timeout(queue, WAIT)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    fn stopped(&self) -> bool {
        self.failed.load(Ordering::Acquire) || (self.driver.cancelled)(self.driver.context)
    }
}

pub(super) struct TransferWriter {
    shared: Arc<Shared>,
    worker: JoinHandle<(Stats, Result<(), &'static str>)>,
}

fn retries(mut operation: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn now() -> f64 {
    let mut value: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) };
    value.tv_sec as f64 + value.tv_nsec as f64 / 1e9
}

struct Disk {
    fd: RawFd,
    started: f64,
    starts: Vec<i64>,
    written: Vec<i64>,
    initial: i64,
    total: i64,
    block: Vec<u8>,
    test: Test,
    stats: Stats,
}

impl Disk {
    fn checkpoint(&mut self, driver: Driver) -> Result<(), &'static str> {
        let start = Instant::now();
        self.stats.syncs += 1;
        if !self.test.sync_delay.is_zero() {
            thread::sleep(self.test.sync_delay);
        }
        let synced = !self
            .test
            .fail_sync
            .is_some_and(|limit| self.stats.syncs > limit)
            && retries(|| fs::sync(self.fd).map(|()| 0)).is_ok();
        self.stats.sync_seconds += start.elapsed().as_secs_f64();
        if !synced {
            return Err(FLUSH_FAILED);
        }
        if (driver.checkpoint)(driver.context, self.written.as_ptr(), self.written.len()) != 0 {
            return Err("Queue state could not be saved.");
        }
        Ok(())
    }

    fn write(&mut self, index: usize, driver: Driver) -> Result<(), &'static str> {
        let begin = Instant::now();
        let mut sent = 0;
        while sent < self.block.len() {
            let offset = self.starts[index]
                .checked_add(self.written[index])
                .filter(|offset| *offset >= 0)
                .ok_or(WRITE_FAILED)?;
            let result = retries(|| {
                self.stats.writes += 1;
                if !self.test.write_delay.is_zero() {
                    thread::sleep(self.test.write_delay);
                }
                if self
                    .test
                    .fail_write
                    .is_some_and(|limit| (self.total - self.initial) as u64 >= limit)
                    || (self.test.reject_gaps
                        && fs::metadata(self.fd, None).is_ok_and(|info| offset > info.size))
                {
                    return Err(io::Error::other("injected transfer write failure"));
                }
                let tail = &self.block[sent..];
                let count =
                    unsafe { libc::pwrite(self.fd, tail.as_ptr().cast(), tail.len(), offset) };
                if count < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(count as usize)
                }
            });
            let Ok(count) = result else {
                self.stats.write_seconds += begin.elapsed().as_secs_f64();
                return Err(WRITE_FAILED);
            };
            if count == 0 {
                self.stats.write_seconds += begin.elapsed().as_secs_f64();
                return Err(WRITE_FAILED);
            }
            sent += count;
            self.written[index] += count as i64;
            self.total += count as i64;
        }
        self.stats.write_seconds += begin.elapsed().as_secs_f64();
        let elapsed = now() - self.started;
        let speed = if elapsed > 0.0 {
            (self.total - self.initial) as f64 / elapsed
        } else {
            0.0
        };
        (driver.progress)(driver.context, self.total, speed);
        Ok(())
    }
}

fn ready_range(queue: &Queue, next: usize, threshold: usize) -> Option<usize> {
    let mut indices = (0..queue.ranges.len()).map(|index| (index + next) % queue.ranges.len());
    indices
        .clone()
        .find(|&index| queue.ranges[index].ready(threshold))
        .or_else(|| indices.find(|&index| !queue.ranges[index].blocks.is_empty()))
}

fn write_loop(disk: &mut Disk, shared: &Shared) -> Result<(), &'static str> {
    let mut next = 0;
    let mut dirty = false;
    let mut checkpoint = Instant::now();
    let mut last_storage = None;
    let threshold = (shared.capacity / 2).min(WRITE_BYTES);
    loop {
        let mut queue = shared.queue();
        while queue.buffered == 0
            && !queue.closing
            && (!dirty || checkpoint.elapsed() < CHECKPOINT_INTERVAL)
        {
            queue = shared.wait(queue);
        }
        let coalesce = Instant::now();
        let mut index = ready_range(&queue, next, threshold);
        while index.is_some_and(|index| !queue.ranges[index].ready(threshold))
            && !queue.draining
            && !queue.closing
            && coalesce.elapsed() < WAIT
        {
            queue = shared.wait(queue);
            index = ready_range(&queue, next, threshold);
        }
        if let Some(index) = index {
            disk.block = queue.ranges[index].take();
            queue.buffered -= disk.block.len();
            queue.writing = true;
            drop(queue);

            if last_storage.is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(1)) {
                last_storage = Some(Instant::now());
                if !(shared.driver.connected)(shared.driver.context) {
                    return Err("Destination drive disconnected. Reconnect the original drive.");
                }
            }
            disk.write(index, shared.driver)?;
            dirty = true;
            next = (index + 1) % disk.written.len();
            let mut queue = shared.queue();
            queue.ranges[index].recycle(std::mem::take(&mut disk.block));
            queue.writing = false;
            drop(queue);
            shared.changed.notify_all();
        } else if queue.closing {
            break;
        } else {
            drop(queue);
        }
        if dirty && checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
            disk.checkpoint(shared.driver)?;
            checkpoint = Instant::now();
            dirty = false;
        }
    }
    disk.checkpoint(shared.driver)
}

pub(super) fn start_job(
    driver: Driver,
    fd: RawFd,
    started: f64,
    starts: &[i64],
    written: &[i64],
    test: bool,
) -> io::Result<TransferWriter> {
    let count = starts.len();
    if count == 0 || count > MAX_RANGES || count != written.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let capacity = BUFFER_BYTES / count;
    let mut ranges = Vec::with_capacity(count);
    for _ in 0..count {
        ranges.push(RangeQueue::new(capacity)?);
    }
    let initial = written.iter().sum();
    let mut disk = Disk {
        fd,
        started,
        starts: starts.to_vec(),
        written: written.to_vec(),
        initial,
        total: initial,
        block: Vec::new(),
        test: Test::read(test),
        stats: Stats::default(),
    };
    let shared = Arc::new(Shared {
        driver,
        capacity,
        queue: Mutex::new(Queue {
            ranges,
            draining: false,
            buffered: 0,
            closing: false,
            writing: false,
            peak: 0,
            wait_seconds: 0.0,
        }),
        changed: Condvar::new(),
        failed: AtomicBool::new(false),
    });
    let worker_state = Arc::clone(&shared);
    let worker = thread::Builder::new()
        .name("transfer writer".into())
        .stack_size(1024 * 1024)
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_loop(&mut disk, &worker_state)
            }))
            .unwrap_or(Err(WRITE_FAILED));
            if result.is_err() {
                // Publish failure under the same mutex producers use to wait.
                let _guard = worker_state.queue();
                worker_state.failed.store(true, Ordering::Release);
                worker_state.changed.notify_all();
            }
            (disk.stats, result)
        })?;
    Ok(TransferWriter { shared, worker })
}

unsafe fn message(error: *mut c_char, capacity: usize, text: &str) {
    if capacity != 0 && !error.is_null() {
        let count = text.len().min(capacity - 1);
        unsafe {
            ptr::copy_nonoverlapping(text.as_ptr(), error.cast(), count);
            *error.add(count) = 0;
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn transfer_writer_failed(writer: *const TransferWriter) -> bool {
    unsafe { writer.as_ref() }.is_some_and(|writer| writer.shared.failed.load(Ordering::Acquire))
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn transfer_writer_enqueue(
    writer: *mut TransferWriter,
    range: u32,
    input: *const u8,
    size: usize,
) -> c_int {
    let Some(writer) = (unsafe { writer.as_ref() }) else {
        return -1;
    };
    let range = range as usize;
    let shared = &writer.shared;
    let mut queue = shared.queue();
    if range >= queue.ranges.len() || size > shared.capacity {
        return -1;
    }
    let waited = Instant::now();
    if queue.ranges[range].available < size {
        while queue.ranges[range].available < size && !queue.closing && !shared.stopped() {
            queue = shared.wait(queue);
        }
        queue.wait_seconds += waited.elapsed().as_secs_f64();
    }
    if queue.closing || shared.stopped() {
        return -1;
    }
    if size != 0 {
        queue.ranges[range].append(unsafe { std::slice::from_raw_parts(input, size) });
        queue.buffered += size;
        queue.peak = queue.peak.max(queue.buffered);
        shared.changed.notify_all();
    }
    0
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn transfer_writer_drain(writer: *mut TransferWriter) -> c_int {
    let shared = &unsafe { &*writer }.shared;
    let mut queue = shared.queue();
    queue.draining = true;
    shared.changed.notify_all();
    while (queue.buffered != 0 || queue.writing) && !shared.stopped() {
        queue = shared.wait(queue);
    }
    queue.draining = false;
    if shared.stopped() { -1 } else { 0 }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn transfer_writer_finish(
    writer: *mut TransferWriter,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let TransferWriter { shared, worker } = *unsafe { Box::from_raw(writer) };
    shared.queue().closing = true;
    shared.changed.notify_all();
    let (mut stats, result) = worker
        .join()
        .unwrap_or((Stats::default(), Err(WRITE_FAILED)));
    let queue = shared.queue();
    stats.peak = queue.peak as u64;
    stats.wait_seconds = queue.wait_seconds;
    drop(queue);
    (shared.driver.finished)(shared.driver.context, &stats);
    if let Err(reason) = result {
        unsafe { message(error, capacity, reason) };
        -1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    use super::*;

    #[derive(Default)]
    struct Fixture {
        saved: Mutex<Vec<i64>>,
    }

    extern "C" fn running(_: *mut c_void) -> bool {
        false
    }
    extern "C" fn connected(_: *mut c_void) -> bool {
        true
    }
    extern "C" fn progress(_: *mut c_void, _: i64, _: f64) {}
    extern "C" fn finish(_: *mut c_void, _: *const Stats) {}
    extern "C" fn persist(context: *mut c_void, cursors: *const i64, count: usize) -> c_int {
        let fixture = unsafe { &*context.cast::<Fixture>() };
        *fixture.saved.lock().unwrap() =
            unsafe { std::slice::from_raw_parts(cursors, count) }.to_vec();
        0
    }

    fn writer(fixture: &Fixture, file: &File) -> *mut TransferWriter {
        let starts = [0, 8];
        let cursors = [0, 0];
        Box::into_raw(Box::new(
            start_job(
                Driver {
                    context: ptr::from_ref(fixture).cast_mut().cast(),
                    cancelled: running,
                    connected,
                    progress,
                    checkpoint: persist,
                    finished: finish,
                },
                file.as_raw_fd(),
                now(),
                &starts,
                &cursors,
                false,
            )
            .unwrap(),
        ))
    }

    #[test]
    fn checkpoints_only_data_that_reached_the_disk() {
        // flushes range data before saving final cursors
        {
            let fixture = Fixture::default();
            let file = tempfile::tempfile().unwrap();
            let writer = writer(&fixture, &file);
            assert_eq!(
                unsafe { transfer_writer_enqueue(writer, 1, b"second".as_ptr(), 6) },
                0
            );
            assert_eq!(
                unsafe { transfer_writer_enqueue(writer, 0, b"first".as_ptr(), 5) },
                0
            );
            assert_eq!(
                unsafe { transfer_writer_finish(writer, ptr::null_mut(), 0) },
                0
            );
            assert_eq!(*fixture.saved.lock().unwrap(), [5, 6]);
            let mut data = [0; 14];
            file.read_exact_at(&mut data, 0).unwrap();
            assert_eq!(&data, b"first\0\0\0second");
        }
        // Split a callback across blocks, drain the tail, then reuse the full quota.
        {
            let fixture = Fixture::default();
            let file = tempfile::tempfile().unwrap();
            let writer = writer(&fixture, &file);
            let payload = vec![0x6d; BUFFER_BYTES / 2 + 1];
            let enqueue = |n| unsafe { transfer_writer_enqueue(writer, 0, payload.as_ptr(), n) };
            assert_eq!(enqueue(payload.len()), -1);
            assert_eq!(enqueue(17), 0);
            assert_eq!(enqueue(WRITE_BYTES + 3), 0);
            assert_eq!(unsafe { transfer_writer_drain(writer) }, 0);
            assert_eq!(enqueue(payload.len() - 1), 0);
            assert_eq!(
                unsafe { transfer_writer_finish(writer, ptr::null_mut(), 0) },
                0
            );
            let n = WRITE_BYTES + 20 + BUFFER_BYTES / 2;
            let mut data = vec![0; n];
            file.read_exact_at(&mut data, 0).unwrap();
            assert!(data.iter().all(|&byte| byte == 0x6d));
            assert_eq!(*fixture.saved.lock().unwrap(), [n as i64, 0]);
        }
        // failed write does not checkpoint buffered data
        {
            let fixture = Fixture::default();
            let file = tempfile::NamedTempFile::new().unwrap();
            let read_only = File::open(file.path()).unwrap();
            let writer = writer(&fixture, &read_only);
            assert_eq!(
                unsafe { transfer_writer_enqueue(writer, 0, b"bytes".as_ptr(), 5) },
                0
            );
            let mut error = [0; 80];
            assert_eq!(
                unsafe { transfer_writer_finish(writer, error.as_mut_ptr(), error.len()) },
                -1
            );
            assert!(fixture.saved.lock().unwrap().is_empty());
            let error = unsafe { std::ffi::CStr::from_ptr(error.as_ptr()) };
            assert_eq!(error.to_str().unwrap(), WRITE_FAILED);
        }
    }
}
