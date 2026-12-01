use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::RawFd;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::{image_format::ImageFormat, pspkg::fixture_origin_allowed};

use super::{
    extract::{
        Extraction, copy_text, extract_archive, extract_try_lock, extract_unlock, inspect_archive,
    },
    firmware, fs,
    release::{Release, text},
    state_lock::OrbitLock,
};

type Job = c_void;

#[repr(C)]
struct JobArchive {
    release: *const Release,
    filename: *const c_char,
    id: *const c_char,
    password: *const c_char,
    pause: *const AtomicBool,
    cancel: *const AtomicBool,
    stop: *const AtomicBool,
}

unsafe extern "C" {
    fn orbit_transfer_extraction_job(job: *const Job) -> JobArchive;
    fn orbit_transfer_extraction_wait_locked(job: *mut Job) -> bool;
    fn orbit_transfer_extraction_sample_locked(
        job: *mut Job,
        written: i64,
        update_speed: bool,
        speed: f64,
    );
    fn orbit_transfer_inspected_locked(job: *mut Job, size: i64, format: *const c_char);
    fn orbit_transfer_extraction_failed_locked(job: *mut Job, password: bool);
    fn orbit_transfer_extraction_published_locked(
        job: *mut Job,
        output: *const c_char,
        firmware: u32,
        backport: bool,
        kept: bool,
    );
    fn orbit_transfer_set_status_locked(job: *mut Job, status: *const c_char, error: *const c_char);
    fn job_unpack_fits_locked(job: *const Job, free: u64, bytes: u64) -> bool;
    fn state_save_locked() -> c_int;
    fn diagnostics_event_locked(
        stage: *const c_char,
        job: *const Job,
        status: libc::c_long,
        result: c_int,
    );
}

struct Progress {
    job: *mut Job,
    started: Option<Instant>,
    sampled: i64,
}

impl Progress {
    fn update(&mut self, written: i64) {
        let now = Instant::now();
        let mut speed = None;
        if written < self.sampled {
            self.sampled = 0;
            self.started = Some(now);
            speed = Some(0.0);
        } else if let Some(started) = self.started {
            let elapsed = now.duration_since(started).as_secs_f64();
            if elapsed >= 0.5 {
                speed = Some((written - self.sampled) as f64 / elapsed);
                self.sampled = written;
                self.started = Some(now);
            }
        }
        let _lock = OrbitLock::acquire();
        unsafe {
            orbit_transfer_extraction_sample_locked(
                self.job,
                written,
                speed.is_some(),
                speed.unwrap_or(0.0),
            )
        };
    }
}

extern "C" fn progress(context: *mut c_void, written: i64) {
    let progress = unsafe { &mut *context.cast::<Progress>() };
    progress.update(written);
    if fixture_origin_allowed()
        && let Ok(delay) = std::env::var("ORBIT_TEST_EXTRACT_DELAY_MS")
        && let Ok(delay) = delay.parse::<u64>()
    {
        std::thread::sleep(Duration::from_millis(delay));
    }
}

struct ExtractionSlot;

