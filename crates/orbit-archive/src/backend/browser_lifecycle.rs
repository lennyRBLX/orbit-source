//! Session transitions run while the caller holds the Orbit state mutex.
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};

use crate::pspkg::PspkgLink;

use super::{
    super::{
        release::{Release, set, text},
        state_lock::OrbitLock,
    },
    state,
};

pub(super) const OPENING: &CStr = /* i18n */ c"Opening the download page on your PS5…";

pub(in crate::backend) const QUEUED: &CStr =
    /* i18n */
    c"Your verified file has been added to Downloads.";

#[repr(C)]
struct Start {
    release: *const Release,
    storage: *const c_void,
    refresh: *const c_void,
    client: *const c_char,
    title: *const c_char,
    provider: *const c_char,
    operation: *const c_char,
    native: bool,
    return_to_browser: bool,
    resolving: bool,
    account: bool,
    check_account: bool,
    pspkg_fetch: bool,
    pspkg_download: bool,
}

#[repr(C)]
#[derive(Default)]
struct Finish {
    record_time: bool,
    clear_release: bool,
    clear_download: bool,
    clear_pspkg_fetch: bool,
    clear_pspkg_download: bool,
}

unsafe extern "C" {
    fn orbit_browser_session_initialize_locked(start: &Start);
    fn orbit_browser_session_publish_locked();
    fn orbit_browser_session_finish_locked(finish: &Finish);
    fn orbit_browser_session_resolving_locked(resolving: bool);
    fn orbit_browser_session_return_locked(to_browser: bool);
    fn orbit_browser_session_page_locked(page: *const c_char);
    fn orbit_browser_session_cancelled_locked() -> bool;
    fn orbit_backend_test_mode() -> bool;
    fn orbit_browser_pspkg_store_locked(
        links: *const PspkgLink,
        count: usize,
        expires: libc::time_t,
        id: *const c_char,
    );
    fn orbit_browser_pspkg_select_locked(choice: *const PspkgLink, index: usize, torbox: bool);
    fn orbit_browser_pspkg_bind_cache_locked(id: *const c_char, game: *const c_char);
    fn orbit_browser_pspkg_status_locked(status: *const c_char);
}

fn diagnostic_provider(source: &CStr) -> &'static CStr {
    // Keep fixed labels after the selected release and its URLs are wiped.
    match source.to_bytes() {
        b"vikingfile" => c"vikingfile",
        b"akirabox" => c"akirabox",
        b"datanodes" => c"datanodes",
        b"1fichier" => c"1fichier",
        _ => c"none",
    }
}

fn download_opening(community: bool, viking: bool) -> (&'static CStr, &'static CStr) {
    match (community, viking) {
        (true, _) => (
            c"validating",
            /* i18n */ c"Reading the community catalogue download option…",
        ),
        (false, true) => (c"validating", /* i18n */ c"Checking sign-in…"),
        (false, false) => (c"opening", OPENING),
    }
}

fn account_opening(check: bool) -> (&'static CStr, &'static CStr, &'static CStr) {
    if check {
        (
            c"account-check",
            c"validating",
            /* i18n */ c"Checking sign-in…",
        )
    } else {
        (
            c"sign-in",
            c"opening",
            /* i18n */ c"Opening Vikingfile sign-in…",
        )
    }
}

fn initialize(start: &Start, phase: &CStr, message: &CStr) {
    unsafe { orbit_browser_session_initialize_locked(start) };
    state(phase, message);
}

fn publish() {
    unsafe { orbit_browser_session_publish_locked() };
}

pub(super) fn download_locked(
    release: &Release,
    storage: *const c_void,
    refresh: *const c_void,
    native: bool,
    client: &CStr,
    return_to_browser: bool,
) {
    let source = text(&release.source);
    let community = release.pending();
    let viking = source == c"vikingfile";
    let (phase, message) = download_opening(community, viking);
    let operation = if refresh.is_null() {
        c"download"
    } else {
        c"link-refresh"
    };
    let client = if native { client } else { c"" };
    initialize(
        &Start {
            release,
            storage,
            refresh,
            client: client.as_ptr(),
            title: text(&release.title).as_ptr(),
            provider: diagnostic_provider(source).as_ptr(),
            operation: operation.as_ptr(),
            native,
            return_to_browser,
            resolving: community || viking,
            account: false,
            check_account: false,
            pspkg_fetch: false,
            pspkg_download: false,
        },
        phase,
        message,
    );
    publish();
}

