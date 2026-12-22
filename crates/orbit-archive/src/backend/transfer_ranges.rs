use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;

use super::{
    release::set,
    remote_metadata::now,
    state_lock::OrbitLock,
    transfer_http::Response,
    transfer_validation::{CURL_PARTIAL, CURL_RECEIVE},
    viking_session::DownloadCookies,
};

type Transfer = c_void;
type EasyHandle = c_void;
type Multi = c_void;
type HeaderList = c_void;
type Code = c_uint;
type Time = libc::time_t;

const OK: Code = 0;
const FAILED_INIT: Code = 2;
const RANGE_ERROR: Code = 33;
const ABORTED: Code = 42;
const DONE: c_int = 1;

#[repr(C)]
union MessageData {
    result: Code,
    opaque: *mut c_void,
}

#[repr(C)]
struct Message {
    kind: c_int,
    handle: *mut EasyHandle,
    data: MessageData,
}

#[repr(C)]
pub(super) struct Range {
    pub(super) response: *mut Response,
    pub(super) offset: i64,
    pub(super) written: i64,
    pub(super) limit: i64,
    pub(super) via_storage: bool,
}

#[repr(C)]
pub(super) struct RetryPolicy {
    pub(super) attempts: c_uint,
    pub(super) retries: c_uint,
    pub(super) delay: c_uint,
    pub(super) has_validator: bool,
}

unsafe extern "C" {
    fn curl_multi_add_handle(multi: *mut Multi, handle: *mut EasyHandle) -> c_int;
    fn curl_multi_remove_handle(multi: *mut Multi, handle: *mut EasyHandle) -> c_int;
    fn curl_multi_perform(multi: *mut Multi, running: *mut c_int) -> c_int;
    fn curl_multi_info_read(multi: *mut Multi, remaining: *mut c_int) -> *mut Message;
    fn curl_multi_poll(
        multi: *mut Multi,
        extra: *mut c_void,
        count: c_uint,
        timeout: c_int,
        events: *mut c_int,
    ) -> c_int;
    fn curl_easy_strerror(result: Code) -> *const c_char;
    fn orbit_transfer_controlled(transfer: *mut Transfer) -> bool;
    fn orbit_transfer_range_state(transfer: *mut Transfer) -> Range;
    fn orbit_transfer_range_policy(owner: *const Transfer) -> RetryPolicy;
    fn orbit_transfer_range_record_attempt(owner: *mut Transfer, attempts: c_uint);
    fn orbit_transfer_range_restart(
        part: *mut Transfer,
        handle: *mut EasyHandle,
        conditions: *mut HeaderList,
    );
    fn orbit_transfer_range_fallback(
        owner: *mut Transfer,
        part: *mut Transfer,
        handle: *mut EasyHandle,
    );
    fn orbit_transfer_remember_storage(owner: *mut Transfer, handle: *mut EasyHandle);
    fn orbit_transfer_range_idle(owner: *mut Transfer);
}

struct Connection {
    handle: *mut EasyHandle,
    part: *mut Transfer,
    attempts: c_uint,
    retry_at: Time,
    added: bool,
}

impl Connection {
    fn add(&mut self, multi: *mut Multi) -> bool {
        self.added = unsafe { curl_multi_add_handle(multi, self.handle) } == 0;
        self.added
    }

    fn remove(&mut self, multi: *mut Multi) -> bool {
        let removed = unsafe { curl_multi_remove_handle(multi, self.handle) } == 0;
        if removed {
            self.added = false;
        }
        removed
    }

    fn schedule_partial(
        &mut self,
        owner: *mut Transfer,
        range: &Range,
        response: &Response,
        code: Code,
    ) -> bool {
        let _lock = OrbitLock::acquire();
        let policy = unsafe { orbit_transfer_range_policy(owner) };
        if !short_read(range, response, code, policy.has_validator)
            || self.attempts >= policy.retries
            || policy.delay > 30
        {
            return false;
        }
        self.attempts += 1;
        self.retry_at = now() + Time::from(policy.delay);
        unsafe { orbit_transfer_range_record_attempt(owner, self.attempts) };
        true
    }
}

