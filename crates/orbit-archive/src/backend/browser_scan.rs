//! Bounded reads of contiguous browser memory. The SDK owns process and mapping access.
use std::ffi::{CStr, c_char, c_int, c_void};

use super::private_state::scrub;

pub(super) const CHUNK: usize = 65_536;
const MARKER_MAX: usize = 256;
const DEFAULT_SPAN: usize = super::browser_match::URL_CAP * 4;

pub(super) type Read = unsafe extern "C" fn(*mut c_void, u64, *mut c_void, usize) -> c_int;
pub(super) type Active = unsafe extern "C" fn(*mut c_void) -> bool;
pub(super) type Match = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> bool;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C)]
pub(super) enum ScanResult {
    Absent,
    Found,
    Stopped,
    Budget,
    Invalid,
}

#[repr(C)]
pub(super) struct Reader {
    pub(super) context: *mut c_void,
    pub(super) read: Option<Read>,
    pub(super) active: Option<Active>,
    pub(super) matches: Option<Match>,
    pub(super) match_context: *mut c_void,
    pub(super) match_span: usize,
    pub(super) remaining: u64,
    pub(super) attempted: u64,
    pub(super) readable: u64,
    pub(super) failures: u32,
}

struct Buffer(Vec<u8>);

impl Drop for Buffer {
    fn drop(&mut self) {
        scrub(&mut self.0);
    }
}

impl Reader {
    pub(super) fn match_span(&self) -> usize {
        if self.match_span == 0 {
            DEFAULT_SPAN
        } else {
            self.match_span
        }
    }

