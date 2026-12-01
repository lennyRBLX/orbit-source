use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

use super::{
    http::lan_address,
    http_response::{Request, Response},
    json,
    notify::notify_console,
    state_lock::OrbitLock,
};

type Token = [c_char; 65];

#[repr(C)]
struct Pairing {
    tokens: *mut Token,
    used: *mut libc::time_t,
    count: *mut usize,
    capacity: usize,
    code: *const c_char,
    failures: *mut c_uint,
    locked_until: *mut libc::time_t,
    notify_after: *mut libc::time_t,
}

unsafe extern "C" {
    fn orbit_http_pairing_state() -> Pairing;
    fn random_hex(output: *mut c_char, bytes: usize);
    fn CRYPTO_memcmp(left: *const c_void, right: *const c_void, size: usize) -> c_int;
    fn OPENSSL_cleanse(data: *mut c_void, size: usize);
    fn state_save_locked() -> c_int;
    fn orbit_backend_test_mode() -> bool;
}

struct Secret(Token);
impl Secret {
    fn new() -> Self {
        Self([0; 65])
    }

    fn generate() -> Self {
        let mut secret = Self::new();
        unsafe { random_hex(secret.0.as_mut_ptr(), 32) };
        secret
    }

    fn text(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.0.as_ptr()) }
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        unsafe { OPENSSL_cleanse(self.0.as_mut_ptr().cast(), self.0.len()) };
    }
}

impl Pairing {
    fn count(&self) -> usize {
        unsafe { self.count.read() }.min(self.capacity)
    }

    fn token(&self, index: usize) -> *mut Token {
        debug_assert!(index < self.capacity);
        unsafe { self.tokens.add(index) }
    }

    fn used_at(&self, index: usize) -> *mut libc::time_t {
        debug_assert!(index < self.capacity);
        unsafe { self.used.add(index) }
    }

    fn updated(&self, index: usize, time: libc::time_t) {
        unsafe { self.used_at(index).write(time) };
    }

    fn token_slot(&self) -> usize {
        let count = self.count();
        if count < self.capacity {
            return count;
        }
        // Index zero is the console's own session and isn't evicted.
        (1..count)
            .min_by_key(|&index| unsafe { self.used_at(index).read() })
            .unwrap_or(0)
    }
}

