use std::ffi::{CStr, c_char, c_int, c_uint};
use std::ptr;

use super::{
    ntfy::{Kind as NtfyKind, ntfy_enabled, ntfy_send},
    state_lock::OrbitLock,
};

struct Message {
    english: &'static CStr,
    localizations: &'static [(&'static str, &'static CStr)],
}

include!(concat!(env!("OUT_DIR"), "/notification_messages.rs"));

impl Message {
    fn translate(&self, language: &str) -> &'static CStr {
        self.localizations
            .iter()
            .find_map(|(code, text)| (*code == language).then_some(*text))
            .unwrap_or(self.english)
    }

    fn localized(&self) -> &'static CStr {
        self.translate(language_code(platform::system_language()))
    }
}

// SCE_SYSTEM_SERVICE_PARAM_ID_LANG, following the TV app's language mapping.
fn language_code(system: c_int) -> &'static str {
    match system {
        0 => "ja",
        2 | 22 => "fr",
        3 | 20 => "es",
        4 => "de",
        5 => "it",
        6 => "nl",
        7 => "pt-PT",
        8 => "ru",
        9 => "ko",
        10 => "zh-Hant",
        11 => "zh-Hans",
        12 => "fi",
        13 => "sv",
        14 => "da",
        15 => "nb",
        16 => "pl",
        17 => "pt-BR",
        19 => "tr",
        21 => "ar",
        23 => "cs",
        24 => "hu",
        25 => "el",
        26 => "ro",
        29 => "id",
        30 => "uk",
        _ => "en",
    }
}

#[cfg(all(feature = "ps5", target_os = "freebsd"))]
mod platform {
    use std::{
        ffi::{CStr, c_int, c_void},
        sync::OnceLock,
    };

    type ParamGetInt = unsafe extern "C" fn(c_int, *mut c_int) -> c_int;
    static PARAM_GET_INT: OnceLock<Option<ParamGetInt>> = OnceLock::new();

    unsafe extern "C" {
        fn sceKernelSendNotificationRequest(
            device: c_int,
            notification: *const c_void,
            size: usize,
            blocking: c_int,
        ) -> c_int;
    }

    fn lookup_language_service() -> Option<ParamGetInt> {
        // Resolve on first use and keep the module loaded for the process.
        let module = unsafe {
            libc::dlopen(
                c"libSceSystemService.sprx".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if module.is_null() {
            return None;
        }
        let symbol = unsafe { libc::dlsym(module, c"sceSystemServiceParamGetInt".as_ptr()) };
        if symbol.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute::<*mut c_void, ParamGetInt>(symbol) })
    }

    pub(super) fn system_language() -> c_int {
        let mut value = 1;
        if let Some(get_int) = PARAM_GET_INT.get_or_init(lookup_language_service)
            && unsafe { get_int(1, &mut value) } == 0
        {
            return value;
        }
        1
    }

    pub(super) fn console(text: &CStr) -> c_int {
        const REQUEST_SIZE: usize = 3120;
        const TEXT_OFFSET: usize = 45;
        let mut notification = [0_u8; REQUEST_SIZE];
        let text = text.to_bytes();
        let length = text.len().min(REQUEST_SIZE - TEXT_OFFSET - 1);
        notification[TEXT_OFFSET..TEXT_OFFSET + length].copy_from_slice(&text[..length]);
        unsafe {
            sceKernelSendNotificationRequest(0, notification.as_ptr().cast(), notification.len(), 0)
        }
    }
}

#[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
mod platform {
    use std::{
        ffi::{CStr, c_int},
        fs::OpenOptions,
        io::Write,
    };

    unsafe extern "C" {
        fn orbit_backend_test_mode() -> bool;
    }

    pub(super) fn system_language() -> c_int {
        if unsafe { orbit_backend_test_mode() } {
            let value = unsafe { libc::getenv(c"ORBIT_TEST_SYSTEM_LANGUAGE".as_ptr()) };
            if !value.is_null() {
                return unsafe { libc::atoi(value) };
            }
        }
        1
    }

    pub(super) fn console(text: &CStr) -> c_int {
        if unsafe { orbit_backend_test_mode() }
            && let Some(path) = std::env::var_os("ORBIT_TEST_NOTIFICATIONS")
            && let Ok(mut log) = OpenOptions::new().create(true).append(true).open(path)
        {
            let mut line = text.to_bytes().to_vec();
            line.push(b'\n');
            let _ = log.write_all(&line);
        }
        0
    }
}

// Index order and event bits match NOTIFY_* in orbit.h.
const EVENT_NAMES: &[&CStr] = &[
    c"downloadFinished",
    c"downloadFailed",
    c"installFinished",
    c"installFailed",
    c"updateAvailable",
];

#[derive(Clone, Copy)]
enum Event {
    DownloadFinished,
    DownloadFailed,
    InstallFinished,
    InstallFailed,
    UpdateAvailable,
}

impl Event {
    fn bit(self) -> c_uint {
        1 << self as c_uint
    }
}

unsafe extern "C" {
    fn orbit_notification_settings_locked(events: *mut c_uint, console: *mut bool);
    fn orbit_notification_version_locked(capacity: *mut usize) -> *mut c_char;
    fn state_save_locked() -> c_int;
}

// The Rust guard or a native caller holds orbit.mutex.
unsafe fn settings_locked(event: c_uint) -> (bool, bool) {
    let (mut events, mut console) = (0, false);
    unsafe { orbit_notification_settings_locked(&mut events, &mut console) };
    (events & event != 0, console)
}