fn short_read(range: &Range, response: &Response, result: Code, has_validator: bool) -> bool {
    response.accepted
        && response.status == 206
        && response.error[0] == 0
        && range.offset + range.written < range.limit
        && matches!(result, OK | CURL_PARTIAL | CURL_RECEIVE)
        && has_validator
}

fn failed(owner: &mut Response, previous: Code, response: &Response, code: Code) -> Code {
    owner.retry_at = owner.retry_at.max(response.retry_at);
    // Preserve HTTP throttling information when other callbacks fail too.
    if previous != OK && !matches!(response.status, 429 | 503) {
        return previous;
    }
    let code = if code != OK {
        code
    } else if response.accepted {
        CURL_PARTIAL
    } else {
        RANGE_ERROR
    };
    owner.status = response.status;
    if owner.error[0] == 0 {
        if response.error[0] != 0 {
            owner.error = response.error;
        } else {
            let reason = unsafe { CStr::from_ptr(curl_easy_strerror(code)) };
            let error = format!(
                "Transfer failed (HTTP {}, {}).",
                response.status,
                reason.to_string_lossy()
            );
            set(&mut owner.error, error.as_bytes());
        }
    }
    code
}

struct Parallel {
    owner: *mut Transfer,
    response: *mut Response,
    multi: *mut Multi,
    connections: Vec<Connection>,
    slots: usize,
    conditions: *mut HeaderList,
    next: usize,
    occupied: usize,
}

impl Parallel {
    fn fill_slots(&mut self) -> bool {
        while self.next < self.connections.len() && self.occupied < self.slots {
            let connection = &mut self.connections[self.next];
            self.next += 1;
            if connection.handle.is_null() {
                continue; // Already durable on resume.
            }
            if !connection.add(self.multi) {
                return false;
            }
            self.occupied += 1;
        }
        true
    }

    fn restart_due(&mut self) -> Result<bool, Code> {
        let mut cookies = DownloadCookies::default();
        let mut waiting = false;
        for connection in &mut self.connections {
            if connection.retry_at == 0 {
                continue;
            }
            waiting = true;
            if now() < connection.retry_at {
                continue;
            }
            if !connection.remove(self.multi) {
                return Err(FAILED_INIT);
            }
            if !super::transfer_curl::refresh_range_cookies(
                connection.part,
                connection.handle,
                &mut cookies,
            ) {
                return Err(FAILED_INIT);
            }
            unsafe {
                orbit_transfer_range_restart(connection.part, connection.handle, self.conditions)
            };
            if !connection.add(self.multi) {
                return Err(FAILED_INIT);
            }
            connection.retry_at = 0;
        }
        Ok(waiting)
    }

    fn completed(&mut self, waiting: &mut bool) -> Code {
        let mut result = OK;
        let mut remaining = 0;
        loop {
            let message = unsafe { curl_multi_info_read(self.multi, &mut remaining) };
            let Some(message) = (unsafe { message.as_ref() }) else {
                break;
            };
            if message.kind != DONE {
                continue;
            }
            let handle = message.handle;
            let code = unsafe { message.data.result };
            let Some(connection) = self
                .connections
                .iter_mut()
                .find(|connection| connection.handle == handle)
            else {
                continue;
            };
            let range = unsafe { orbit_transfer_range_state(connection.part) };
            let response = unsafe { &*range.response };
            if code == OK && response.accepted && range.offset + range.written == range.limit {
                if !range.via_storage {
                    unsafe { orbit_transfer_remember_storage(self.owner, handle) };
                }
                let _ = connection.remove(self.multi);
                connection.added = false;
                self.occupied -= 1;
                continue;
            }
            if range.via_storage && !unsafe { orbit_transfer_controlled(self.owner) } {
                unsafe { orbit_transfer_range_fallback(self.owner, connection.part, handle) };
                connection.retry_at = now();
                *waiting = true;
                continue;
            }
            if connection.schedule_partial(self.owner, &range, response, code) {
                *waiting = true;
                continue;
            }
            result = failed(unsafe { &mut *self.response }, result, response, code);
        }
        result
    }

