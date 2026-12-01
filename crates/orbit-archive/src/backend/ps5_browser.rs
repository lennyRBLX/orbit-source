//! PS5 browser process identity, read budgeting and mapping traversal.
use std::{
    ffi::{c_char, c_int, c_void},
    ptr,
    sync::atomic::AtomicBool,
};

use super::{
    browser_scan::{Reader, ScanResult},
    release::text,
};

pub(super) const TARGET_LIMIT: usize = 4;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Target {
    pid: c_int,
    started_seconds: i64,
    started_microseconds: i64,
    name: [c_char; 20],
    pub(super) cancel: *const AtomicBool,
    interrupted: *const c_void,
    pub(super) deadline: libc::time_t,
    identity_changed: bool,
    pub(super) cursor: u64,
}

impl Target {
    pub(super) const EMPTY: Self = Self {
        pid: 0,
        started_seconds: 0,
        started_microseconds: 0,
        name: [0; 20],
        cancel: ptr::null(),
        interrupted: ptr::null(),
        deadline: 0,
        identity_changed: false,
        cursor: 0,
    };

    pub(super) fn same_process(&self, previous: &Target) -> bool {
        self.pid == previous.pid
            && self.started_seconds == previous.started_seconds
            && self.started_microseconds == previous.started_microseconds
            && text(&self.name) == text(&previous.name)
    }
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
mod policy {
    use super::*;

    pub(super) struct Records<'a>(pub(super) &'a [u8]);

    impl<'a> Iterator for Records<'a> {
        type Item = Result<&'a [u8], ()>;

