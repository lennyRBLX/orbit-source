use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::{Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::Duration,
};

use sha2::{Digest, Sha256};

use super::{extract::copy_text, transfer_curl::ArtworkTransport};

#[path = "artwork_catalog.rs"]
mod catalog;
#[path = "artwork_transport.rs"]
mod transport;

use catalog::{CANDIDATES, Kind};
use transport::{Body, Image};

const ENTRIES: usize = 256;
const WORKERS: usize = 2;
const QUEUE: usize = 64;
const BUDGET: usize = 32 * 1024 * 1024;
const HANDOFF_SECONDS: Time = 10;
const STACK_SIZE: usize = 1024 * 1024;

type Key = [u8; 32];
type Time = libc::time_t;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Browser,
    Native,
    NativeFallback,
    Version,
    TextLogo,
}

impl Mode {
    fn digit(self) -> u8 {
        b'0' + self as u8
    }
}

struct Work {
    mode: Mode,
    candidates: Vec<CString>,
}

enum Status {
    // Until dispatch the slot owns the work. Thereafter it tracks that worker's polling deadline.
    Pending(Option<Work>),
    Finished { at: Time, image: Option<Image> },
}

struct Entry {
    key: Key,
    serial: u64,
    polled: Time,
    status: Status,
}

impl Entry {
    fn finished(&self) -> Option<Time> {
        match self.status {
            Status::Finished { at, .. } => Some(at),
            Status::Pending(_) => None,
        }
    }

    fn ready_bytes(&self) -> usize {
        match &self.status {
            Status::Finished {
                image: Some(image), ..
            } => image.body.capacity(),
            _ => 0,
        }
    }
}

// Tickets are status hints only. The ordinary GET still resolves the live
// candidates and owns the single handoff. Include the slot incarnation so
// a later request for the same image cannot inherit a prior polling lease.
struct Ticket {
    index: usize,
    serial: u64,
    key: Key,
}

impl Ticket {
    fn bytes(&self, owner: &CStr, generation: usize) -> [u8; 66] {
        let mut hash = Sha256::new();
        hash.update(self.key);
        hash.update(self.serial.to_le_bytes());
        hash.update(generation.to_le_bytes());
        hash.update(owner.to_bytes());
        const HEX: &[u8] = b"0123456789abcdef";
        let mut bytes = [0; 66];
        let digest: Key = hash.finalize().into();
        for (pair, byte) in bytes.chunks_exact_mut(2).zip(
            std::iter::once(self.index as u8).chain(digest),
        ) {
            pair[0] = HEX[usize::from(byte >> 4)];
            pair[1] = HEX[usize::from(byte & 15)];
        }
        bytes
    }
}

enum Reply {
    Pending(Ticket),
    Ready(Image),
    Failed,
    Busy,
}

struct State {
    workers: Vec<JoinHandle<()>>,
    stop: bool,
    entries: [Option<Entry>; ENTRIES],
    queue: VecDeque<Key>,
    ready: usize,
    sending: usize,
    serial: u64,
}

impl State {
    const fn new() -> Self {
        Self {
            workers: Vec::new(),
            stop: false,
            entries: [const { None }; ENTRIES],
            queue: VecDeque::new(),
            ready: 0,
            sending: 0,
            serial: 0,
        }
    }

