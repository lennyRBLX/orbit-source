use std::ffi::{CStr, c_char, c_int};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::fs;

#[derive(Default)]
struct Generations {
    renamed: u64,
    durable: u64,
}

impl Generations {
    fn write(
        &mut self,
        dir: RawFd,
        generation: u64,
        data: &[u8],
        before_replace: impl FnOnce(),
        sync_directory: impl FnOnce(RawFd) -> io::Result<()>,
    ) -> io::Result<()> {
        if generation <= self.durable {
            return Ok(());
        }
        if generation > self.renamed {
            before_replace();
            replace(dir, c"state.json", c"state.tmp", &[data])?;
            self.renamed = generation;
        }
        sync_directory(dir)?;
        self.durable = self.renamed;
        Ok(())
    }
}

static GENERATIONS: Mutex<Generations> = Mutex::new(Generations {
    renamed: 0,
    durable: 0,
});
static SLOW_TEST_STORAGE: AtomicBool = AtomicBool::new(false);

fn replace(dir: RawFd, target: &CStr, temp: &CStr, parts: &[&[u8]]) -> io::Result<()> {
    let (&last, prefix) = parts.split_last().ok_or(io::ErrorKind::InvalidInput)?;
    let file = fs::open_at(
        dir,
        temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW,
        0o600,
    )?;
    let mut file = File::from(file);
    for bytes in prefix {
        file.write_all(bytes)?;
    }
    fs::write_and_rename(dir, temp, target, file, last)
}

fn slow_storage() {
    if SLOW_TEST_STORAGE.load(Ordering::Relaxed)
        && let Ok(value) = std::env::var("ORBIT_TEST_STATE_SAVE_MS")
        && let Ok(ms) = value.parse()
        && (1..=10_000).contains(&ms)
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

#[unsafe(no_mangle)]
extern "C" fn state_file_enable_test_delay() {
    SLOW_TEST_STORAGE.store(true, Ordering::Relaxed);
}

// A contended lock simply falls back to the authoritative check in write().
pub(super) fn already_durable(generation: u64) -> bool {
    GENERATIONS
        .try_lock()
        .is_ok_and(|state| generation <= state.durable)
}

pub(super) fn write_generation(dir: RawFd, generation: u64, data: &[u8]) -> c_int {
    let mut generations = GENERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fs::status_code(generations.write(dir, generation, data, slow_storage, fs::sync))
}

pub(super) fn replace_and_sync(
    dir: RawFd,
    name: &CStr,
    temp: &CStr,
    data: &[u8],
) -> io::Result<()> {
    replace_parts_and_sync(dir, name, temp, &[data])
}

pub(super) fn replace_parts_and_sync(
    dir: RawFd,
    name: &CStr,
    temp: &CStr,
    parts: &[&[u8]],
) -> io::Result<()> {
    replace(dir, name, temp, parts)?;
    fs::sync(dir)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn state_file_replace(
    dir: RawFd,
    name: *const c_char,
    temporary: *const c_char,
    data: *const u8,
    size: usize,
) -> c_int {
    let data = if size == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, size) }
    };
    let (name, temp) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(temporary)) };
    fs::status_code(replace_and_sync(dir, name, temp, data))
}
