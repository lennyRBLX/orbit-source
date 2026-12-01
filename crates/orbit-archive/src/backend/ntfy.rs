//! Saves notification settings and sends queued ntfy messages in order.
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_long},
    io::{self, ErrorKind},
    os::fd::RawFd,
    sync::{
        Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use super::{
    extract::copy_text,
    http_response::Request,
    json::{self, Json},
    private_state::{self, Document, Secret},
    provider_network::{DISALLOW_USER, Part, Url},
    public_feed::running_version,
    release::{set, text},
    transfer_curl::post_notification,
};

const FILE: &CStr = c"ntfy.json";
const SECRET_FIELDS: &[&CStr] = &[c"username", c"password"];
const SERVER_CAP: usize = 257;
const TOPIC_CAP: usize = 65;
const SECRET_CAP: usize = 129;
const QUEUE_CAP: usize = 8;
const BAD_SETTINGS: &CStr = /* i18n */ c"Expected enabled and auth.";
const BAD_SERVER: &CStr = /* i18n */
    c"Enter your ntfy server’s address, starting with https:// or http://.";
const BAD_TOPIC: &CStr = /* i18n */
    c"Enter a topic of up to 64 letters, numbers, hyphens or underscores.";
const BAD_AUTH: &CStr = /* i18n */ c"Use a username and password of up to 128 characters each. The username can’t contain a colon.";
const MISSING_PASSWORD: &CStr = /* i18n */
    c"Enter the password for this ntfy username, or turn off authentication.";
const SAVE_FAILED: &CStr = /* i18n */ c"Could not save the ntfy settings on this console.";
const MISSING_SERVER: &CStr = /* i18n */ c"Save an ntfy server and topic first.";
const UNREACHABLE: &CStr = /* i18n */
    c"Orbit couldn’t reach the ntfy server. Check its address and your network.";
const REJECTED_AUTH: &CStr = /* i18n */
    c"The ntfy server didn’t accept this username and password, or this topic needs them.";
const THROTTLED: &CStr = /* i18n */
    c"The ntfy server is limiting notifications. Try again in a minute.";
const REFUSED: &CStr = /* i18n */
    c"The ntfy server refused the notification. Check its address and topic.";

unsafe extern "C" {
    fn orbit_state_dir() -> RawFd;
    fn json_int(input: *const Json, key: *const c_char) -> i64;
}

#[derive(Clone)]
struct Settings {
    enabled: bool,
    server: [c_char; SERVER_CAP],
    topic: [c_char; TOPIC_CAP],
    username: Secret<SECRET_CAP>,
    password: Secret<SECRET_CAP>,
}

impl Settings {
    const EMPTY: Self = Self {
        enabled: false,
        server: [0; SERVER_CAP],
        topic: [0; TOPIC_CAP],
        username: Secret::EMPTY,
        password: Secret::EMPTY,
    };

    fn new(enabled: bool, server: &CStr, topic: &CStr) -> Result<Self, &'static CStr> {
        let mut settings = Self::EMPTY;
        settings.enabled = enabled;
        if !server.is_empty() || enabled {
            let server = normalized_server(server).ok_or(BAD_SERVER)?;
            set(&mut settings.server, server);
            // The syntax rules preserve the configured path and disallow credentials,
            // query strings and fragments. Check that Curl also sees an actual host.
            if Url::parse(text(&settings.server), DISALLOW_USER)
                .and_then(|url| url.part(Part::Host))
                .is_none_or(|host| host.as_ref().is_empty())
            {
                return Err(BAD_SERVER);
            }
        }
        if (!topic.is_empty() || enabled) && !valid_topic(topic) {
            return Err(BAD_TOPIC);
        }
        set(&mut settings.topic, topic.to_bytes());
        Ok(settings)
    }

    fn target(&self) -> bool {
        self.server[0] != 0 && self.topic[0] != 0
    }

    fn unconfigured(&self) -> bool {
        !self.enabled
            && self.server[0] == 0
            && self.topic[0] == 0
            && self.username.text().is_empty()
            && self.password.text().is_empty()
    }
}