    fn scan(&mut self, mut start: u64, end: u64, marker: &[u8]) -> ScanResult {
        let (Some(read), Some(active)) = (self.read, self.active) else {
            return ScanResult::Invalid;
        };
        if marker.is_empty() || marker.len() >= MARKER_MAX || start >= end {
            return ScanResult::Invalid;
        }
        let span = if self.matches.is_some() {
            self.match_span()
        } else {
            marker.len() * 2
        };
        let overlap = span - 1;
        let Some(capacity) = CHUNK.checked_add(overlap) else {
            return ScanResult::Invalid;
        };
        let mut buffer = Buffer(Vec::new());
        if buffer.0.try_reserve_exact(capacity).is_err() {
            return ScanResult::Invalid;
        }
        buffer.0.resize(capacity, 0);
        let mut wide = [0; MARKER_MAX * 2];
        for (pair, &byte) in wide.as_chunks_mut::<2>().0.iter_mut().zip(marker) {
            pair[0] = byte;
        }
        let wide = &wide[..marker.len() * 2];
        let mut carried = 0;
        while start < end {
            if !unsafe { active(self.context) } {
                return ScanResult::Stopped;
            }
            let count = (end - start).min(CHUNK as u64).min(self.remaining);
            if count == 0 {
                return ScanResult::Budget;
            }
            self.remaining -= count;
            self.attempted += count;
            let received = &mut buffer.0[carried..carried + count as usize];
            if unsafe {
                read(
                    self.context,
                    start,
                    received.as_mut_ptr().cast(),
                    received.len(),
                )
            } != 0
            {
                // Failed reads split the stream. Never match across the gap.
                self.failures += 1;
                carried = 0;
            } else {
                self.readable += count;
                let bytes = &buffer.0[..carried + count as usize];
                let found = if let Some(matches) = self.matches {
                    unsafe { matches(self.match_context, bytes.as_ptr(), bytes.len()) }
                } else {
                    bytes.windows(marker.len()).any(|part| part == marker)
                        || bytes.windows(wide.len()).any(|part| part == wide)
                };
                if found {
                    return if unsafe { active(self.context) } {
                        ScanResult::Found
                    } else {
                        ScanResult::Stopped
                    };
                }
                let end = bytes.len();
                carried = end.min(overlap);
                buffer.0.copy_within(end - carried..end, 0);
            }
            start += count;
        }
        ScanResult::Absent
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn probe_scan_region(
    reader: *mut Reader,
    start: u64,
    end: u64,
    marker: *const c_char,
) -> ScanResult {
    let Some(reader) = (unsafe { reader.as_mut() }) else {
        return ScanResult::Invalid;
    };
    if marker.is_null() {
        return ScanResult::Invalid;
    }
    // The SDK supplies a short, NUL-terminated static marker. Keep the original bounded scan.
    let count = unsafe { libc::strnlen(marker, MARKER_MAX) };
    if count == MARKER_MAX {
        return ScanResult::Invalid;
    }
    let needle = unsafe { CStr::from_ptr(marker) };
    reader.scan(start, end, needle.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ptr, slice};

    struct Fixture {
        bytes: Vec<u8>,
        hole: Option<usize>,
        stop_after_read: bool,
        stopped: bool,
    }

    unsafe extern "C" fn read(
        ctx: *mut c_void,
        start: u64,
        out: *mut c_void,
        size: usize,
    ) -> c_int {
        let f = unsafe { &mut *ctx.cast::<Fixture>() };
        let start = start as usize;
        f.stopped = f.stop_after_read;
        if f.hole == Some(start) {
            return -1;
        }
        unsafe { slice::from_raw_parts_mut(out.cast(), size) }
            .copy_from_slice(&f.bytes[start..start + size]);
        0
    }

    unsafe extern "C" fn active(ctx: *mut c_void) -> bool {
        !unsafe { (*ctx.cast::<Fixture>()).stopped }
    }

    fn reader(f: &mut Fixture) -> Reader {
        Reader {
            context: ptr::from_mut(f).cast(),
            read: Some(read),
            active: Some(active),
            matches: None,
            match_context: ptr::null_mut(),
            match_span: 0,
            remaining: f.bytes.len() as u64,
            attempted: 0,
            readable: 0,
            failures: 0,
        }
    }

    #[test]
    fn scans_chunks_for_routes_within_budget_and_cancellation() {
        // matches across chunks preserving attempted and readable counts
        {
            let mut f = Fixture {
                bytes: vec![0; CHUNK * 2],
                hole: None,
                stop_after_read: false,
                stopped: false,
            };
            f.bytes[CHUNK - 3..CHUNK + 3].copy_from_slice(b"m\0a\0p\0");
            let size = f.bytes.len() as u64;
            let mut scanner = reader(&mut f);
            assert_eq!(scanner.scan(0, size, b"map"), ScanResult::Found);
            assert_eq!(scanner.attempted, size);
            assert_eq!(scanner.readable, size);
            assert_eq!(scanner.remaining, 0);
        }
        // resets overlap after an unreadable chunk
        {
            let mut f = Fixture {
                bytes: vec![0; CHUNK * 3],
                hole: Some(CHUNK),
                stop_after_read: false,
                stopped: false,
            };
            f.bytes[CHUNK - 2..CHUNK].copy_from_slice(b"ma");
            f.bytes[CHUNK * 2] = b'p';
            let size = f.bytes.len() as u64;
            let mut scanner = reader(&mut f);
            assert_eq!(scanner.scan(0, size, b"map"), ScanResult::Absent);
            assert_eq!(scanner.readable, (CHUNK * 2) as u64);
            assert_eq!(scanner.failures, 1);
        }
        // budget and cancellation prevent stale matches
        {
            let mut f = Fixture {
                bytes: b"match".to_vec(),
                hole: None,
                stop_after_read: true,
                stopped: false,
            };
            let mut scanner = reader(&mut f);
            assert_eq!(scanner.scan(0, 5, b"match"), ScanResult::Stopped);
            f.stop_after_read = false;
            f.stopped = false;
            let mut scanner = reader(&mut f);
            scanner.remaining = 4;
            assert_eq!(scanner.scan(0, 5, b"match"), ScanResult::Budget);
            assert_eq!(scanner.attempted, 4);
        }
    }
}
