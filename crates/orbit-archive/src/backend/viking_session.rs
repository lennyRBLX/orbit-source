use std::{
    borrow::Cow,
    ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void},
    os::unix::ffi::OsStrExt,
    ptr, slice,
    sync::{Mutex, PoisonError},
};

use super::{
    browser_match::selected_url,
    library_verify::cancelled,
    private_state::Secret,
    public_feed::{loopback_url, running_version},
    release::{Release, set, text},
    transfer_curl::{
        Easy, PageCallbacks, cookie_record, copy_scoped_cookies, enable_cookie_engine,
    },
    viking_cookies::viking_read_cookies,
};

const PASS_CAP: usize = 257;
const PAGE_CAP: usize = 192 * 1024;
const URL_CAP: usize = 2048;
const SHELL: c_uint = 1;
const DIALOG: c_uint = 2;
const PASS: c_uint = 3;

unsafe extern "C" {
    fn OPENSSL_cleanse(data: *mut c_void, size: usize);
    fn orbit_backend_test_mode() -> bool;
    fn probe_browser_user() -> c_int;
    fn viking_pass_value(output: *mut c_char, capacity: usize) -> bool;
    fn viking_pass_note(value: *const c_char, state: c_uint);
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn remote_download_html_missing(status: c_long, html: *const c_char, challenge: bool) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Unknown = 0,
    SignedOut = 1,
    SignedIn = 2,
}

impl State {
    fn text(self) -> &'static CStr {
        match self {
            Self::Unknown => c"unknown",
            Self::SignedOut => c"signed-out",
            Self::SignedIn => c"signed-in",
        }
    }
}

fn space(byte: &u8) -> bool {
    matches!(byte, b' ' | 9..=13)
}

fn prefix(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn attribute<'a>(tag: &'a [u8], key: &[u8], cap: usize) -> Option<&'a [u8]> {
    let mut rest = tag;
    while let Some(at) = rest.iter().position(space) {
        rest = &rest[at..];
        let start = rest.iter().position(|byte| !space(byte))?;
        rest = &rest[start..];
        let length = rest
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            .count();
        let name = &rest[..length];
        rest = &rest[length..];
        let equals = rest.iter().position(|byte| !space(byte))?;
        let (&symbol, remaining) = rest[equals..].split_first()?;
        rest = remaining;
        if symbol != b'=' {
            continue;
        }
        let value = rest.iter().position(|byte| !space(byte))?;
        rest = &rest[value..];
        let (&quote, quoted) = rest.split_first()?;
        if !matches!(quote, b'\'' | b'"') {
            continue;
        }
        let end = quoted.iter().position(|&byte| byte == quote)?;
        if name.eq_ignore_ascii_case(key) {
            return (end < cap).then_some(&quoted[..end]);
        }
        rest = &quoted[end + 1..];
    }
    None
}

fn is_tag(tag: &[u8], name: &[u8]) -> bool {
    prefix(tag, name) && tag.get(name.len()).is_some_and(space)
}

fn page_state(mut html: &[u8]) -> State {
    let mut login = false;
    let mut logout = false;
    let mut user = None;
    while let Some(open) = html.iter().position(|&byte| byte == b'<') {
        let Some(close) = html[open..].iter().position(|&byte| byte == b'>') else {
            break;
        };
        let tag = &html[open..open + close];
        html = &html[open + close + 1..];
        if is_tag(tag, b"<input")
            && attribute(tag, b"id", 64) == Some(b"user")
            && attribute(tag, b"name", 64) == Some(b"user")
            && attribute(tag, b"type", 32)
                .is_some_and(|value| value.eq_ignore_ascii_case(b"hidden"))
        {
            if user.is_some() {
                return State::Unknown;
            }
            let Some(value) = attribute(tag, b"value", PASS_CAP) else {
                return State::Unknown;
            };
            user = Some(value);
        }
        if is_tag(tag, b"<a") {
            match attribute(tag, b"href", 256) {
                Some(b"/login" | b"https://vikingfile.com/login") => login = true,
                Some(b"/logout" | b"https://vikingfile.com/logout") => logout = true,
                _ => {}
            }
        }
    }
    match user {
        Some([]) if login => State::SignedOut,
        Some(value)
            if value.len() >= 8
                && !login
                && logout
                && value
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) =>
        {
            State::SignedIn
        }
        _ => State::Unknown,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_page_state(page: *const c_char) -> c_uint {
    if page.is_null() {
        return State::Unknown as c_uint;
    }
    page_state(unsafe { CStr::from_ptr(page) }.to_bytes()) as c_uint
}

#[derive(Clone, Copy)]
struct Cached {
    user: c_int,
    state: State,
    checked: libc::time_t,
}

static CACHE: Mutex<[Cached; 2]> = Mutex::new(
    [Cached {
        user: 0,
        state: State::Unknown,
        checked: 0,
    }; 2],
);

fn now() -> libc::time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

fn remember(native: bool, user: c_int, state: State) {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)[usize::from(native)] = Cached {
        user,
        state,
        checked: now(),
    };
}