fn printable(value: &CStr, max: usize) -> bool {
    let bytes = value.to_bytes();
    bytes.len() <= max && bytes.iter().all(|&byte| byte >= 32 && byte != 127)
}

fn normalized_server(value: &CStr) -> Option<&[u8]> {
    if !printable(value, SERVER_CAP - 1) {
        return None;
    }
    let raw = value.to_bytes();
    let suffix = raw
        .strip_prefix(b"https://")
        .or_else(|| raw.strip_prefix(b"http://"))?;
    let end = raw.iter().rposition(|&byte| byte != b'/')? + 1;
    let scheme_size = raw.len() - suffix.len();
    let host_and_path = raw.get(scheme_size..end)?;
    if host_and_path.is_empty()
        || host_and_path.starts_with(b"/")
        || host_and_path
            .iter()
            .any(|&byte| matches!(byte, b' ' | b'?' | b'#' | b'@' | b'\\'))
    {
        return None;
    }
    Some(&raw[..end])
}

fn valid_topic(value: &CStr) -> bool {
    let bytes = value.to_bytes();
    (1..TOPIC_CAP).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn persist(dir: RawFd, settings: &Settings) -> io::Result<()> {
    if settings.unconfigured() {
        return private_state::remove(dir, FILE);
    }
    let raw = unsafe { json::cJSON_CreateObject() };
    let document = Document::new(Request(raw), SECRET_FIELDS);
    let complete = unsafe {
        !json::cJSON_AddNumberToObject(raw, c"schema".as_ptr(), 1.0).is_null()
            && !json::cJSON_AddBoolToObject(raw, c"enabled".as_ptr(), settings.enabled.into())
                .is_null()
    };
    if !complete {
        return Err(ErrorKind::OutOfMemory.into());
    }
    for (key, value) in [
        (c"server", text(&settings.server)),
        (c"topic", text(&settings.topic)),
        (c"username", settings.username.text()),
        (c"password", settings.password.text()),
    ] {
        if unsafe { json::cJSON_AddStringToObject(raw, key.as_ptr(), value.as_ptr()) }.is_null() {
            return Err(ErrorKind::OutOfMemory.into());
        }
    }
    private_state::save(dir, FILE, "ntfy", document)
}

fn stored(dir: RawFd) -> Option<Settings> {
    let document = private_state::load::<2048>(dir, FILE, SECRET_FIELDS)?;
    let input = &document.input;
    let schema = unsafe { json_int(input.0, c"schema".as_ptr()) };
    if schema != 1 {
        return None;
    }
    let enabled = unsafe { json::cJSON_IsTrue(input.field(c"enabled")) } != 0;
    let username = input.text(c"username");
    let password = input.text(c"password");
    if !printable(username, SECRET_CAP - 1) || !printable(password, SECRET_CAP - 1) {
        return None;
    }
    let mut settings = Settings::new(enabled, input.text(c"server"), input.text(c"topic")).ok()?;
    settings.username.replace(username.to_bytes());
    settings.password.replace(password.to_bytes());
    Some(settings)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Done,
    Failed,
    Update,
}

struct Message {
    text: [c_char; 512],
    kind: Kind,
}

struct Sender {
    settings: Settings,
    queue: VecDeque<Message>,
    thread: Option<JoinHandle<()>>,
}

static SENDER: Mutex<Sender> = Mutex::new(Sender {
    settings: Settings::EMPTY,
    queue: VecDeque::new(),
    thread: None,
});
static WAKE: Condvar = Condvar::new();
static STOPPING: AtomicBool = AtomicBool::new(false);

fn enqueue(queue: &mut VecDeque<Message>, message: Message) {
    if queue.len() == QUEUE_CAP {
        queue.pop_front();
    }
    queue.push_back(message);
}

fn post(settings: &Settings, message: &CStr, kind: Kind, cancel: Option<&AtomicBool>) -> c_long {
    let mut address = Vec::from(text(&settings.server).to_bytes());
    address.push(b'/');
    address.extend_from_slice(text(&settings.topic).to_bytes());
    let Ok(address) = CString::new(address) else {
        return 0;
    };
    let mut agent = Vec::from(b"OrbitStore/".as_slice());
    agent.extend_from_slice(running_version().to_bytes());
    let Ok(agent) = CString::new(agent) else {
        return 0;
    };
    let tags = match kind {
        Kind::Done => c"Tags: white_check_mark",
        Kind::Failed => c"Tags: warning",
        Kind::Update => c"Tags: arrow_up",
    };
    let headers = [c"Title: Orbit Store", tags, c"Priority: high"];
    let headers = if matches!(kind, Kind::Failed) {
        &headers[..]
    } else {
        &headers[..2]
    };
    let password = settings.password.text();
    let credentials = (!password.is_empty()).then_some((settings.username.text(), password));
    post_notification(&address, message, &agent, headers, credentials, cancel)
}

fn test_outcome(status: c_long) -> Result<(), &'static CStr> {
    match status {
        200..=299 => Ok(()),
        0 => Err(UNREACHABLE),
        401 | 403 => Err(REJECTED_AUTH),
        429 => Err(THROTTLED),
        _ => Err(REFUSED),
    }
}