#[unsafe(no_mangle)]
extern "C" fn notify_event_name(index: c_uint) -> *const c_char {
    EVENT_NAMES
        .get(index as usize)
        .map_or(ptr::null(), |name| name.as_ptr())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn notify_wanted_locked(event: c_uint) -> bool {
    let (chosen, console) = unsafe { settings_locked(event) };
    chosen && (console || ntfy_enabled())
}

#[unsafe(no_mangle)]
extern "C" fn notify_wanted(event: c_uint) -> bool {
    let _lock = OrbitLock::acquire();
    unsafe { notify_wanted_locked(event) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn notify_console(text: *const c_char) -> c_int {
    platform::console(unsafe { CStr::from_ptr(text) })
}

#[unsafe(no_mangle)]
extern "C" fn notify_restart_failed() {
    platform::console(RESTART_FAILED.localized());
}

#[unsafe(no_mangle)]
extern "C" fn notify_shutdown(failed: bool) {
    let message = if failed {
        &SHUTDOWN_FAILED
    } else {
        &SHUTDOWN_PENDING
    };
    platform::console(message.localized());
}

// The previous snprintf-based path kept 511 bytes, even for a non-UTF-8 title.
fn format(template: &CStr, placeholder: &[u8], value: &CStr) -> [u8; 512] {
    let template = template.to_bytes();
    let (prefix, insert, suffix) = match template
        .windows(placeholder.len())
        .position(|part| part == placeholder)
    {
        Some(offset) => (
            &template[..offset],
            value.to_bytes(),
            &template[offset + placeholder.len()..],
        ),
        None => (template, &[][..], &[][..]),
    };
    let mut message = [0; 512];
    for (output, input) in message[..511]
        .iter_mut()
        .zip(prefix.iter().chain(insert).chain(suffix))
    {
        *output = *input;
    }
    message
}

fn deliver(event: Event, message: &[u8; 512], kind: NtfyKind) {
    let (chosen, console) = {
        let _lock = OrbitLock::acquire();
        unsafe { settings_locked(event.bit()) }
    };
    if !chosen {
        return;
    }
    let message = CStr::from_bytes_until_nul(message).expect("formatted notification ends in NUL");
    if console {
        platform::console(message);
    }
    unsafe { ntfy_send(message.as_ptr(), kind) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn notify_download(title: *const c_char, finished: bool) {
    let (event, message, kind) = if finished {
        (Event::DownloadFinished, &DOWNLOAD_FINISHED, NtfyKind::Done)
    } else {
        (Event::DownloadFailed, &DOWNLOAD_FAILED, NtfyKind::Failed)
    };
    let title = unsafe { CStr::from_ptr(title) };
    deliver(event, &format(message.localized(), b"{title}", title), kind);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn notify_install(title: *const c_char, installed: bool, cleanup: c_int) {
    let (event, message, kind) = match (installed, cleanup) {
        (false, _) => (Event::InstallFailed, &INSTALL_FAILED, NtfyKind::Failed),
        (true, 1) => (Event::InstallFinished, &INSTALLED_DELETED, NtfyKind::Done),
        (true, 2) => (Event::InstallFinished, &INSTALLED_KEPT, NtfyKind::Done),
        (true, _) => (Event::InstallFinished, &INSTALLED, NtfyKind::Done),
    };
    let title = unsafe { CStr::from_ptr(title) };
    deliver(event, &format(message.localized(), b"{title}", title), kind);
}

fn record_update(version: &CStr) -> bool {
    let _lock = OrbitLock::acquire();
    if version.is_empty() || !unsafe { notify_wanted_locked(Event::UpdateAvailable.bit()) } {
        return false;
    }

    let mut capacity = 0;
    let stored = unsafe { orbit_notification_version_locked(&mut capacity) };
    let previous = unsafe { CStr::from_ptr(stored) };
    if version == previous {
        return false;
    }

    // Keep the previous value until the save succeeds. The state writer
    // reads the same field, so no Rust reference to it spans the write.
    let previous = previous.to_owned();
    let length = version.to_bytes().len().min(capacity - 1);
    unsafe {
        ptr::copy(version.as_ptr(), stored, length);
        stored.add(length).write(0);
        if state_save_locked() != 0 {
            ptr::copy_nonoverlapping(
                previous.as_ptr(),
                stored,
                previous.to_bytes_with_nul().len(),
            );
            return false;
        }
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn notify_update(version: *const c_char) {
    let version = unsafe { CStr::from_ptr(version) };
    // Remember the announcement across restarts only when it can be delivered.
    if record_update(version) {
        let message = format(UPDATE_AVAILABLE.localized(), b"{version}", version);
        deliver(Event::UpdateAvailable, &message, NtfyKind::Update);
    }
}

#[unsafe(no_mangle)]
extern "C" fn notify_ntfy_test() -> *const c_char {
    NTFY_TEST.localized().as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_language_and_falls_back_to_english() {
        let french = DOWNLOAD_FINISHED.translate(language_code(2));
        assert_eq!(french, DOWNLOAD_FINISHED.translate(language_code(22)));
        assert_ne!(french, DOWNLOAD_FINISHED.english);
        assert_eq!(
            DOWNLOAD_FINISHED.translate(language_code(99)),
            DOWNLOAD_FINISHED.english
        );
    }

    #[test]
    fn replaces_the_first_placeholder_and_applies_the_original_byte_limit() {
        let message = format(c"{title} / {title}", b"{title}", c"Example");
        assert_eq!(
            CStr::from_bytes_until_nul(&message).unwrap(),
            c"Example / {title}"
        );

        let title = std::ffi::CString::new("é".repeat(512)).unwrap();
        let message = format(c"{title}", b"{title}", &title);
        let result = CStr::from_bytes_until_nul(&message).unwrap().to_bytes();
        assert_eq!(result, &title.to_bytes()[..511]);
    }
}
