//! Archive.org sign-in and scoped sessions for login-only downloads.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_void},
    io,
    os::fd::RawFd,
    ptr,
    sync::{Mutex, PoisonError},
};

use super::{
    extract::copy_text,
    http_response::Request,
    json::{self, Json},
    private_state::{self, Document, Secret, scrub_fields},
    public_feed::{loopback_url, running_version},
    release::{set, text},
    transfer_curl::{archive_request, cookie_record, enable_cookie_engine},
};

const FILE: &CStr = c"archive-account.json";
const COOKIE_CAP: usize = 1024;
const NAME_CAP: usize = 96;
const REPLY_MAX: usize = 64 * 1024;
const VAULT_FIELDS: &[&CStr] = &[c"user", c"sig"];
const COOKIE_FIELDS: &[&CStr] = &[c"logged-in-user", c"logged-in-sig"];
const UNREACHABLE: &CStr = /* i18n */
    c"Orbit couldn't reach Archive.org. Check your connection and try again.";
const UNEXPECTED: &CStr = /* i18n */ c"Archive.org sent an unexpected reply. Try again later.";
const FORM_TOO_LARGE: &CStr = /* i18n */
    c"Use an email of up to 254 characters and a password of up to 256.";
const REJECTED: &CStr = /* i18n */ c"Archive.org didn't accept this email or password.";
const BAD_ACCOUNT: &CStr = /* i18n */
    c"Archive.org couldn't sign in this account. Check it on archive.org.";
const WAIT: &CStr = /* i18n */ c"Wait for the Archive.org sign-in to finish.";
const REMOVE_FAILED: &CStr = /* i18n */ c"Could not remove the saved Archive.org sign-in.";
const BAD_ACTION: &CStr = /* i18n */ c"Choose sign-in or sign-out.";
const BAD_EMAIL: &CStr = /* i18n */ c"Enter the email address of your Archive.org account.";
const BAD_PASSWORD: &CStr = /* i18n */ c"Enter your Archive.org password.";
const BUSY: &CStr = /* i18n */ c"An Archive.org sign-in is already running.";
const SAVE_FAILED: &CStr = /* i18n */
    c"Could not save the Archive.org sign-in on this console.";
const TAKEN_DOWN: &CStr = /* i18n */
    c"Archive.org has taken this game down. Choose another source.";
const DENIED: &CStr = /* i18n */ c"Archive.org didn't allow this file for your account. Sign in to Archive.org again in App settings, or choose another source.";
const REQUIRED: &CStr = /* i18n */ c"This file needs an Archive.org account. Sign in to Archive.org in App settings, then retry.";

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
    fn orbit_state_dir() -> RawFd;
    fn json_int(input: *const Json, key: *const c_char) -> i64;
}

struct Session {
    user: Secret<COOKIE_CAP>,
    sig: Secret<COOKIE_CAP>,
    name: [c_char; NAME_CAP],
}

impl Session {
    fn new(user: &CStr, sig: &CStr, name: &CStr) -> Option<Self> {
        let mut session = Self {
            user: Secret::EMPTY,
            sig: Secret::EMPTY,
            name: [0; NAME_CAP],
        };
        session.user.replace(cookie_value(user)?);
        session.sig.replace(cookie_value(sig)?);
        if text_ok(name, 0, NAME_CAP - 1, true) {
            set(&mut session.name, name.to_bytes());
        }
        Some(session)
    }

    fn save(&self, dir: RawFd) -> io::Result<()> {
        let object = unsafe { json::cJSON_CreateObject() };
        let document = Document::new(Request(object), VAULT_FIELDS);
        if unsafe { json::cJSON_AddNumberToObject(object, c"schema".as_ptr(), 1.0) }.is_null() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        for (key, value) in [
            (c"user", self.user.text()),
            (c"sig", self.sig.text()),
            (c"name", text(&self.name)),
        ] {
            if unsafe { json::cJSON_AddStringToObject(object, key.as_ptr(), value.as_ptr()) }
                .is_null()
            {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
        }
        private_state::save(dir, FILE, "archive-account", document)
    }
}

struct Account {
    busy: bool,
    session: Option<Session>,
}

static ACCOUNT: Mutex<Account> = Mutex::new(Account {
    busy: false,
    session: None,
});

fn text_ok(value: &CStr, min: usize, max: usize, spaces: bool) -> bool {
    let bytes = value.to_bytes();
    (min..=max).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&byte| byte >= 32 && byte != 127 && (spaces || byte != b' '))
}