fn run() {
    loop {
        let (message, settings) = {
            let sender = SENDER.lock().unwrap_or_else(PoisonError::into_inner);
            let mut sender = WAKE
                .wait_while(sender, |sender| {
                    sender.queue.is_empty() && !STOPPING.load(Ordering::SeqCst)
                })
                .unwrap_or_else(PoisonError::into_inner);
            if STOPPING.load(Ordering::SeqCst) {
                return;
            }
            let message = sender
                .queue
                .pop_front()
                .expect("sender woke with a queued message");
            (message, sender.settings.clone())
        };
        // A failed notification is dropped instead of delaying the messages behind it.
        if settings.enabled && settings.target() {
            post(
                &settings,
                text(&message.text),
                message.kind,
                Some(&STOPPING),
            );
        }
    }
}

type Failure = (c_int, &'static CStr);

fn configure(input: *const Json) -> Result<(), Failure> {
    let field = |key: &CStr| unsafe { json::cJSON_GetObjectItemCaseSensitive(input, key.as_ptr()) };
    let value = |key: &CStr| unsafe { json::text(input, key) };
    let enabled = field(c"enabled");
    let auth = field(c"auth");
    let is_true = |field| unsafe { json::cJSON_IsTrue(field) } != 0;
    let is_bool = |field| is_true(field) || unsafe { json::cJSON_IsFalse(field) } != 0;
    if !is_bool(enabled) || (!auth.is_null() && !is_bool(auth)) {
        return Err((400, BAD_SETTINGS));
    }
    let mut next = Settings::new(is_true(enabled), value(c"server"), value(c"topic"))
        .map_err(|error| (400, error))?;
    let username = value(c"username");
    let password = value(c"password");
    let auth = is_true(auth);
    if auth
        && (!printable(username, SECRET_CAP - 1)
            || !printable(password, SECRET_CAP - 1)
            || username.to_bytes().contains(&b':'))
    {
        return Err((400, BAD_AUTH));
    }
    let mut sender = SENDER.lock().unwrap_or_else(PoisonError::into_inner);
    if auth {
        next.username.replace(username.to_bytes());
        if !password.is_empty() {
            next.password.replace(password.to_bytes());
        } else if username == sender.settings.username.text() {
            next.password
                .replace(sender.settings.password.text().to_bytes());
        }
        if next.password.text().is_empty() {
            return Err((400, MISSING_PASSWORD));
        }
    }
    persist(unsafe { orbit_state_dir() }, &next).map_err(|_| (503, SAVE_FAILED))?;
    sender.settings = next;
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn ntfy_load() {
    if let Some(settings) = stored(unsafe { orbit_state_dir() }) {
        SENDER
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .settings = settings;
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn ntfy_enabled() -> bool {
    SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .settings
        .enabled
}

#[unsafe(no_mangle)]
extern "C" fn ntfy_status() -> *mut Json {
    let sender = SENDER.lock().unwrap_or_else(PoisonError::into_inner);
    let settings = &sender.settings;
    let object = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::cJSON_AddBoolToObject(object, c"enabled".as_ptr(), settings.enabled.into());
        json::add_text(object, c"server", text(&settings.server));
        json::add_text(object, c"topic", text(&settings.topic));
        json::add_text(object, c"username", settings.username.text());
        json::cJSON_AddBoolToObject(
            object,
            c"hasPassword".as_ptr(),
            (!settings.password.text().is_empty()).into(),
        );
    }
    object
}

#[unsafe(no_mangle)]
unsafe extern "C" fn ntfy_configure(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    match configure(input) {
        Ok(()) => 200,
        Err((status, message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            status
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn ntfy_test(
    message: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let settings = SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .settings
        .clone();
    let failure = if settings.target() {
        let message = unsafe { CStr::from_ptr(message) };
        test_outcome(post(&settings, message, Kind::Done, None)).map_err(|reason| (502, reason))
    } else {
        Err((409, MISSING_SERVER))
    };
    match failure {
        Ok(()) => 200,
        Err((status, message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            status
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn ntfy_send(message: *const c_char, kind: Kind) {
    let mut sender = SENDER.lock().unwrap_or_else(PoisonError::into_inner);
    if !sender.settings.enabled || STOPPING.load(Ordering::SeqCst) {
        return;
    }
    if sender.thread.is_none() {
        sender.thread = thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(run)
            .ok();
    }
    let message = unsafe { CStr::from_ptr(message) };
    let mut item = Message {
        kind,
        text: [0; 512],
    };
    set(&mut item.text, message.to_bytes());
    enqueue(&mut sender.queue, item);
    WAKE.notify_one();
}

#[unsafe(no_mangle)]
extern "C" fn ntfy_stop() {
    let thread = {
        let mut sender = SENDER.lock().unwrap_or_else(PoisonError::into_inner);
        STOPPING.store(true, Ordering::SeqCst);
        WAKE.notify_one();
        sender.thread.take()
    };
    if let Some(thread) = thread {
        let _ = thread.join();
    }
    let mut sender = SENDER.lock().unwrap_or_else(PoisonError::into_inner);
    sender.queue.clear();
    sender.settings = Settings::EMPTY;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_topic_and_server_syntax() {
        assert_eq!(
            normalized_server(c"http://127.0.0.1:80/path///"),
            Some(b"http://127.0.0.1:80/path".as_slice())
        );
        assert_eq!(
            normalized_server(c"https://[::1]/"),
            Some(b"https://[::1]".as_slice())
        );
        for invalid in [
            c"https://",
            c"https:///wrong",
            c"https://localhost/a?b",
            c"http://user@localhost",
            c"http://localhost/a\\b",
            c"http://localhost/#a",
        ] {
            assert!(normalized_server(invalid).is_none());
        }
        assert!(valid_topic(c"Orbit_Store-123"));
        assert!(!valid_topic(c""));
        assert!(!valid_topic(c"topic/path"));
        assert!(!valid_topic(c"é"));
    }

    #[test]
    fn maps_ntfy_test_statuses() {
        assert_eq!(test_outcome(201), Ok(()));
        assert_eq!(test_outcome(0), Err(UNREACHABLE));
        assert_eq!(test_outcome(403), Err(REJECTED_AUTH));
        assert_eq!(test_outcome(429), Err(THROTTLED));
        assert_eq!(test_outcome(302), Err(REFUSED));
    }

    #[test]
    fn full_queue_drops_the_oldest_and_keeps_delivery_order() {
        let mut queue = VecDeque::new();
        for index in 0..QUEUE_CAP + 2 {
            let mut text = [0; 512];
            text[0] = index as c_char;
            enqueue(
                &mut queue,
                Message {
                    text,
                    kind: Kind::Done,
                },
            );
        }
        assert_eq!(queue.len(), QUEUE_CAP);
        assert_eq!(
            queue
                .into_iter()
                .map(|message| message.text[0] as usize)
                .collect::<Vec<_>>(),
            (2..QUEUE_CAP + 2).collect::<Vec<_>>(),
        );
    }
}