    fn find(&self, key: &Key) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|entry| &entry.key == key))
    }

    fn take(&mut self, index: usize) -> Option<Entry> {
        let entry = self.entries[index].take()?;
        self.ready -= entry.ready_bytes();
        Some(entry)
    }

    fn expire(&mut self, now: Time) {
        for index in 0..ENTRIES {
            if self.entries[index]
                .as_ref()
                .and_then(Entry::finished)
                .is_some_and(|at| expired(now, at))
            {
                self.take(index);
            }
        }
    }

    fn prune(&mut self, now: Time) {
        for _ in 0..self.queue.len() {
            let key = self.queue.pop_front().expect("queue length is pinned");
            let Some(index) = self.find(&key) else {
                continue;
            };
            let entry = self.entries[index].as_ref().expect("found entry");
            if expired(now, entry.polled) {
                self.take(index);
            } else {
                self.queue.push_back(key);
            }
        }
    }

    fn oldest(&self, ready_only: bool) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let entry = entry.as_ref()?;
                if ready_only && entry.ready_bytes() == 0 {
                    return None;
                }
                Some((entry.finished()?, index))
            })
            .min()
            .map(|(_, index)| index)
    }

    fn trim(&mut self) {
        while self.ready + self.sending > BUDGET {
            let Some(index) = self.oldest(true) else {
                break;
            };
            self.take(index);
        }
    }

    fn request(&mut self, key: Key, work: Work, now: Time, workers_running: bool) -> Reply {
        if self.stop {
            return Reply::Busy;
        }
        self.expire(now);
        if self.queue.len() == QUEUE {
            self.prune(now);
        }
        if let Some(index) = self.find(&key) {
            let entry = self.entries[index].as_mut().expect("found entry");
            if matches!(entry.status, Status::Pending(_)) {
                entry.polled = now;
                return Reply::Pending(Ticket { index, serial: entry.serial, key });
            }
            let previous = self.take(index).expect("found entry");
            if let Status::Finished {
                image: Some(image), ..
            } = previous.status
            {
                self.sending += image.body.capacity();
                return Reply::Ready(image);
            }
            return Reply::Failed;
        }
        if !workers_running || self.queue.len() == QUEUE {
            return Reply::Busy;
        }
        let index = self
            .entries
            .iter()
            .position(Option::is_none)
            .or_else(|| self.oldest(false));
        let Some(index) = index else {
            return Reply::Busy;
        };
        if self.queue.try_reserve(1).is_err() {
            return Reply::Busy;
        }
        self.take(index);
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        self.entries[index] = Some(Entry {
            key,
            serial,
            polled: now,
            status: Status::Pending(Some(work)),
        });
        self.queue.push_back(key);
        Reply::Pending(Ticket { index, serial, key })
    }

    fn poll(&mut self, value: &str, owner: &CStr, generation: usize, now: Time) -> bool {
        if self.stop || !super::text::lower_hex(value.as_bytes(), 66) {
            return false;
        }
        let Ok(index) = usize::from_str_radix(&value[..2], 16) else {
            return false;
        };
        let Some(entry) = self.entries.get_mut(index).and_then(Option::as_mut) else {
            return false;
        };
        if !matches!(entry.status, Status::Pending(_)) || expired(now, entry.polled) {
            return false;
        }
        let ticket = Ticket { index, serial: entry.serial, key: entry.key };
        if ticket.bytes(owner, generation) != value.as_bytes() {
            return false;
        }
        entry.polled = now;
        true
    }

    fn dispatch(&mut self, now: Time) -> Option<(Key, Work)> {
        self.expire(now);
        self.prune(now);
        while let Some(key) = self.queue.pop_front() {
            let Some(index) = self.find(&key) else {
                continue;
            };
            let entry = self.entries[index].as_mut().expect("found entry");
            if let Status::Pending(work) = &mut entry.status
                && let Some(owned) = work.take()
            {
                return Some((key, owned));
            }
        }
        None
    }

    fn finish(&mut self, key: &Key, now: Time, result: Option<Image>) {
        let Some(index) = self.find(key) else { return };
        let entry = self.entries[index].as_mut().expect("found entry");
        if !matches!(entry.status, Status::Pending(_)) {
            return;
        }
        if self.stop || expired(now, entry.polled) {
            self.take(index);
            return;
        }
        if let Some(image) = &result {
            self.ready += image.body.capacity();
        }
        entry.status = Status::Finished {
            at: now,
            image: result,
        };
        self.trim();
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());
static CHANGED: Condvar = Condvar::new();

fn state() -> MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn time() -> Time {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } == 0 {
        now.tv_sec
    } else {
        unsafe { libc::time(ptr::null_mut()) }
    }
}

fn expired(now: Time, since: Time) -> bool {
    now.saturating_sub(since) >= HANDOFF_SECONDS
}

fn should_stop(key: &Key) -> bool {
    let state = state();
    state.stop
        || state.find(key).is_none_or(|index| {
            state.entries[index]
                .as_ref()
                .is_none_or(|entry| expired(time(), entry.polled))
        })
}