fn cookie_value(raw: &CStr) -> Option<&[u8]> {
    let value = raw.to_bytes().split(|&byte| byte == b';').next()?;
    let end = value.iter().rposition(|&byte| byte != b' ')? + 1;
    let value = &value[..end];
    if value.len() >= COOKIE_CAP
        || !value
            .iter()
            .all(|&byte| (0x21..=0x7e).contains(&byte) && !matches!(byte, b'"' | b',' | b'\\'))
    {
        return None;
    }
    Some(value)
}

#[unsafe(no_mangle)]
extern "C" fn archive_account_load() {
    let Some(document) =
        private_state::load::<4096>(unsafe { orbit_state_dir() }, FILE, VAULT_FIELDS)
    else {
        return;
    };
    let input = &document.input;
    let schema = unsafe { json_int(input.0, c"schema".as_ptr()) };
    let session = if schema == 1 {
        Session::new(input.text(c"user"), input.text(c"sig"), input.text(c"name"))
    } else {
        None
    };
    ACCOUNT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .session = session;
}

#[unsafe(no_mangle)]
extern "C" fn archive_account_clear() {
    let mut account = ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner);
    account.session = None;
    account.busy = false;
}

#[unsafe(no_mangle)]
extern "C" fn archive_account_signed_in() -> bool {
    ACCOUNT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .session
        .is_some()
}

#[unsafe(no_mangle)]
extern "C" fn archive_account_status() -> *mut Json {
    let account = ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner);
    let object = unsafe { json::cJSON_CreateObject() };
    let name = account
        .session
        .as_ref()
        .map_or(c"", |session| text(&session.name));
    unsafe {
        json::cJSON_AddBoolToObject(
            object,
            c"signedIn".as_ptr(),
            account.session.is_some().into(),
        );
        json::add_text(object, c"name", name);
        json::cJSON_AddBoolToObject(object, c"busy".as_ptr(), account.busy.into());
    }
    object
}

fn base() -> Option<(CString, &'static CStr)> {
    if !unsafe { orbit_backend_test_mode() } {
        return Some((c"https://archive.org".to_owned(), c"https"));
    }
    let base = unsafe { libc::getenv(c"ORBIT_TEST_ARCHIVE_URL".as_ptr()) };
    if base.is_null() {
        return None;
    }
    let base = unsafe { CStr::from_ptr(base) };
    loopback_url(base).then(|| (base.to_owned(), c"http"))
}

struct Reply {
    data: Secret<{ REPLY_MAX + 1 }>,
    len: usize,
}

unsafe extern "C" fn collect(
    bytes: *mut c_char,
    size: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    if length == 0 {
        return 0;
    }
    let reply = unsafe { &mut *context.cast::<Reply>() };
    if length > REPLY_MAX - reply.len {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(bytes.cast(), length) };
    reply.data.0[reply.len..reply.len + length].copy_from_slice(bytes);
    reply.len += length;
    length
}

fn call(path: &[u8], form: Option<&CStr>) -> (c_long, Option<Request>) {
    let Some((base, protocol)) = base() else {
        return (0, None);
    };
    let mut url = base.into_bytes();
    url.extend_from_slice(path);
    if url.len() >= 1024 {
        return (0, None);
    }
    let Ok(url) = CString::new(url) else {
        return (0, None);
    };
    let mut agent = Vec::from(b"OrbitStore/".as_slice());
    agent.extend_from_slice(running_version().to_bytes());
    let Ok(agent) = CString::new(agent) else {
        return (0, None);
    };
    let mut reply = Box::new(Reply {
        data: Secret::EMPTY,
        len: 0,
    });
    let status = unsafe {
        archive_request(
            &url,
            protocol,
            &agent,
            form,
            collect,
            ptr::from_mut(&mut *reply).cast(),
        )
    };
    let document = if status == 0 || reply.len == 0 {
        None
    } else {
        let request = Request::parse(reply.data.text());
        (!request.0.is_null()).then_some(request)
    };
    (status, document)
}