fn now() -> libc::time_t {
    unsafe { libc::time(ptr::null_mut()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_http_check_bearer(header: *const c_char) -> bool {
    if header.is_null() {
        return false;
    }
    let header = unsafe { CStr::from_ptr(header) }.to_bytes();
    let Some(token) = header
        .strip_prefix(b"Bearer ")
        .filter(|token| token.len() == 64)
    else {
        return false;
    };
    let _lock = OrbitLock::acquire();
    let state = unsafe { orbit_http_pairing_state() };
    let now = now();
    let mut paired = false;
    for index in 0..state.count() {
        if unsafe { CRYPTO_memcmp(token.as_ptr().cast(), state.token(index).cast(), 64) } != 0 {
            continue;
        }
        paired = true;
        let last = unsafe { state.used_at(index).read() };
        if now < last || now.saturating_sub(last) >= 3600 {
            state.updated(index, now);
            let _ = unsafe { state_save_locked() };
        }
    }
    paired
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_http_authorized(connection: *mut c_void) -> bool {
    unsafe { orbit_http_check_bearer(Response(connection).header(c"Authorization")) }
}

pub(super) unsafe fn session(connection: *mut c_void, local: bool) -> c_int {
    let response = Response(connection);
    if !local {
        return response.error(403, c"Pair this device using the code shown on your PS5.");
    }
    let address = lan_address()
        .and_then(|address| CString::new(address.to_string()).ok())
        .unwrap_or_default();
    let object = unsafe { json::cJSON_CreateObject() };
    unsafe { json::add_text(object, c"address", &address) };
    let status = {
        let _lock = OrbitLock::acquire();
        let state = unsafe { orbit_http_pairing_state() };
        if state.count() == 0 {
            let generated = Secret::generate();
            unsafe {
                state.token(0).write(generated.0);
                state.count.write(1);
            }
        }
        let status = unsafe { state_save_locked() };
        unsafe {
            json::add_text(object, c"token", CStr::from_ptr(state.token(0).cast()));
            json::add_text(object, c"pairCode", CStr::from_ptr(state.code));
        }
        status
    };
    if status != 0 {
        unsafe { json::cJSON_Delete(object) };
        response.error(503, c"Could not save pairing.")
    } else {
        response.json(200, object)
    }
}

fn notify_code(state: &Pairing) -> c_int {
    if !cfg!(all(feature = "ps5", target_os = "freebsd")) && !unsafe { orbit_backend_test_mode() } {
        return -1;
    }
    let code = unsafe { CStr::from_ptr(state.code) };
    let message = CString::new(
        [
            b"Orbit Store pairing code: ".as_slice(),
            code.to_bytes(),
            b"\nOpen Pair devices in Orbit to keep the code on screen.",
        ]
        .concat(),
    )
    .expect("the pairing message contains no NUL");
    unsafe { notify_console(message.as_ptr()) }
}

pub(super) fn show(response: &Response) -> c_int {
    let mut clock: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock) } != 0 {
        return response.error(503, c"Could not show the pairing code. Try again.");
    }
    let (remaining, notification) = {
        let _lock = OrbitLock::acquire();
        let state = unsafe { orbit_http_pairing_state() };
        let remaining = unsafe { state.notify_after.read() }.saturating_sub(clock.tv_sec);
        let result = if remaining <= 0 {
            let result = notify_code(&state);
            // A failed notification still consumes its cooldown.
            unsafe { state.notify_after.write(clock.tv_sec.saturating_add(30)) };
            result
        } else {
            0
        };
        (remaining, result)
    };
    let object = unsafe { json::cJSON_CreateObject() };
    let retry = if remaining > 0 { remaining } else { 30 };
    unsafe { json::cJSON_AddNumberToObject(object, c"retryAfter".as_ptr(), retry as f64) };
    let code = if remaining > 0 {
        unsafe {
            json::add_text(
                object,
                c"error",
                c"Wait a moment before showing the code again.",
            )
        };
        429
    } else if notification != 0 {
        unsafe {
            json::add_text(
                object,
                c"error",
                c"Could not show a notification. Open Pair devices in Orbit on your PS5.",
            )
        };
        503
    } else {
        unsafe { json::cJSON_AddTrueToObject(object, c"shown".as_ptr()) };
        200
    };
    response.json(code, object)
}

impl Pairing {
    fn validate_code(&self, code: &CStr, now: libc::time_t) -> Result<(), c_int> {
        if now < unsafe { self.locked_until.read() } {
            return Err(429);
        }
        if code.to_bytes().len() != 6
            || unsafe { CRYPTO_memcmp(code.as_ptr().cast(), self.code.cast(), 6) } != 0
        {
            let failures = unsafe { self.failures.read() }.saturating_add(1);
            if failures >= 5 {
                unsafe {
                    self.locked_until.write(now.saturating_add(60));
                    self.failures.write(0);
                }
            } else {
                unsafe { self.failures.write(failures) };
            }
            return Err(403);
        }
        unsafe { self.failures.write(0) };
        Ok(())
    }
}

pub(super) fn confirm_code(code: &CStr) -> Result<(), c_int> {
    let _lock = OrbitLock::acquire();
    unsafe { orbit_http_pairing_state() }.validate_code(code, now())
}

fn pair(code: &CStr) -> Result<Secret, c_int> {
    let _lock = OrbitLock::acquire();
    let state = unsafe { orbit_http_pairing_state() };
    let now = now();
    state.validate_code(code, now)?;
    let slot = state.token_slot();
    let count = state.count();
    let old = Secret(unsafe { state.token(slot).read() });
    let used = unsafe { state.used_at(slot).read() };
    let token = Secret::generate();
    unsafe {
        state.token(slot).write(token.0);
        if slot == count {
            state.count.write(count + 1);
        }
    }
    state.updated(slot, now);
    if unsafe { state_save_locked() } != 0 {
        unsafe {
            state.token(slot).write(old.0);
            state.count.write(count);
        }
        state.updated(slot, used);
        return Err(503);
    }
    Ok(token)
}

pub(super) fn submit(response: &Response, request: &Request) -> c_int {
    let result = pair(request.text(c"code"));
    match result {
        Ok(token) => {
            let object = unsafe { json::cJSON_CreateObject() };
            unsafe { json::add_text(object, c"token", token.text()) };
            response.json(200, object)
        }
        Err(429) => response.error(429, c"Too many attempts. Wait one minute."),
        Err(code) => response.error(code, c"Pairing failed. Check the console code."),
    }
}
