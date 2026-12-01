use std::ffi::{CStr, c_char, c_int};
use std::fs::File;
use std::io;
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
            replace(dir, c"state.json", c"state.tmp", data)?;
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

fn replace(dir: RawFd, target: &CStr, temp: &CStr, data: &[u8]) -> io::Result<()> {
    let file = fs::open_at(
        dir,
        temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW,
        0o600,
    )?;
    fs::write_and_rename(dir, temp, target, File::from(file), data)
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
    replace(dir, name, temp, data)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn snapshot_retries_preserve_publication_order_and_durability() {
        let root = tempfile::tempdir().unwrap();
        let directory = File::open(root.path()).unwrap();
        let fd = directory.as_raw_fd();
        let target = root.path().join("state.json");
        let staging = root.path().join("state.tmp");
        let mut generations = Generations::default();

        std::fs::create_dir(&target).unwrap();
        assert!(
            generations
                .write(
                    fd,
                    1,
                    b"initial",
                    || {},
                    |_| panic!("rename failed before directory sync"),
                )
                .is_err()
        );
        assert_eq!(generations.renamed, 0);
        assert_eq!(generations.durable, 0);
        assert_eq!(std::fs::read(&staging).unwrap(), b"initial");

        std::fs::remove_dir(&target).unwrap();
        generations.write(fd, 1, b"retry", || {}, fs::sync).unwrap();
        assert_eq!(generations.durable, 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"retry");
        assert!(!staging.exists());

        let error = generations
            .write(
                fd,
                3,
                b"new",
                || {},
                |_| Err(io::Error::from_raw_os_error(libc::EIO)),
            )
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert_eq!(generations.renamed, 3);
        assert_eq!(generations.durable, 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"new");

        generations
            .write(fd, 2, b"old", || panic!("stale write"), fs::sync)
            .unwrap();
        assert_eq!(generations.durable, 3);

        generations
            .write(
                fd,
                2,
                b"old",
                || panic!("stale write"),
                |_| panic!("durable generation needs no sync"),
            )
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!staging.exists());
    }
}