pub(super) fn account_locked(check: bool, native: bool, client: &CStr) {
    let mut release = Release::empty();
    set(&mut release.browser_url, b"https://vikingfile.com/login");
    let (operation, phase, message) = account_opening(check);
    let client = if native { client } else { c"" };
    initialize(
        &Start {
            release: &release,
            storage: ptr::null(),
            refresh: ptr::null(),
            client: client.as_ptr(),
            title: c"Vikingfile".as_ptr(),
            provider: c"vikingfile".as_ptr(),
            operation: operation.as_ptr(),
            native,
            return_to_browser: false,
            resolving: false,
            account: true,
            check_account: check,
            pspkg_fetch: false,
            pspkg_download: false,
        },
        phase,
        message,
    );
    publish();
}

pub(super) fn pspkg_locked(
    release: &Release,
    storage: *const c_void,
    selection: Option<(&PspkgLink, usize)>,
    torbox: bool,
    game: &CStr,
) {
    let (choice, index, message) = match selection {
        Some((link, index)) => (
            ptr::from_ref(link),
            index,
            /* i18n */ c"Opening the selected PSPKG link…",
        ),
        None => (
            ptr::null(),
            0,
            /* i18n */ c"Opening this game's PSPKG download page…",
        ),
    };
    let source = text(&release.source);
    initialize(
        &Start {
            release,
            storage,
            refresh: ptr::null(),
            client: c"".as_ptr(),
            title: text(&release.title).as_ptr(),
            provider: diagnostic_provider(source).as_ptr(),
            operation: c"download".as_ptr(),
            native: false,
            return_to_browser: true,
            resolving: release.pending() || source == c"vikingfile",
            account: false,
            check_account: false,
            pspkg_fetch: selection.is_none(),
            pspkg_download: selection.is_some(),
        },
        c"opening",
        message,
    );
    unsafe {
        orbit_browser_pspkg_select_locked(choice, index, torbox);
        if selection.is_none() {
            orbit_browser_pspkg_bind_cache_locked(release.id().as_ptr(), game.as_ptr());
            orbit_browser_pspkg_status_locked(c"verify-required".as_ptr());
        }
    }
    publish();
}

pub(in crate::backend) fn store_pspkg_choices_locked(links: &[PspkgLink], id: Option<&CStr>) {
    let delay = if id.is_some() && unsafe { orbit_backend_test_mode() } {
        let value = unsafe { libc::getenv(c"ORBIT_TEST_PSPKG_TTL".as_ptr()) };
        if value.is_null() {
            300
        } else {
            libc::time_t::from(unsafe { libc::atoi(value) })
        }
    } else {
        300
    };
    let expires = unsafe { libc::time(ptr::null_mut()) }.saturating_add(delay);
    unsafe {
        orbit_browser_pspkg_store_locked(
            links.as_ptr(),
            links.len(),
            expires,
            id.map_or(ptr::null(), CStr::as_ptr),
        )
    };
}

pub(super) fn finish_account_locked(timed: bool) {
    unsafe {
        orbit_browser_session_finish_locked(&Finish {
            record_time: timed,
            ..Finish::default()
        })
    };
}

pub(super) fn finish_download_locked() {
    unsafe {
        orbit_browser_session_finish_locked(&Finish {
            record_time: true,
            clear_release: true,
            clear_download: true,
            ..Finish::default()
        })
    };
}

pub(super) fn finish_pspkg_locked(download: bool) {
    unsafe {
        orbit_browser_session_finish_locked(&Finish {
            record_time: true,
            clear_release: true,
            clear_pspkg_fetch: !download,
            clear_pspkg_download: download,
            ..Finish::default()
        })
    };
}

pub(super) fn stay_in_orbit_locked() {
    unsafe { orbit_browser_session_return_locked(false) };
}

pub(super) fn resolved_locked(ok: bool) {
    unsafe { orbit_browser_session_resolving_locked(false) };
    if ok {
        stay_in_orbit_locked();
    }
}

pub(super) fn open_community_locked(page: Option<&CStr>) {
    unsafe { orbit_browser_session_resolving_locked(false) };
    if let Some(page) = page {
        unsafe { orbit_browser_session_page_locked(page.as_ptr()) };
        state(c"opening", OPENING);
    }
}

pub(in crate::backend) fn cancelled_locked() -> bool {
    unsafe { orbit_browser_session_cancelled_locked() }
}

pub(in crate::backend) fn capture_state(phase: &CStr, message: &CStr) {
    let _lock = OrbitLock::acquire();
    if !cancelled_locked() {
        state(phase, message);
    }
}