        fn next(&mut self) -> Option<Self::Item> {
            if self.0.is_empty() {
                return None;
            }
            let length = self
                .0
                .first_chunk::<4>()
                .map(|bytes| i32::from_ne_bytes(*bytes))
                .and_then(|value| usize::try_from(value).ok())
                .filter(|&value| value >= 4 && value <= self.0.len());
            let Some(length) = length else {
                self.0 = &[];
                return Some(Err(()));
            };
            let (row, tail) = self.0.split_at(length);
            self.0 = tail;
            Some(Ok(row))
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(super) struct Process {
        pub(super) pid: c_int,
        pub(super) seconds: i64,
        pub(super) micros: i64,
        pub(super) name: [c_char; 20],
    }

    impl Process {
        pub(super) fn network(&self) -> bool {
            self.name.contains(&0)
                && matches!(
                    text(&self.name).to_bytes(),
                    b"SceNKNetworkProcess" | b"SceNKNetworkProc"
                )
        }

        pub(super) fn web(&self) -> bool {
            self.name.contains(&0)
                && matches!(text(&self.name).to_bytes(), b"SceNKWebProcess" | b"SceNKWebProc")
        }

        pub(super) fn browser(&self) -> bool {
            self.network() || self.web()
        }
    }

    #[repr(C)]
    #[derive(Default)]
    pub(super) struct Mapping {
        pub(super) start: u64,
        pub(super) end: u64,
        pub(super) anonymous_type: bool,
        pub(super) readable: bool,
        pub(super) writable: bool,
        pub(super) executable: bool,
        pub(super) no_dump: bool,
        pub(super) file_backed: bool,
    }

    impl Mapping {
        fn eligible(&self) -> bool {
            self.anonymous_type
                && self.readable
                && self.writable
                && !self.executable
                && !self.no_dump
                && !self.file_backed
                && self.start >= 0x4000
                && self.start < self.end
                && self.end <= i64::MAX as u64
        }
    }

    pub(super) fn scan_map(
        cursor: &mut u64,
        reader: &mut Reader,
        mappings: impl Iterator<Item = Result<Mapping, ()>>,
        slice: usize,
        mut scan: impl FnMut(&mut Reader, u64, u64) -> ScanResult,
    ) -> ScanResult {
        let span = reader.match_span() as u64;
        let slice = slice as u64;
        let before = reader.attempted;
        for mapping in mappings {
            let Ok(mapping) = mapping else {
                return ScanResult::Invalid;
            };
            if !mapping.eligible() || mapping.end <= *cursor {
                continue;
            }
            let start = (*cursor).max(mapping.start);
            let end = if slice == 0 {
                mapping.end
            } else {
                let left = slice.saturating_sub(reader.attempted - before);
                mapping.end.min(start.saturating_add(left))
            };
            if start == end {
                return ScanResult::Absent;
            }
            let result = scan(reader, start, end);
            if result != ScanResult::Absent {
                return result;
            }
            if end < mapping.end {
                // A bounded overlap revisits routes crossing a slice boundary.
                *cursor = start.max(end.saturating_sub(span - 1));
                return ScanResult::Absent;
            }
            *cursor = end;
            if slice != 0 && reader.attempted - before >= slice {
                return ScanResult::Absent;
            }
        }
        *cursor = 0;
        ScanResult::Absent
    }
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
mod platform {
    use super::{
        policy::{Mapping, Process, Records, scan_map},
        *,
    };
    use crate::backend::browser_scan::{CHUNK, probe_scan_region};
    use std::sync::atomic::Ordering;

    const MAX_METADATA: usize = 4 * 1024 * 1024;
    const READ_DELAY_NS: libc::c_long = 8_000_000;

    #[derive(Clone, Copy)]
    #[repr(C)]
    enum Query {
        All,
        Process,
        Map,
    }

    unsafe extern "C" {
        fn orbit_probe_query(
            kind: Query,
            pid: c_int,
            out: *mut c_void,
            length: *mut usize,
        ) -> c_int;
        fn orbit_probe_process_record(bytes: *const u8, size: usize, out: *mut Process) -> bool;
        fn orbit_probe_mapping_record(bytes: *const u8, size: usize, out: *mut Mapping) -> bool;
        fn kernel_proc_copyout(
            pid: c_int,
            address: isize,
            bytes: *mut c_void,
            length: usize,
        ) -> c_int;
    }

    fn query(kind: Query, pid: c_int) -> Option<Vec<u8>> {
        // The SDK accepts the same query kind for both size discovery and retrieval.
        let mut length = 0;
        if unsafe { orbit_probe_query(kind, pid, ptr::null_mut(), &mut length) } != 0
            || !(1..=MAX_METADATA).contains(&length)
        {
            return None;
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).ok()?;
        bytes.resize(length, 0);
        if unsafe { orbit_probe_query(kind, pid, bytes.as_mut_ptr().cast(), &mut length) } != 0
            || length > bytes.len()
        {
            return None;
        }
        bytes.truncate(length);
        Some(bytes)
    }

    fn process(bytes: &[u8]) -> Result<Process, ()> {
        let mut process = Process::default();
        if !unsafe { orbit_probe_process_record(bytes.as_ptr(), bytes.len(), &mut process) } {
            return Err(());
        }
        Ok(process)
    }

    fn mapping(bytes: &[u8]) -> Result<Mapping, ()> {
        let mut mapping = Mapping::default();
        if !unsafe { orbit_probe_mapping_record(bytes.as_ptr(), bytes.len(), &mut mapping) } {
            return Err(());
        }
        Ok(mapping)
    }

    pub(super) unsafe fn targets(output: *mut Target, capacity: usize, pspkg: bool) -> c_int {
        if output.is_null() || !(1..=TARGET_LIMIT).contains(&capacity) {
            return -1;
        }
        let Some(bytes) = query(Query::All, 0) else {
            return -1;
        };
        let this_process = unsafe { libc::getpid() };
        let mut found = 0;
        // The verified PSPKG links live in WebProcess DOM memory on current PS5
        // browsers. Scan it first, then retain the network-response fallback.
        for web in [true, false] {
            if web && !pspkg {
                continue;
            }
            for row in Records(&bytes) {
                let Ok(entry) = row.and_then(process) else {
                    return -1;
                };
                if entry.pid <= 0
                    || entry.pid == this_process
                    || if web { !entry.web() } else { !entry.network() }
                {
                    continue;
                }
                if found == capacity {
                    return -2;
                }
                // Only update the identity portion of the caller's initialized slot.
                unsafe {
                    let target = &mut *output.add(found);
                    target.pid = entry.pid;
                    target.started_seconds = entry.seconds;
                    target.started_microseconds = entry.micros;
                    target.name = entry.name;
                }
                found += 1;
            }
        }
        found as c_int
    }

    fn active(target: &mut Target) -> bool {
        let mut now = std::mem::MaybeUninit::<libc::timespec>::uninit();
        if unsafe { target.cancel.as_ref() }.is_none_or(|cancel| cancel.load(Ordering::Acquire))
            || (!target.interrupted.is_null()
                && unsafe { target.interrupted.cast::<c_int>().read_volatile() } != 0)
            || unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) } != 0
            || unsafe { now.assume_init() }.tv_sec >= target.deadline
        {
            return false;
        }

        let same = query(Query::Process, target.pid)
            .and_then(|bytes| Records(&bytes).next()?.and_then(process).ok())
            .is_some_and(|entry| {
                entry.pid == target.pid
                    && entry.seconds == target.started_seconds
                    && entry.micros == target.started_microseconds
                    && entry.browser()
                    && text(&entry.name) == text(&target.name)
            });
        if !same {
            target.identity_changed = true;
        }
        same
    }