fn next_work() -> Option<(Key, Work)> {
    let mut state = state();
    while !state.stop {
        if let Some(work) = state.dispatch(time()) {
            return Some(work);
        }
        state = CHANGED
            .wait_timeout(state, Duration::from_secs(HANDOFF_SECONDS as u64))
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
    None
}

fn worker() {
    let mut transport = ArtworkTransport::default();
    while let Some((key, work)) = next_work() {
        let result = transport::execute(&mut transport, &work.candidates, work.mode, &key);
        state().finish(&key, time(), result);
    }
}

fn request_id_valid(id: &CStr) -> bool {
    id.count_bytes() <= 48
        && id
            .to_bytes()
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(byte))
}

fn key(mode: Mode, scope: &CStr, id: &CStr, urls: &[CString]) -> Key {
    let mut hash = Sha256::new();
    hash.update([mode.digit(), b'\n']);
    hash.update(scope.to_bytes());
    hash.update(b"\n");
    hash.update(id.to_bytes());
    for index in 0..CANDIDATES {
        hash.update(b"\n");
        if let Some(url) = urls.get(index) {
            hash.update(url.to_bytes());
        }
    }
    hash.finalize().into()
}

fn request(candidates: Vec<CString>, mode: Mode, scope: &CStr, id: &CStr) -> Result<Reply, c_int> {
    if !request_id_valid(id) {
        return Err(404);
    }
    let key = key(mode, scope, id, &candidates);
    let mut state = state();
    let running = !state.workers.is_empty();
    let before = state.queue.len();
    let response = state.request(key, Work { candidates, mode }, time(), running);
    if state.queue.len() > before || (before == QUEUE && !state.queue.is_empty()) {
        CHANGED.notify_one();
    }
    Ok(response)
}

fn release_sending(size: usize) {
    state().sending -= size;
}

#[unsafe(no_mangle)]
extern "C" fn art_start() -> c_int {
    let mut state = state();
    state.stop = false;
    for _ in 0..WORKERS {
        let Ok(handle) = thread::Builder::new().stack_size(STACK_SIZE).spawn(worker) else {
            return -1;
        };
        state.workers.push(handle);
    }
    0
}

