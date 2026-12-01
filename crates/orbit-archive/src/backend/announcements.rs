// The public feed is fetched on demand, at most once an hour. Persist the
// last valid body and reevaluate its announcements against the clock on each request.
use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use super::{
    fs,
    json::{self, Json},
    public_feed, state_file, text,
};

const FEED_URL: &CStr =
    c"https://raw.githubusercontent.com/saawant12/orbit-store-ps5/main/announcements.json";
const CACHE_NAME: &CStr = c"announcements.json";
const CACHE_TEMP: &CStr = c"announcements.json.tmp";
const MAX_FEED: usize = 65_536;
const MAX_ANNOUNCEMENTS: usize = 10;
const MAX_LANGUAGES: usize = 32;
const TITLE_LIMIT: usize = 120;
const MESSAGE_LIMIT: usize = 600;
const REFRESH: libc::time_t = 60 * 60;

unsafe extern "C" {
    fn orbit_state_dir() -> RawFd;
    fn orbit_version_compare(left: *const c_char, right: *const c_char) -> c_int;
}

struct Document(NonNull<Json>);

impl Document {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_FEED {
            return None;
        }
        let source = CString::new(bytes).ok()?;
        NonNull::new(unsafe {
            json::cJSON_ParseWithLengthOpts(
                source.as_ptr(),
                source.as_bytes_with_nul().len(),
                ptr::null_mut(),
                1,
            )
        })
        .map(Self)
    }

    fn root(&self) -> Node<'_> {
        Node(unsafe { self.0.as_ref() })
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0.as_ptr()) };
    }
}

#[derive(Clone, Copy)]
struct Node<'a>(&'a Json);

impl<'a> Node<'a> {
    fn object(self) -> Option<Self> {
        (unsafe { json::cJSON_IsObject(self.0) } != 0).then_some(self)
    }

    fn array(self) -> Option<Self> {
        (unsafe { json::cJSON_IsArray(self.0) } != 0).then_some(self)
    }

    fn member(self, key: &CStr) -> Option<Self> {
        let value = unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()) };
        unsafe { value.as_ref() }.map(Self)
    }

    fn key(self) -> Option<&'a CStr> {
        let key = self.0.key;
        (!key.is_null()).then(|| unsafe { CStr::from_ptr(key) })
    }

    fn string(self) -> Option<&'a CStr> {
        let value = unsafe { json::cJSON_GetStringValue(self.0) };
        (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
    }

    fn optional<T>(self, key: &CStr, parse: impl FnOnce(Self) -> Option<T>) -> Option<Option<T>> {
        match self.member(key) {
            Some(value) => parse(value).map(Some),
            None => Some(None),
        }
    }

    fn children(self) -> impl Iterator<Item = Self> {
        unsafe { json::children(self.0) }.map(|child| Self(unsafe { &*child }))
    }
}