    fn run(&mut self) -> Code {
        loop {
            if unsafe { orbit_transfer_controlled(self.owner) || (*self.response).error[0] != 0 } {
                return ABORTED;
            }
            if !self.fill_slots() {
                return FAILED_INIT;
            }
            if self.occupied == 0 {
                return OK;
            }
            let mut waiting = match self.restart_due() {
                Ok(waiting) => waiting,
                Err(code) => return code,
            };
            let mut running = 0;
            if unsafe { curl_multi_perform(self.multi, &mut running) } != 0 {
                return FAILED_INIT;
            }
            let result = self.completed(&mut waiting);
            if result != OK {
                return result;
            }
            if self.occupied == 0
                || (self.next < self.connections.len() && self.occupied < self.slots)
            {
                continue;
            }
            if running == 0 && waiting {
                unsafe { orbit_transfer_range_idle(self.owner) };
            }
            if unsafe { curl_multi_poll(self.multi, ptr::null_mut(), 0, 200, ptr::null_mut()) } != 0
            {
                return FAILED_INIT;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_retries_short_validated_ranges_with_a_saved_validator() {
        let range = Range {
            response: ptr::null_mut(),
            offset: 0,
            written: 5,
            limit: 10,
            via_storage: false,
        };
        let mut response: Response = unsafe { std::mem::zeroed() };
        response.accepted = true;
        response.status = 206;
        assert!(short_read(&range, &response, CURL_PARTIAL, true));
        assert!(!short_read(&range, &response, RANGE_ERROR, true));
        assert!(!short_read(&range, &response, CURL_PARTIAL, false));
        response.status = 503;
        assert!(!short_read(&range, &response, CURL_PARTIAL, true));
    }
}

use super::{
    queue::range_boundary,
    transfer_curl::Easy,
    transfer_writer::{transfer_writer_drain, transfer_writer_enqueue},
};

const OUT_OF_MEMORY: Code = 27;
const MAX_PIPELINING: c_uint = 3;
const MAX_HOST_CONNECTIONS: c_uint = 7;
const MAX_TOTAL_CONNECTIONS: c_uint = 13;

#[repr(C)]
pub(super) struct Layout {
    pub(super) count: c_uint,
    pub(super) connections: c_uint,
    pub(super) requested: c_uint,
    pub(super) byte_budget: usize,
    pub(super) span: i64,
    pub(super) live: *mut i64,
    pub(super) writer: *mut c_void,
}

unsafe extern "C" {
    fn curl_multi_init() -> *mut Multi;
    fn curl_multi_setopt(multi: *mut Multi, option: c_uint, ...) -> c_int;
    fn curl_multi_cleanup(multi: *mut Multi) -> c_int;
    fn orbit_transfer_layout(owner: *mut Transfer) -> Layout;
    fn orbit_transfer_part_init(
        part: *mut Transfer,
        owner: *mut Transfer,
        segment: c_uint,
        offset: i64,
        limit: i64,
        window: *mut u8,
    );
    fn orbit_transfer_range_metrics(
        owner: *mut Transfer,
        part: *const Transfer,
        handle: *mut EasyHandle,
        index: c_uint,
    );
    fn orbit_transfer_clock() -> f64;
}

struct MultiHandle(std::ptr::NonNull<Multi>);

impl MultiHandle {
    fn new(connections: c_uint) -> Option<Self> {
        let multi = Self(std::ptr::NonNull::new(unsafe { curl_multi_init() })?);
        unsafe {
            let connections = std::ffi::c_long::from(connections);
            curl_multi_setopt(multi.ptr(), MAX_TOTAL_CONNECTIONS, connections);
            curl_multi_setopt(multi.ptr(), MAX_HOST_CONNECTIONS, connections);
            curl_multi_setopt(multi.ptr(), MAX_PIPELINING, 0 as std::ffi::c_long);
        }
        Some(multi)
    }

    fn ptr(&self) -> *mut Multi {
        self.0.as_ptr()
    }
}

impl Drop for MultiHandle {
    fn drop(&mut self) {
        unsafe { curl_multi_cleanup(self.ptr()) };
    }
}

struct Batch<'a> {
    multi: &'a MultiHandle,
    owner: *mut Transfer,
    parts: Vec<std::cell::UnsafeCell<super::transfer_state::Transfer>>,
    handles: Vec<Option<Easy>>,
    cookies: DownloadCookies,
    scratch: Vec<Connection>,
    metrics: bool,
}

impl<'a> Batch<'a> {
    fn new(
        multi: &'a MultiHandle,
        owner: *mut Transfer,
        count: usize,
        metrics: bool,
    ) -> Result<Self, Code> {
        let mut handles = Vec::new();
        let mut scratch = Vec::new();
        handles
            .try_reserve_exact(count)
            .map_err(|_| OUT_OF_MEMORY)?;
        scratch
            .try_reserve_exact(count)
            .map_err(|_| OUT_OF_MEMORY)?;
        handles.resize_with(count, || None);
        let mut parts = Vec::new();
        parts.try_reserve_exact(count).map_err(|_| OUT_OF_MEMORY)?;
        parts.resize_with(count, Default::default);
        Ok(Self {
            multi,
            owner,
            parts,
            handles,
            cookies: DownloadCookies::default(),
            scratch,
            metrics,
        })
    }

    fn part(&self, index: usize) -> *mut Transfer {
        self.parts[index].get().cast()
    }

    fn prepare(
        &mut self,
        index: usize,
        segment: c_uint,
        offset: i64,
        limit: i64,
        buffer: *mut u8,
        conditions: *mut HeaderList,
    ) -> Result<(), Code> {
        let part = self.part(index);
        unsafe { orbit_transfer_part_init(part, self.owner, segment, offset, limit, buffer) };
        if offset != limit {
            let easy = Easy::for_batch(part, &mut self.cookies).ok_or(FAILED_INIT)?;
            easy.range(offset, limit, conditions);
            self.handles[index] = Some(easy);
        }
        Ok(())
    }

    fn run(
        &mut self,
        count: usize,
        connections: c_uint,
        conditions: *mut HeaderList,
    ) -> Result<(), Code> {
        self.cookies = DownloadCookies::default();
        let attempts = {
            let _lock = OrbitLock::acquire();
            unsafe { orbit_transfer_range_policy(self.owner) }.attempts
        };
        let response = unsafe { orbit_transfer_range_state(self.owner) }.response;
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        scratch.extend(
            self.handles[..count]
                .iter()
                .enumerate()
                .map(|(index, easy)| Connection {
                    handle: easy.as_ref().map_or(ptr::null_mut(), Easy::ptr),
                    part: self.part(index),
                    attempts,
                    retry_at: 0,
                    added: false,
                }),
        );
        let mut parallel = Parallel {
            owner: self.owner,
            response,
            multi: self.multi.ptr(),
            connections: scratch,
            slots: connections as usize,
            conditions,
            next: 0,
            occupied: 0,
        };
        let code = parallel.run();
        self.scratch = parallel.connections;
        if code == OK { Ok(()) } else { Err(code) }
    }

    fn written(&self, index: usize) -> usize {
        unsafe { orbit_transfer_range_state(self.part(index)) }.written as usize
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.reset();
    }
}

impl Batch<'_> {
    fn reset(&mut self) {
        for index in 0..self.handles.len() {
            if let Some(easy) = self.handles[index].take() {
                if self.metrics {
                    unsafe {
                        orbit_transfer_range_metrics(
                            self.owner,
                            self.part(index),
                            easy.ptr(),
                            index as c_uint,
                        )
                    };
                }
                if self.scratch.get(index).is_some_and(|conn| conn.added) {
                    unsafe { curl_multi_remove_handle(self.multi.ptr(), easy.ptr()) };
                }
            }
        }
        self.scratch.clear();
    }
}

impl Layout {
    fn bounds(&self, segment: c_uint) -> (i64, i64) {
        let base = range_boundary(self.span, self.count, segment);
        let end = range_boundary(self.span, self.count, segment + 1);
        let cursor = base + unsafe { self.live.add(segment as usize).read() };
        (cursor, end)
    }