#[unsafe(no_mangle)]
extern "C" fn viking_cached_state(native: bool) -> *const c_char {
    let saved = CACHE.lock().unwrap_or_else(PoisonError::into_inner)[usize::from(native)];
    if saved.state == State::Unknown
        || now().saturating_sub(saved.checked) >= 300
        || (!unsafe { orbit_backend_test_mode() } && saved.user != unsafe { probe_browser_user() })
    {
        State::Unknown.text().as_ptr()
    } else {
        saved.state.text().as_ptr()
    }
}

fn env(name: &str) -> Option<CString> {
    std::env::var_os(name).and_then(|value| CString::new(value.as_bytes()).ok())
}

fn origin(test: bool) -> Option<(Cow<'static, CStr>, &'static CStr)> {
    if test {
        let fixture = env("ORBIT_TEST_VIKING_ORIGIN")?;
        loopback_url(&fixture).then_some((Cow::Owned(fixture), c"http"))
    } else {
        Some((Cow::Borrowed(c"https://vikingfile.com"), c"https"))
    }
}

fn browser_user(test: bool) -> c_int {
    if test {
        1
    } else {
        unsafe { probe_browser_user() }
    }
}

fn browser_session(native: bool, user: c_int, test: bool) -> Option<Easy> {
    if user < 0 {
        return None;
    }
    let path = if test {
        env("ORBIT_TEST_VIKING_COOKIES")?
    } else {
        let folder = if native {
            "common_dialog/webbrowser"
        } else {
            "shell"
        };
        CString::new(format!(
            "/user/home/{user:08x}/webkit/{folder}/NKCookie.jar.db"
        ))
        .ok()?
    };
    if path.count_bytes() >= 256 {
        return None;
    }
    let easy = Easy::empty()?;
    unsafe { enable_cookie_engine(easy.ptr()) };
    unsafe { viking_read_cookies(easy.ptr(), path.as_ptr(), now()) }.then_some(easy)
}

fn pass_session(value: &CStr, test: bool) -> Option<Easy> {
    let domain = if test {
        b"127.0.0.1\tFALSE\t/\tFALSE\t0\tPHPSESSID\t".as_slice()
    } else {
        b"vikingfile.com\tFALSE\t/\tTRUE\t0\tPHPSESSID\t"
    };
    let mut line = Secret::<{ PASS_CAP + 96 }>::EMPTY;
    let length = domain.len().checked_add(value.count_bytes())?;
    if length >= line.0.len() {
        return None;
    }
    line.0[..domain.len()].copy_from_slice(domain);
    line.0[domain.len()..length].copy_from_slice(value.to_bytes());
    let easy = Easy::empty()?;
    unsafe { enable_cookie_engine(easy.ptr()) && cookie_record(easy.ptr(), line.text()) }
        .then_some(easy)
}

fn saved_pass(value: &mut Secret<PASS_CAP>, test: bool) -> Option<Easy> {
    if unsafe { viking_pass_value(value.0.as_mut_ptr().cast(), value.0.len()) } {
        pass_session(value.text(), test)
    } else {
        None
    }
}