fn valid_id(id: &[u8]) -> bool {
    (1..=64).contains(&id.len())
        && id[0] != b'-'
        && id
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn valid_language(language: &[u8]) -> bool {
    let mut parts = language.splitn(2, |&byte| byte == b'-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.iter().all(u8::is_ascii_lowercase)
        && parts.next().is_none_or(|subtag| {
            (2..=4).contains(&subtag.len()) && subtag.iter().all(u8::is_ascii_alphabetic)
        })
}

fn digits(bytes: &[u8]) -> Option<libc::time_t> {
    bytes.iter().try_fold(0, |value, byte| {
        byte.is_ascii_digit()
            .then(|| value * 10 + libc::time_t::from(*byte - b'0'))
    })
}

fn timestamp(node: Node<'_>) -> Option<libc::time_t> {
    let (date, time) = node.string()?.to_bytes().split_at_checked(10)?;
    let [_, _, _, _, b'-', _, _, b'-', _, _] = date else {
        return None;
    };
    let year = digits(&date[..4])?;
    let month = digits(&date[5..7])?;
    let day = digits(&date[8..10])?;
    let (hour, minute, second) = match time {
        [] => (0, 0, 0),
        [b'T', _, _, b':', _, _, b':', _, _, b'Z'] => (
            digits(&time[1..3])?,
            digits(&time[4..6])?,
            digits(&time[7..9])?,
        ),
        _ => return None,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(2020..=2200).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=month_days[(month - 1) as usize]).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    // Count civil days since 1970-01-01, with each year shifted to start in March.
    let year = year - libc::time_t::from(month <= 2);
    let era = year / 400;
    let year_in_era = year % 400;
    let march_month = if month > 2 { month - 3 } else { month + 9 };
    let day_in_year = (153 * march_month + 2) / 5 + day - 1;
    let days = era * 146_097 + year_in_era * 365 + year_in_era / 4 - year_in_era / 100
        + day_in_year
        - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn compare_version(left: &CStr, right: &CStr) -> c_int {
    unsafe { orbit_version_compare(left.as_ptr(), right.as_ptr()) }
}

fn version_bound(node: Node<'_>) -> Option<CString> {
    let version = node.string()?;
    (version.to_bytes().len() < 32 && compare_version(version, version) == 0)
        .then(|| version.to_owned())
}

fn notice_text(node: Node<'_>, limit: usize) -> Option<&CStr> {
    let value = node.string()?;
    let bytes = value.to_bytes();
    (bytes.len() <= limit && text::valid_text(bytes)).then_some(value)
}

struct Text {
    title: CString,
    message: Option<CString>,
}

impl Text {
    fn parse(node: Node<'_>) -> Option<Self> {
        let title = notice_text(node.object()?.member(c"title")?, TITLE_LIMIT)?;
        if title.is_empty() {
            return None;
        }
        let message = node
            .optional(c"message", |value| notice_text(value, MESSAGE_LIMIT))?
            .filter(|value| !value.is_empty())
            .map(CStr::to_owned);
        Some(Self {
            title: title.to_owned(),
            message,
        })
    }

    fn json(&self) -> *mut Json {
        let result = unsafe { json::cJSON_CreateObject() };
        unsafe { json::add_text(result, c"title", &self.title) };
        if let Some(message) = &self.message {
            unsafe { json::add_text(result, c"message", message) };
        }
        result
    }
}

struct Announcement {
    id: CString,
    text: Text,
    starts: Option<libc::time_t>,
    ends: Option<libc::time_t>,
    min: Option<CString>,
    max: Option<CString>,
    translations: Vec<(CString, Text)>,
}

impl Announcement {
    fn parse(node: Node<'_>) -> Option<Self> {
        let node = node.object()?;
        let id = node.member(c"id")?.string()?;
        if !valid_id(id.to_bytes()) {
            return None;
        }
        let text = Text::parse(node)?;
        let starts = node.optional(c"startsAt", timestamp)?;
        let ends = node.optional(c"endsAt", timestamp)?;
        let min = node.optional(c"minVersion", version_bound)?;
        let max = node.optional(c"maxVersion", version_bound)?;
        let mut translations = Vec::new();
        if let Some(languages) = node.optional(c"translations", Node::object)? {
            if languages.children().take(MAX_LANGUAGES + 1).count() > MAX_LANGUAGES {
                return None;
            }
            translations.extend(languages.children().filter_map(|node| {
                let language = node.key().filter(|key| valid_language(key.to_bytes()))?;
                Some((language.to_owned(), Text::parse(node)?))
            }));
        }
        Some(Self {
            id: id.to_owned(),
            text,
            starts,
            ends,
            min,
            max,
            translations,
        })
    }

    fn active(&self, now: libc::time_t, version: &CStr) -> bool {
        self.starts.is_none_or(|start| now >= start)
            && self.ends.is_none_or(|end| now < end)
            && self
                .min
                .as_deref()
                .is_none_or(|min| compare_version(version, min) >= 0)
            && self
                .max
                .as_deref()
                .is_none_or(|max| compare_version(version, max) <= 0)
    }

    fn json(&self) -> *mut Json {
        let result = self.text.json();
        unsafe { json::add_text(result, c"id", &self.id) };
        if !self.translations.is_empty() {
            let translations = unsafe { json::cJSON_CreateObject() };
            for (language, text) in &self.translations {
                let value = text.json();
                if unsafe { json::cJSON_AddItemToObject(translations, language.as_ptr(), value) }
                    == 0
                {
                    unsafe { json::cJSON_Delete(value) };
                }
            }
            if unsafe {
                json::cJSON_AddItemToObject(result, c"translations".as_ptr(), translations)
            } == 0
            {
                unsafe { json::cJSON_Delete(translations) };
            }
        }
        result
    }
}

#[derive(Default)]
struct Feed(Vec<Announcement>);

impl Feed {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let document = Document::parse(bytes)?;
        let items = document
            .root()
            .object()?
            .member(c"announcements")?
            .array()?;
        Some(Self(
            items.children().filter_map(Announcement::parse).collect(),
        ))
    }

    fn json(&self, now: libc::time_t, version: &CStr) -> *mut Json {
        let list = unsafe { json::cJSON_CreateArray() };
        let mut ids = Vec::with_capacity(MAX_ANNOUNCEMENTS);
        for item in &self.0 {
            if !item.active(now, version) || ids.contains(&&item.id) {
                continue;
            }
            let value = item.json();
            if unsafe { json::cJSON_AddItemToArray(list, value) } == 0 {
                unsafe { json::cJSON_Delete(value) };
                break;
            }
            ids.push(&item.id);
            if ids.len() == MAX_ANNOUNCEMENTS {
                break;
            }
        }
        list
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn announcements_parse(
    json: *const c_char,
    now: libc::time_t,
    version: *const c_char,
) -> *mut Json {
    let feed = if json.is_null() {
        None
    } else {
        Feed::parse(unsafe { CStr::from_ptr(json) }.to_bytes())
    };
    let version = if version.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(version) }
    };
    feed.unwrap_or_default().json(now, version)
}

enum CacheUpdate {
    Replace(Feed),
    Clear,
}

fn refresh(directory: RawFd) -> Option<CacheUpdate> {
    let (status, bytes) = public_feed::fetch(FEED_URL, c"ORBIT_TEST_ANNOUNCEMENTS_URL", MAX_FEED);
    match status {
        200 => {
            let feed = Feed::parse(&bytes)?;
            let _ = state_file::replace_and_sync(directory, CACHE_NAME, CACHE_TEMP, &bytes);
            Some(CacheUpdate::Replace(feed))
        }
        404 => {
            // The feed may not exist until the first announcement is posted.
            let _ = fs::unlink(directory, CACHE_NAME, false);
            Some(CacheUpdate::Clear)
        }
        _ => None,
    }
}

#[derive(Default)]
struct State {
    feed: Feed,
    loaded: bool,
    checked: Option<libc::time_t>,
    worker: Option<JoinHandle<Option<CacheUpdate>>>,
}

impl State {
    fn finish(&mut self) {
        if let Some(worker) = self.worker.take()
            && let Ok(Some(update)) = worker.join()
        {
            self.feed = match update {
                CacheUpdate::Replace(feed) => feed,
                CacheUpdate::Clear => Feed::default(),
            };
        }
    }

    fn poll(&mut self, directory: RawFd, now: libc::time_t) {
        if !self.loaded {
            self.feed = public_feed::read_cache(directory, CACHE_NAME, MAX_FEED)
                .and_then(|raw| Feed::parse(&raw))
                .unwrap_or_default();
            self.loaded = true;
        }
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            self.finish();
        }
        let due = self
            .checked
            .is_none_or(|checked| now < checked || now.saturating_sub(checked) >= REFRESH);
        if self.worker.is_none() && due {
            self.checked = Some(now);
            self.worker = thread::Builder::new()
                .name("Orbit announcements".into())
                .stack_size(1024 * 1024)
                .spawn(move || refresh(directory))
                .ok();
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State {
    feed: Feed(Vec::new()),
    loaded: false,
    checked: None,
    worker: None,
});

pub(super) fn stop() {
    // The HTTP listener is already quiescent. The worker never takes this lock.
    STATE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .finish();
}

pub(super) fn status() -> *mut Json {
    let directory = unsafe { orbit_state_dir() };
    let now = unsafe { libc::time(ptr::null_mut()) };
    let version = public_feed::running_version();
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    state.poll(directory, now);
    let result = unsafe { json::cJSON_CreateObject() };
    let list = state.feed.json(now, version);
    if unsafe { json::cJSON_AddItemToObject(result, c"announcements".as_ptr(), list) } == 0 {
        unsafe { json::cJSON_Delete(list) };
    }
    unsafe {
        json::cJSON_AddBoolToObject(
            result,
            c"refreshing".as_ptr(),
            c_int::from(state.worker.is_some()),
        )
    };
    result
}