    fn commit(&self, segment: c_uint, bytes: &[u8]) -> Result<(), Code> {
        let result = unsafe {
            transfer_writer_enqueue(self.writer.cast(), segment, bytes.as_ptr(), bytes.len())
        };
        if result != 0 {
            return Err(ABORTED);
        }
        unsafe { *self.live.add(segment as usize) += bytes.len() as i64 };
        Ok(())
    }
}

fn ordinary_ranges(
    owner: *mut Transfer,
    layout: &Layout,
    multi: &MultiHandle,
    conditions: *mut HeaderList,
) -> Result<(), Code> {
    let mut batch = Batch::new(multi, owner, layout.count as usize, true)?;
    for segment in 0..layout.count {
        let (cursor, limit) = layout.bounds(segment);
        batch.prepare(
            segment as usize,
            segment,
            cursor,
            limit,
            ptr::null_mut(),
            conditions,
        )?;
    }
    batch.run(layout.count as usize, layout.connections, conditions)
}

fn usb_ranges(
    owner: *mut Transfer,
    layout: &Layout,
    multi: &MultiHandle,
    conditions: *mut HeaderList,
) -> Result<(), Code> {
    // Keep the same bounded buffer size even when a retry uses fewer connections.
    let share = layout.requested.max(layout.connections).max(layout.count) as usize;
    let chunk = layout
        .byte_budget
        .checked_div(share)
        .filter(|&size| size != 0)
        .ok_or(FAILED_INIT)?;
    let capacity = chunk
        .checked_mul(layout.connections as usize)
        .ok_or(OUT_OF_MEMORY)?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(capacity)
        .map_err(|_| OUT_OF_MEMORY)?;
    buffer.resize(capacity, 0_u8);
    let mut batch = Batch::new(multi, owner, layout.connections as usize, false)?;
    for segment in 0..layout.count {
        let (mut cursor, limit) = layout.bounds(segment);
        while cursor < limit {
            if unsafe { orbit_transfer_controlled(owner) } {
                return Err(ABORTED);
            }
            let mut count = 0;
            while count < layout.connections as usize && cursor < limit {
                let end = limit.min(cursor + chunk as i64);
                let target = unsafe { buffer.as_mut_ptr().add(count * chunk) };
                batch.prepare(count, segment, cursor, end, target, conditions)?;
                cursor = end;
                count += 1;
            }
            batch.run(count, layout.connections, conditions)?;
            batch.reset();
            let started = unsafe { orbit_transfer_clock() };
            for index in 0..count {
                let left = index * chunk;
                let right = left + batch.written(index);
                layout.commit(segment, &buffer[left..right])?;
            }
            if unsafe { orbit_transfer_clock() } - started > 0.25 {
                unsafe { orbit_transfer_range_idle(owner) };
            }
        }
        // Flush saved-range boundaries before moving on to the next cursor.
        if unsafe { transfer_writer_drain(layout.writer.cast()) } != 0 {
            return Err(ABORTED);
        }
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_run_ranges(
    owner: *mut Transfer,
    conditions: *mut HeaderList,
    usb: bool,
) -> Code {
    let layout = unsafe { orbit_transfer_layout(owner) };
    let response = unsafe { orbit_transfer_range_state(owner) }.response;
    let Some(multi) = MultiHandle::new(layout.connections) else {
        if !usb {
            set(
                unsafe { &mut (*response).error },
                b"Could not initialize parallel transfer.",
            );
            return FAILED_INIT;
        }
        return report_range_error(response, OUT_OF_MEMORY);
    };
    let outcome = if usb {
        usb_ranges(owner, &layout, &multi, conditions)
    } else {
        ordinary_ranges(owner, &layout, &multi, conditions)
    };
    outcome.map_or_else(|code| report_range_error(response, code), |()| OK)
}

fn report_range_error(response: *mut Response, code: Code) -> Code {
    let response = unsafe { &mut *response };
    if response.error[0] == 0 {
        let detail = unsafe { CStr::from_ptr(curl_easy_strerror(code)) };
        let message = format!("Transfer interrupted: {}.", detail.to_string_lossy());
        set(&mut response.error, message.as_bytes());
    }
    code
}