    pub(super) unsafe fn check(context: *mut c_void) -> bool {
        unsafe { context.cast::<Target>().as_mut() }.is_some_and(active)
    }

    pub(super) unsafe fn read(
        context: *mut c_void,
        address: u64,
        bytes: *mut c_void,
        length: usize,
    ) -> c_int {
        if bytes.is_null() || !(1..=CHUNK).contains(&length) || address > isize::MAX as u64 {
            return -1;
        }
        let mut delay = libc::timespec {
            tv_sec: 0,
            tv_nsec: READ_DELAY_NS,
        };
        while unsafe { libc::nanosleep(&raw const delay, &raw mut delay) } != 0 {
            if errno::errno().0 != libc::EINTR || !unsafe { check(context) } {
                return -1;
            }
        }
        if !unsafe { check(context) } {
            return -1;
        }
        // The immediately preceding check pins the selected process identity.
        let pid = unsafe { (*context.cast::<Target>()).pid };
        unsafe { kernel_proc_copyout(pid, address as isize, bytes, length) }
    }

    pub(super) unsafe fn scan(
        target: *mut Target,
        reader: *mut Reader,
        marker: *const c_char,
        slice: usize,
    ) -> ScanResult {
        let Some(reader) = (unsafe { reader.as_mut() }) else {
            return ScanResult::Invalid;
        };
        if target.is_null() || (slice != 0 && slice <= reader.match_span()) {
            return ScanResult::Invalid;
        }
        if !unsafe { check(target.cast()) } {
            return ScanResult::Stopped;
        }
        let Some(bytes) = query(Query::Map, unsafe { (*target).pid }) else {
            return ScanResult::Invalid;
        };
        // The scanner invokes native callbacks on target; keep the cursor local
        // during those calls and publish it only after the slice has ended.
        let mut cursor = unsafe { (*target).cursor };
        let maps = Records(&bytes).map(|row| row.and_then(mapping));
        let result = scan_map(
            &mut cursor,
            reader,
            maps,
            slice,
            |reader, start, end| unsafe { probe_scan_region(reader, start, end, marker) },
        );
        unsafe { (*target).cursor = cursor };
        result
    }
}

#[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
mod platform {
    use super::*;

    pub(super) unsafe fn targets(_: *mut Target, _: usize, _: bool) -> c_int {
        -1
    }
    pub(super) unsafe fn check(_: *mut c_void) -> bool {
        false
    }
    pub(super) unsafe fn read(_: *mut c_void, _: u64, _: *mut c_void, _: usize) -> c_int {
        -1
    }
    pub(super) unsafe fn scan(
        _: *mut Target,
        _: *mut Reader,
        _: *const c_char,
        _: usize,
    ) -> ScanResult {
        ScanResult::Invalid
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn probe_targets_find(targets: *mut Target, capacity: usize) -> c_int {
    unsafe { platform::targets(targets, capacity, false) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn probe_pspkg_targets_find(targets: *mut Target, capacity: usize) -> c_int {
    unsafe { platform::targets(targets, capacity, true) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn probe_target_find(target: *mut Target) -> c_int {
    unsafe { probe_targets_find(target, 1) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn probe_target_active(context: *mut c_void) -> bool {
    unsafe { platform::check(context) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn probe_target_read(
    context: *mut c_void,
    address: u64,
    bytes: *mut c_void,
    length: usize,
) -> c_int {
    unsafe { platform::read(context, address, bytes, length) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn probe_target_scan_slice(
    target: *mut Target,
    reader: *mut Reader,
    marker: *const c_char,
    slice: usize,
) -> ScanResult {
    unsafe { platform::scan(target, reader, marker, slice) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn probe_target_scan(
    target: *mut Target,
    reader: *mut Reader,
    marker: *const c_char,
) -> ScanResult {
    if let Some(target) = unsafe { target.as_mut() } {
        target.cursor = 0;
    }
    unsafe { probe_target_scan_slice(target, reader, marker, 0) }
}