impl ExtractionSlot {
    fn acquire(request: &Extraction) -> Option<Self> {
        loop {
            if extract_try_lock() {
                return Some(Self);
            }
            if request.stopped() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ExtractionSlot {
    fn drop(&mut self) {
        extract_unlock();
    }
}

#[derive(Clone, Copy)]
struct Buffer {
    out: *mut c_char,
    cap: usize,
}

impl Buffer {
    fn write(self, value: &[u8]) {
        unsafe { copy_text(self.out, self.cap, value) };
    }
}

fn unpack_room(job: *const Job, dir: RawFd, size: i64, error: Buffer) -> c_int {
    let available = if fixture_origin_allowed() {
        std::env::var("ORBIT_TEST_EXTRACT_FREE_BYTES")
            .ok()
            .and_then(|bytes| bytes.parse().ok())
    } else {
        None
    }
    .unwrap_or_else(|| fs::available(dir).unwrap_or(0));
    let _lock = OrbitLock::acquire();
    if unsafe { job_unpack_fits_locked(job, available, size.max(0) as u64) } {
        0
    } else {
        error.write(b"Not enough free space to unpack this download. Free up space on its drive, then select Resume. The downloaded archive was kept.");
        3
    }
}

fn matches_catalog(format: &CStr, expected: &CStr, inspected: i64, listed: i64) -> bool {
    let expected = if expected == c"FPKG" {
        c"PKG"
    } else {
        expected
    };
    let folder = expected == c"Game folder"
        && (format == c"PKG" || ImageFormat::from_name(format.to_bytes()).is_some());
    (folder || format == expected) && (listed <= 0 || listed == inspected)
}

fn inspect(job: *mut Job, release: &Release, extraction: &mut Extraction, error: Buffer) -> c_int {
    let source = text(&release.source);
    let remote = source == c"remote";
    if !release.archive_unverified && !remote && source != c"direct-url" {
        return if release.extracted_size > 0 {
            unpack_room(job, extraction.dir, release.extracted_size, error)
        } else {
            0
        };
    }
    let mut size = 0;
    let mut format = [0; 12];
    let rc = unsafe {
        inspect_archive(
            extraction,
            &mut size,
            format.as_mut_ptr(),
            error.out,
            error.cap,
        )
    };
    if rc != 0 {
        return rc;
    }
    let format = text(&format);
    if remote && !matches_catalog(format, text(&release.format), size, extraction.expected) {
        error.write(b"Archive contents do not match the community catalogue.");
        return -1;
    }
    {
        let _lock = OrbitLock::acquire();
        unsafe {
            orbit_transfer_inspected_locked(job, size, format.as_ptr());
            state_save_locked();
        }
    }
    let rc = unpack_room(job, extraction.dir, size, error);
    if rc == 0 {
        extraction.expected = size;
        let _lock = OrbitLock::acquire();
        unsafe {
            orbit_transfer_set_status_locked(job, c"extracting".as_ptr(), std::ptr::null());
            state_save_locked();
        }
    }
    rc
}

fn folder_name(filename: &CStr) -> CString {
    let name = &filename.to_bytes()[..filename.count_bytes().min(159)];
    let end = name
        .iter()
        .rposition(|&byte| byte == b'.')
        .filter(|&dot| dot != 0)
        .unwrap_or(name.len());
    CString::new(&name[..end]).unwrap()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_extract_job(
    job: *mut Job,
    dir: RawFd,
    partial: *const c_char,
    note: *mut c_char,
    note_cap: usize,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let (archive, release, filename, keep) = {
        let _lock = OrbitLock::acquire();
        let keep = unsafe { orbit_transfer_extraction_wait_locked(job) };
        let archive = unsafe { orbit_transfer_extraction_job(job) };
        let release = unsafe { *archive.release };
        let filename = unsafe { CStr::from_ptr(archive.filename) }.to_owned();
        unsafe { state_save_locked() };
        (archive, release, filename, keep)
    };
    let folder = folder_name(&filename);
    let mut progress_state = Progress {
        job,
        sampled: 0,
        started: None,
    };
    let mut extraction = Extraction {
        dir,
        archive: partial,
        job_id: archive.id,
        compression: release.compression.as_ptr(),
        password: archive.password,
        folder: folder.as_ptr(),
        expected: release.extracted_size,
        pause: archive.pause,
        cancel: archive.cancel,
        stop: archive.stop,
        progress: Some(progress),
        context: std::ptr::from_mut(&mut progress_state).cast(),
        output: [0; 160],
    };
    let Some(slot) = ExtractionSlot::acquire(&extraction) else {
        return 1;
    };
    {
        let _lock = OrbitLock::acquire();
        let status = if release.archive_unverified {
            c"inspecting"
        } else {
            c"extracting"
        };
        unsafe {
            orbit_transfer_set_status_locked(job, status.as_ptr(), std::ptr::null());
            state_save_locked();
            diagnostics_event_locked(c"extract-start".as_ptr(), job, 0, 0);
        }
    }
    let mut rc = inspect(job, &release, &mut extraction, Buffer { out: error, cap });
    if rc == 0 {
        unsafe { (*extraction.context.cast::<Progress>()).started = Some(Instant::now()) };
        rc = unsafe { extract_archive(&mut extraction, error, cap) };
    }
    drop(slot);
    if rc != 0 {
        let _lock = OrbitLock::acquire();
        unsafe { orbit_transfer_extraction_failed_locked(job, rc == -2) };
        return rc;
    }
    let output = CStr::from_bytes_until_nul(&extraction.output).expect("published archive name");
    let ps5 = text(&release.platform) == c"ps5";
    let firmware = if ps5 {
        firmware::scan(dir, output, false)
    } else {
        0
    };
    let backport = ps5 && firmware::scan(dir, output, true) != 0;
    let partial = unsafe { CStr::from_ptr(partial) };
    let kept = if keep {
        let kept = fs::publish_file(dir, partial, dir, &filename).is_ok();
        if !kept {
            let message = [
                b"Extracted. ".as_slice(),
                filename.to_bytes(),
                b" was in use, so the archive was kept as ",
                partial.to_bytes(),
                b".",
            ]
            .concat();
            Buffer {
                out: note,
                cap: note_cap,
            }
            .write(&message);
        }
        kept
    } else {
        let _ = fs::unlink(dir, partial, false);
        false
    };
    let _ = fs::sync(dir);
    let _lock = OrbitLock::acquire();
    unsafe {
        orbit_transfer_extraction_published_locked(job, output.as_ptr(), firmware, backport, kept)
    };
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacked_format_and_size_must_match_catalog_expectations() {
        assert!(matches_catalog(c"FFPFS", c"Game folder", 32, 32));
        assert!(matches_catalog(c"PKG", c"FPKG", 32, 0));
        assert!(!matches_catalog(c"PKG", c"FPKG", 32, 31));
        assert!(!matches_catalog(c"FFPFS", c"FPKG", 32, 32));
        assert_eq!(folder_name(c"Game.7z").as_c_str(), c"Game");
    }
}