#[unsafe(no_mangle)]
extern "C" fn art_stop() {
    let workers = {
        let mut state = state();
        state.stop = true;
        CHANGED.notify_all();
        std::mem::take(&mut state.workers)
    };
    for worker in workers {
        let _ = worker.join();
    }
    {
        let mut state = state();
        for index in 0..ENTRIES {
            state.take(index);
        }
        state.queue.clear();
    }
    catalog::clear_listed();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn art_response_free(data: *mut c_void) {
    if !data.is_null() {
        let body = unsafe { Body::recover(data.cast()) };
        release_sending(body.capacity());
    }
}

// The ith bit is set only while the ith ticket is still pending.
pub(super) fn pending_mask(tickets: &CStr, owner: &CStr) -> Option<u32> {
    const LIMIT: usize = 12;
    if tickets.count_bytes() > LIMIT * 67 - 1 {
        return None;
    }
    let values = tickets.to_str().ok()?.split(',');
    let count = values.clone().count();
    if !(2..=LIMIT).contains(&count) {
        return None;
    }
    let now = time();
    let mut state = state();
    let generation = super::catalog_view::generation();
    let mut pending = 0;
    for (index, value) in values.enumerate() {
        if state.poll(value, owner, generation, now) {
            pending |= 1 << index;
        }
    }
    Some(pending)
}

pub(super) struct Response {
    ticket: Option<Ticket>,
    base: *mut *mut u8,
    size: *mut usize,
    mime: *mut c_char,
    mime_cap: usize,
}

impl Response {
    pub(super) fn ticket(&self, owner: &CStr, generation: usize) -> Option<CString> {
        let value = self.ticket.as_ref()?.bytes(owner, generation);
        CString::new(value).ok()
    }

    pub(super) unsafe fn new(
        base: *mut *mut u8,
        size: *mut usize,
        mime: *mut c_char,
        mime_cap: usize,
    ) -> Self {
        unsafe {
            base.write(ptr::null_mut());
            size.write(0);
        }
        Self {
            ticket: None,
            base,
            size,
            mime,
            mime_cap,
        }
    }

    fn send(&mut self, reply: Reply) -> c_int {
        match reply {
            Reply::Pending(ticket) => {
                self.ticket = Some(ticket);
                202
            }
            Reply::Failed => 502,
            Reply::Busy => 503,
            Reply::Ready(image) => {
                unsafe {
                    self.size.write(image.body.bytes().len());
                    self.base.write(image.body.into_raw());
                    copy_text(self.mime, self.mime_cap, image.mime.to_bytes());
                }
                200
            }
        }
    }
}

unsafe fn text<'a>(value: *const c_char) -> Option<&'a CStr> {
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn art_get(
    game_id: *const c_char,
    kind: *const c_char,
    catalogue_only: bool,
    request_id: *const c_char,
    data: *mut *mut u8,
    size: *mut usize,
    mime: *mut c_char,
    mime_cap: usize,
) -> c_int {
    let mut output = unsafe { Response::new(data, size, mime, mime_cap) };
    unsafe { get_game(game_id, kind, catalogue_only, request_id, &mut output) }
}

pub(super) unsafe fn get_game(
    game_id: *const c_char,
    kind: *const c_char,
    catalogue_only: bool,
    request_id: *const c_char,
    output: &mut Response,
) -> c_int {
    let Some(id) = unsafe { text(game_id) }.filter(|id| catalog::identifier(id)) else {
        return 404;
    };
    let Some(kind) = unsafe { text(kind) }.and_then(Kind::parse) else {
        return 404;
    };
    let fallback = !catalogue_only && matches!(kind, Kind::Cover | Kind::Thumbnail);
    let mode = match kind {
        Kind::Icon => Mode::Native,
        Kind::TextLogo => Mode::TextLogo,
        _ if catalogue_only => Mode::Browser,
        _ if fallback => Mode::NativeFallback,
        _ => Mode::Native,
    };
    let Some(urls) = catalog::for_game(id, kind, catalogue_only, fallback) else {
        return 404;
    };
    let request_id = unsafe { text(request_id) }.unwrap_or(c"");
    request(urls, mode, id, request_id).map_or_else(|code| code, |reply| output.send(reply))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn art_get_urls(
    source: *const c_char,
    fallback: *const c_char,
    kind: *const c_char,
    request_id: *const c_char,
    data: *mut *mut u8,
    size: *mut usize,
    mime: *mut c_char,
    mime_cap: usize,
) -> c_int {
    let mut output = unsafe { Response::new(data, size, mime, mime_cap) };
    unsafe { get_urls(source, fallback, kind, request_id, &mut output) }
}

pub(super) unsafe fn get_urls(
    source: *const c_char,
    fallback: *const c_char,
    kind: *const c_char,
    request_id: *const c_char,
    output: &mut Response,
) -> c_int {
    let Some(source) = (unsafe { text(source) }) else {
        return 404;
    };
    let Some(scope) = (unsafe { text(kind) }) else {
        return 404;
    };
    let Some(kind) = Kind::parse(scope).filter(|kind| kind.proxy()) else {
        return 404;
    };
    let urls = match catalog::listed_urls(source, unsafe { text(fallback) }, kind) {
        Ok(urls) => urls,
        Err(code) => return code,
    };
    let request_id = unsafe { text(request_id) }.unwrap_or(c"");
    request(urls, Mode::Browser, scope, request_id)
        .map_or_else(|code| code, |reply| output.send(reply))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn game_version_get(
    game_id: *const c_char,
    platform: *const c_char,
    release_id: *const c_char,
    request_id: *const c_char,
    title: *mut c_char,
    version: *mut c_char,
) -> c_int {
    let Some(id) = unsafe { text(game_id) }.filter(|id| catalog::identifier(id)) else {
        return 404;
    };
    let Some(platform) =
        unsafe { text(platform) }.filter(|platform| matches!(platform.to_bytes(), b"ps4" | b"ps5"))
    else {
        return 404;
    };
    unsafe {
        title.write(0);
        version.write(0);
    }
    let Some(selected) = catalog::version_title(id, platform, unsafe { text(release_id) }) else {
        return 404;
    };
    unsafe { copy_text(title, 16, selected.to_bytes()) };
    let request_id = unsafe { text(request_id) }.unwrap_or(c"");
    match request(vec![selected], Mode::Version, id, request_id) {
        Err(code) => code,
        Ok(Reply::Pending(_)) => 202,
        Ok(Reply::Failed) => 502,
        Ok(Reply::Busy) => 503,
        Ok(Reply::Ready(image)) => {
            let bytes = image.body.bytes();
            if let Ok(value) = CStr::from_bytes_with_nul(bytes) {
                unsafe { copy_text(version, 32, value.to_bytes()) };
            }
            release_sending(bytes.len());
            200
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> Work {
        Work {
            mode: Mode::Native,
            candidates: Vec::new(),
        }
    }

    #[test]
    fn artwork_bodies_hand_off_once_expire_and_count_toward_the_budget() {
        // A pending ticket extends only its own live request. Status never
        // takes the body and a reused slot cannot revive an obsolete ticket.
        {
            let mut state = State::new();
            let key = [8; 32];
            let Reply::Pending(ticket) = state.request(key, work(), 0, true) else {
                panic!("pending artwork")
            };
            let value = String::from_utf8(ticket.bytes(c"first", 4).to_vec()).unwrap();
            assert!(!state.poll(&value, c"other", 4, 4));
            assert!(!state.poll(&value, c"first", 5, 4));
            assert!(state.poll(&value, c"first", 4, 8));
            assert_eq!(state.dispatch(12).unwrap().0, key);
            state.finish(&key, 13, Image::from_bytes(b"fixture", c"image/png"));
            assert!(!state.poll(&value, c"first", 4, 14));
            assert!(matches!(state.request(key, work(), 14, true), Reply::Ready(_)));
            let Reply::Pending(next) = state.request(key, work(), 15, true) else {
                panic!("new request")
            };
            assert!(!state.poll(&value, c"first", 4, 16));
            let expired = String::from_utf8(next.bytes(c"first", 4).to_vec()).unwrap();
            assert!(!state.poll(&expired, c"first", 4, 25));
        }
        // stale queued work never dispatches and active polls extend the window
        {
            let mut state = State::new();
            let stale = [1; 32];
            let fresh = [2; 32];
            assert!(matches!(
                state.request(stale, work(), 0, true),
                Reply::Pending(_)
            ));
            assert!(matches!(
                state.request(fresh, work(), 2, true),
                Reply::Pending(_)
            ));
            assert_eq!(state.dispatch(10).unwrap().0, fresh);
            assert!(state.find(&stale).is_none());
            assert!(matches!(
                state.request(fresh, work(), 11, true),
                Reply::Pending(_)
            ));
            state.finish(&fresh, 20, None);
            assert!(matches!(
                state.request(fresh, work(), 21, true),
                Reply::Failed
            ));
            assert!(matches!(
                state.request(fresh, work(), 21, true),
                Reply::Pending(_)
            ));
        }
        // hands a ready body off once and preserves its byte accounting
        {
            let mut state = State::new();
            let chosen = [1; 32];
            state.request(chosen, work(), 0, true);
            state.dispatch(0).unwrap();
            let image = Image::from_bytes(b"fixture", c"image/png").unwrap();
            let retained = image.body.capacity();
            assert!(retained > image.body.bytes().len());
            state.finish(&chosen, 1, Some(image));
            assert_eq!(state.ready, retained);
            let Reply::Ready(image) = state.request(chosen, work(), 2, true) else {
                panic!("ready response")
            };
            assert_eq!(image.body.bytes(), b"fixture");
            assert_eq!(state.ready, 0);
            assert_eq!(state.sending, retained);
            assert!(matches!(
                state.request(chosen, work(), 2, true),
                Reply::Pending(_)
            ));
        }
        // completed handoffs expire and inflight bodies count toward budget
        {
            let mut state = State::new();
            let chosen = [1; 32];
            state.request(chosen, work(), 0, true);
            state.dispatch(0).unwrap();
            state.finish(&chosen, 1, Image::from_bytes(b"first", c"image/png"));
            state.expire(11);
            assert!(state.find(&chosen).is_none());
            assert_eq!(state.ready, 0);

            let other = [2; 32];
            state.request(other, work(), 20, true);
            state.dispatch(20).unwrap();
            state.sending = BUDGET;
            state.finish(&other, 21, Image::from_bytes(b"second", c"image/png"));
            assert!(state.find(&other).is_none());
            assert_eq!(state.ready, 0);
            assert_eq!(state.sending, BUDGET);
        }
    }
}