fn bind_browser(release: &mut Release, native: bool, user: c_int) {
    release.viking_context = if native { DIALOG } else { SHELL };
    release.viking_user = user;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_download_context(release: *mut Release, native: bool) {
    let release = unsafe { &mut *release };
    if text(&release.source) == c"vikingfile" && release.viking_context != PASS {
        bind_browser(
            release,
            native,
            browser_user(unsafe { orbit_backend_test_mode() }),
        );
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_apply_download(curl: *mut c_void, release: *const Release) -> bool {
    let release = unsafe { &*release };
    if release.viking_context == 0 || text(&release.source) != c"vikingfile" {
        return true;
    }
    let test = unsafe { orbit_backend_test_mode() };
    let source = if release.viking_context == PASS {
        let mut value = Secret::EMPTY;
        saved_pass(&mut value, test)
    } else {
        let user = browser_user(test);
        if user == release.viking_user {
            browser_session(release.viking_context == DIALOG, user, test)
        } else {
            None
        }
    };
    source.is_some_and(|source| unsafe { copy_scoped_cookies(&source, curl) })
        || !release.viking_authenticated
}

struct Page {
    bytes: Vec<u8>,
    location: Secret<URL_CAP>,
    content_type: Secret<128>,
    status: c_long,
    challenge: bool,
    cancel: *const c_void,
}

impl Page {
    fn new(cancel: *const c_void) -> Self {
        Self {
            bytes: Vec::new(),
            location: Secret::EMPTY,
            content_type: Secret::EMPTY,
            status: 0,
            challenge: false,
            cancel,
        }
    }

    fn html(&self) -> Option<&CStr> {
        CStr::from_bytes_until_nul(&self.bytes).ok()
    }

    fn content_allowed(&self) -> bool {
        let content_type = self.content_type.text().to_bytes();
        prefix(content_type, b"text/html") || prefix(content_type, b"text/plain")
    }

    fn header(&mut self, line: &[u8]) -> bool {
        if line.len() > 8192 {
            return false;
        }
        if let Some(value) = header_value(line, b"cf-mitigated:") {
            self.challenge = prefix(value, b"challenge");
        }
        if let Some(value) = header_value(line, b"location:") {
            return store_header(&mut self.location, value);
        }
        if let Some(value) = header_value(line, b"content-type:") {
            return store_header(&mut self.content_type, value);
        }
        true
    }

    fn collect(&mut self, bytes: &[u8]) -> bool {
        if !self.content_allowed() || bytes.len() > PAGE_CAP - self.bytes.len() {
            return false;
        }
        // Reserve once so growing a page never abandons copies of credential-bearing HTML.
        if self.bytes.is_empty() && self.bytes.try_reserve_exact(PAGE_CAP + 1).is_err() {
            return false;
        }
        self.bytes.extend_from_slice(bytes);
        true
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        if !self.bytes.is_empty() {
            unsafe { OPENSSL_cleanse(self.bytes.as_mut_ptr().cast(), self.bytes.len()) };
        }
    }
}

fn header_value<'a>(line: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    if line.len() <= name.len() || !prefix(line, name) {
        return None;
    }
    let value = &line[name.len()..];
    let start = value
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n' | b' '))
        .map_or(start, |end| (end + 1).max(start));
    Some(&value[start..end])
}

fn store_header<const N: usize>(output: &mut Secret<N>, value: &[u8]) -> bool {
    if !output.text().is_empty() || value.len() >= N {
        return false;
    }
    output.replace(value);
    true
}

unsafe extern "C" fn header(
    bytes: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let Some(length) = size
        .checked_mul(count)
        .filter(|&length| length != 0 && length <= 8192)
    else {
        return 0;
    };
    let page = unsafe { &mut *context.cast::<Page>() };
    if page.header(unsafe { slice::from_raw_parts(bytes.cast(), length) }) {
        length
    } else {
        0
    }
}

unsafe extern "C" fn body(
    bytes: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let Some(length) = size
        .checked_mul(count)
        .filter(|&length| length != 0 && length <= PAGE_CAP)
    else {
        return 0;
    };
    let page = unsafe { &mut *context.cast::<Page>() };
    if page.collect(unsafe { slice::from_raw_parts(bytes.cast(), length) }) {
        length
    } else {
        0
    }
}

unsafe extern "C" fn progress(context: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    let page = unsafe { &*context.cast::<Page>() };
    c_int::from(unsafe { cancelled(page.cancel) })
}

fn request(curl: &Easy, path: &CStr, page: &mut Page, test: bool) -> bool {
    let Some((origin, protocol)) = origin(test) else {
        return false;
    };
    let mut url = origin.to_bytes().to_vec();
    url.extend_from_slice(path.to_bytes());
    if url.len() >= URL_CAP {
        return false;
    }
    let url = CString::new(url).expect("URL composed from C strings");
    let mut agent = b"Mozilla/5.0 OrbitStore/".to_vec();
    agent.extend_from_slice(running_version().to_bytes());
    let agent = CString::new(agent).expect("version contains no NUL");
    let (code, status) = unsafe {
        curl.viking_page(
            &url,
            protocol,
            &agent,
            PageCallbacks {
                header,
                body,
                progress,
            },
            ptr::from_mut(page).cast(),
        )
    };
    page.status = status;
    if !page.bytes.is_empty() {
        page.bytes.push(0);
    }
    const CURLE_WRITE_ERROR: c_uint = 23;
    code == 0
        || (code == CURLE_WRITE_ERROR
            && (300..400).contains(&status)
            && !page.location.text().is_empty())
}

fn check(curl: &Easy, cancel: *const c_void, test: bool) -> State {
    let mut page = Page::new(cancel);
    if request(curl, c"/", &mut page, test)
        && page.status == 200
        && let Some(html) = page.html()
    {
        page_state(html.to_bytes())
    } else {
        State::Unknown
    }
}

#[unsafe(no_mangle)]
extern "C" fn viking_check_session(native: bool, cancel: *mut c_void) -> c_uint {
    let test = unsafe { orbit_backend_test_mode() };
    let user = browser_user(test);
    let state = browser_session(native, user, test)
        .map_or(State::Unknown, |session| check(&session, cancel, test));
    remember(native, user, state);
    state as c_uint
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_pass_probe(value: *const c_char, cancel: *mut c_void) -> c_uint {
    if value.is_null() {
        return State::Unknown as c_uint;
    }
    let value = unsafe { CStr::from_ptr(value) };
    if value.is_empty() {
        return State::Unknown as c_uint;
    }
    let test = unsafe { orbit_backend_test_mode() };
    pass_session(value, test).map_or(State::Unknown, |session| check(&session, cancel, test))
        as c_uint
}

fn split_file_path(url: &CStr) -> Option<&[u8]> {
    let bytes = url.to_bytes();
    let first = bytes.windows(3).position(|part| part == b"/f/")?;
    let path = &bytes[first..];
    (path.len() == 13).then_some(path)
}

fn challenged(html: &[u8]) -> bool {
    [
        b"cf-turnstile".as_slice(),
        b"captcha-download",
        b"/cdn-cgi/challenge-platform/",
    ]
    .iter()
    .any(|needle| {
        html.windows(needle.len())
            .any(|text| text.eq_ignore_ascii_case(needle))
    })
}

fn set_redirect(release: &mut Release, location: &CStr, test: bool) -> bool {
    let mut target = Secret::<URL_CAP>::EMPTY;
    let location = location.to_bytes();
    if location.starts_with(b"/") && !location.starts_with(b"//") {
        let Some((origin, _)) = origin(test) else {
            return false;
        };
        let base = origin.to_bytes();
        let start = base.len().min(URL_CAP - 1);
        target.0[..start].copy_from_slice(&base[..start]);
        let count = location.len().min(URL_CAP - start - 1);
        target.0[start..start + count].copy_from_slice(&location[..count]);
    } else {
        target.replace(&location[..location.len().min(URL_CAP - 1)]);
    }
    if unsafe { provider_capture_url(release, target.text().as_ptr()) } {
        set(&mut release.url, target.text().to_bytes());
        true
    } else {
        false
    }
}

fn capture(release: &mut Release, page: &Page, test: bool) -> bool {
    if matches!(page.status, 301 | 302 | 303 | 307 | 308) {
        return set_redirect(release, page.location.text(), test);
    }
    if page.status != 200 {
        return false;
    }
    let Some(html) = page.html() else {
        return false;
    };
    if challenged(html.to_bytes()) || page_state(html.to_bytes()) == State::SignedOut {
        return false;
    }
    let Some(matched) = selected_url(release, &page.bytes, |_| false) else {
        return false;
    };
    set(&mut release.url, matched.text().to_bytes());
    true
}

fn authorized_handle(
    release: &mut Release,
    native: bool,
    cancel: *const c_void,
    test: bool,
) -> Option<(Easy, State)> {
    {
        let mut value = Secret::EMPTY;
        if let Some(session) = saved_pass(&mut value, test) {
            let state = check(&session, cancel, test);
            unsafe { viking_pass_note(value.text().as_ptr(), state as c_uint) };
            if state == State::SignedIn {
                release.viking_context = PASS;
                release.viking_user = -1;
                return Some((session, state));
            }
        }
    }
    let user = browser_user(test);
    let session = browser_session(native, user, test)?;
    let state = check(&session, cancel, test);
    // The resume is pinned to the same user whose cookie database was read.
    bind_browser(release, native, user);
    remember(native, user, state);
    Some((session, state))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn viking_resolve_download(
    release: *mut Release,
    native: bool,
    cancel: *mut c_void,
    missing: *mut bool,
) -> bool {
    unsafe { missing.write(false) };
    let release = unsafe { &mut *release };
    if text(&release.source) != c"vikingfile"
        || !unsafe { provider_browser_supported(ptr::from_ref(release).cast()) }
    {
        return false;
    }
    let Some(path) = split_file_path(text(&release.browser_url)) else {
        return false;
    };
    let path = CString::new(path).expect("validated file URL");
    let test = unsafe { orbit_backend_test_mode() };
    let Some((session, status)) = authorized_handle(release, native, cancel, test) else {
        return false;
    };
    release.viking_authenticated = status == State::SignedIn;
    if status != State::SignedIn || unsafe { cancelled(cancel) } {
        return false;
    }
    let mut page = Page::new(cancel);
    let fetched = request(&session, &path, &mut page, test);
    let mut unavailable = false;
    if !unsafe { cancelled(cancel) } {
        let html = if fetched { page.html() } else { None };
        unavailable = unsafe {
            remote_download_html_missing(
                page.status,
                html.map_or(ptr::null(), CStr::as_ptr),
                page.challenge,
            )
        };
        unsafe { missing.write(unavailable) };
    }
    fetched && !unavailable && capture(release, &page, test) && !unsafe { cancelled(cancel) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_one_authentication_marker_and_matching_sign_in_links() {
        let valid = br#"<INPUT name='user' id = 'user' TYPE="HIDDEN" value='fixture-account'><a href='/logout'>"#;
        assert_eq!(page_state(valid), State::SignedIn);
        assert_eq!(
            page_state(&[valid.as_slice(), valid.as_slice()].concat()),
            State::Unknown
        );
        assert_eq!(
            page_state(&[valid.as_slice(), br#"<a href='/login'>"#.as_slice()].concat()),
            State::Unknown
        );
        assert_eq!(page_state(br#"<input id=user name='user' type='hidden' value='fixture-user'><a href='/logout'>"#), State::Unknown);
        assert_eq!(page_state(br#"<input id='user' name='user' type='hidden' value=''><a href='https://vikingfile.com/login'>"#), State::SignedOut);
    }

    #[test]
    fn bounds_protocol_metadata_and_detects_case_insensitive_challenges() {
        assert_eq!(
            header_value(b"LOCATION:\t /f/abcdefghij \r\n", b"location:"),
            Some(b"/f/abcdefghij".as_slice())
        );
        assert_eq!(
            header_value(b"Content-Type:\r\n", b"content-type:"),
            Some(b"".as_slice())
        );
        assert_eq!(header_value(b"Warning: other", b"location:"), None);
        assert_eq!(
            split_file_path(c"https://vikingfile.com/f/abcdefghij"),
            Some(b"/f/abcdefghij".as_slice())
        );
        assert_eq!(
            split_file_path(c"https://vikingfile.com/f/abcdefghij?extra"),
            None
        );
        assert!(challenged(b"<div class='CF-TURNSTILE'>"));
        assert!(challenged(b"/CDN-CGI/Challenge-Platform/"));
        assert!(!challenged(b"a regular file page"));
    }
}