pub(super) fn put_bytes(output: &mut [u8], offset: &mut usize, bytes: &[u8]) -> Option<()> {
    let end = *offset + bytes.len();
    output.get_mut(*offset..end)?.copy_from_slice(bytes);
    *offset = end;
    Some(())
}

pub(super) fn percent_encode(output: &mut [u8], offset: &mut usize, input: &[u8]) -> Option<()> {
    const HEX: &[u8] = b"0123456789ABCDEF";
    for &byte in input {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            put_bytes(output, offset, &[byte])?;
        } else {
            put_bytes(
                output,
                offset,
                &[b'%', HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]],
            )?;
        }
    }
    Some(())
}

fn login_form(output: &mut [u8], email: &CStr, password: &CStr) -> Option<()> {
    let mut offset = 0;
    put_bytes(output, &mut offset, b"email=")?;
    percent_encode(output, &mut offset, email.to_bytes())?;
    put_bytes(output, &mut offset, b"&password=")?;
    percent_encode(output, &mut offset, password.to_bytes())?;
    put_bytes(output, &mut offset, &[0])
}

type Failure = (c_int, &'static CStr);

fn sign_in(email: &CStr, password: &CStr) -> Result<Session, Failure> {
    let mut form = Secret::<2048>::EMPTY;
    login_form(&mut form.0, email, password).ok_or((400, FORM_TOO_LARGE))?;
    let (status, reply) = call(b"/services/xauthn/?op=login", Some(form.text()));
    drop(form);
    if status == 0 {
        return Err((502, UNREACHABLE));
    }
    let reply = reply.ok_or((502, UNEXPECTED))?;
    let values = reply.field(c"values");
    let cookies = unsafe { json::cJSON_GetObjectItemCaseSensitive(values, c"cookies".as_ptr()) };
    let successful = status == 200 && unsafe { json::cJSON_IsTrue(reply.field(c"success")) } != 0;
    let result = if successful {
        unsafe {
            Session::new(
                json::text(cookies, COOKIE_FIELDS[0]),
                json::text(cookies, COOKIE_FIELDS[1]),
                json::text(values, c"screenname"),
            )
        }
        .ok_or((502, UNEXPECTED))
    } else {
        let reason = unsafe { json::text(values, c"reason") }.to_bytes();
        let rejected =
            status == 401 || matches!(reason, b"account_not_found" | b"account_bad_password");
        Err((409, if rejected { REJECTED } else { BAD_ACCOUNT }))
    };
    unsafe { scrub_fields(cookies, COOKIE_FIELDS) };
    result
}

fn action(input: *const Json) -> Result<(), Failure> {
    match unsafe { json::text(input, c"action") }.to_bytes() {
        b"sign-out" => {
            let mut account = ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner);
            if account.busy {
                return Err((409, WAIT));
            }
            private_state::remove(unsafe { orbit_state_dir() }, FILE)
                .map_err(|_| (503, REMOVE_FAILED))?;
            account.session = None;
            return Ok(());
        }
        b"sign-in" => {}
        _ => return Err((400, BAD_ACTION)),
    }
    let email = unsafe { json::text(input, c"email") };
    let password = unsafe { json::text(input, c"password") };
    if !text_ok(email, 3, 254, false) || !email.to_bytes().contains(&b'@') {
        return Err((400, BAD_EMAIL));
    }
    if !text_ok(password, 1, 256, true) {
        return Err((400, BAD_PASSWORD));
    }
    {
        let mut account = ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner);
        if account.busy {
            return Err((409, BUSY));
        }
        account.busy = true;
    }
    let updated = sign_in(email, password);
    let mut account = ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner);
    account.busy = false;
    let session = updated?;
    session
        .save(unsafe { orbit_state_dir() })
        .map_err(|_| (503, SAVE_FAILED))?;
    account.session = Some(session);
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn archive_account_action(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    match action(input) {
        Ok(()) => 200,
        Err((status, message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            status
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn archive_account_apply(handle: *mut c_void) -> bool {
    let domain = if unsafe { orbit_backend_test_mode() } {
        b"127.0.0.1\tFALSE\t/\tFALSE".as_slice()
    } else {
        // Match Archive.org and its storage subdomains, over HTTPS only.
        b".archive.org\tTRUE\t/\tTRUE"
    };
    let account = ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(session) = &account.session else {
        return false;
    };
    unsafe { enable_cookie_engine(handle) };
    let mut record = Secret::<{ COOKIE_CAP + 96 }>::EMPTY;
    for (name, value) in COOKIE_FIELDS.iter().zip([&session.user, &session.sig]) {
        let mut offset = 0;
        for part in [
            domain,
            b"\t0\t",
            name.to_bytes(),
            b"\t",
            value.text().to_bytes(),
            &[0],
        ] {
            put_bytes(&mut record.0, &mut offset, part).expect("bounded cookie record");
        }
        unsafe { cookie_record(handle, record.text()) };
    }
    true
}

fn item_of(url: &CStr) -> Option<&[u8]> {
    let prefix = b"/download/";
    let bytes = url.to_bytes();
    let at = bytes
        .windows(prefix.len())
        .position(|part| part == prefix)?
        + prefix.len();
    let remainder = &bytes[at..];
    let end = remainder
        .iter()
        .position(|byte| matches!(byte, b'/' | b'?' | b'#'))?;
    let item = &remainder[..end];
    if !(1..256).contains(&item.len())
        || !item
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'%'))
    {
        return None;
    }
    Some(item)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn archive_account_refusal(
    url: *const c_char,
    error: *mut c_char,
    capacity: usize,
) {
    let url = unsafe { CStr::from_ptr(url) };
    let dark = item_of(url).is_some_and(|item| {
        let mut path = Vec::from(b"/metadata/".as_slice());
        path.extend_from_slice(item);
        path.extend_from_slice(b"/is_dark");
        let (status, reply) = call(&path, None);
        status == 200
            && reply.is_some_and(|reply| unsafe { json::cJSON_IsTrue(reply.field(c"result")) } != 0)
    });
    let message = if dark {
        TAKEN_DOWN
    } else if archive_account_signed_in() {
        DENIED
    } else {
        REQUIRED
    };
    unsafe { copy_text(error, capacity, message.to_bytes()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_cookie_attributes_and_rejects_invalid_values() {
        assert_eq!(
            cookie_value(c"value=ok ; expires=some-date"),
            Some(b"value=ok".as_slice())
        );
        for invalid in [
            c"",
            c" leading",
            c"line\nbreak",
            c"slash\\escape",
            c"one,two",
            c"\"quoted\"",
        ] {
            assert!(cookie_value(invalid).is_none());
        }
    }

    #[test]
    fn login_form_percent_encodes_credentials_within_its_limit() {
        let mut output = [0; 100];
        assert!(login_form(&mut output, c"user+tag@example.test", c"one two&=é").is_some());
        assert_eq!(
            CStr::from_bytes_until_nul(&output).unwrap(),
            c"email=user%2Btag%40example.test&password=one%20two%26%3D%C3%A9",
        );
        assert!(login_form(&mut output[..10], c"x@y", c"password").is_none());
    }

    #[test]
    fn metadata_lookup_uses_only_the_encoded_item_segment() {
        assert_eq!(
            item_of(c"https://archive.org/download/orbit%20test/file.pkg"),
            Some(b"orbit%20test".as_slice()),
        );
        assert!(item_of(c"https://archive.org/download/orbit").is_none());
        assert!(item_of(c"https://archive.org/download/unexpected&item/file").is_none());
    }
}
