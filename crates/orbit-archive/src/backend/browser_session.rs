use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::{ptr, slice};

use crate::pspkg::{PspkgLink, compare_versions};

use super::json::{self, Json};
use super::release::{Release, set, text};
use super::remote_saved::remote_link_host;
use super::links::page_release;
use super::state_lock::OrbitLock;
use super::link_drive::with_drive_locked;

#[path = "browser_lifecycle.rs"]
pub(super) mod lifecycle;

#[path = "browser_worker.rs"]
pub(super) mod worker;

#[repr(C)]
struct RawView {
    id: *const c_char,
    state: *const c_char,
    message: *const c_char,
    job_id: *const c_char,
    title: *const c_char,
    client_id: *const c_char,
    page: *const c_char,
    native_failure: *const c_char,
    pspkg_release_id: *const c_char,
    pspkg_game: *const c_char,
    pspkg_status: *const c_char,
    diagnostic_provider: *const c_char,
    diagnostic_operation: *const c_char,
    native_failure_kind: *const c_char,
    links: *const PspkgLink,
    count: usize,
    expires: i64,
    elapsed: i64,
    started: i64,
    capture: i64,
    link: i64,
    validation: i64,
    queued: i64,
    now: i64,
    scanned_bytes: u64,
    candidates: u32,
    browser_processes: u32,
    validations: u32,
    validation_failures: u32,
    native_error: i32,
    available: bool,
    busy: bool,
    native_dialog: bool,
    dialog_opened: bool,
    account: bool,
    check_account: bool,
    resolving: bool,
    pspkg_fetch: bool,
    cancelled: bool,
    last_validation_failed: bool,
}

unsafe extern "C" {
    fn orbit_browser_view_locked(out: *mut RawView);
    fn orbit_browser_clear_choices_locked();
    fn orbit_browser_opened_locked();
    fn orbit_browser_cancel_locked();
    fn orbit_browser_failure_locked(kind: *const c_char, message: *const c_char, code: i32);
    fn orbit_browser_state_locked(state: *const c_char, message: *const c_char);
    fn orbit_browser_start_worker_locked() -> c_int;
    fn orbit_browser_job_release(job: *const c_void) -> *const Release;
    fn orbit_browser_job_storage(job: *const c_void) -> *const c_char;
    fn orbit_browser_storage_matches(storage: *const c_void, job: *const c_void) -> bool;
    fn viking_cached_state(native: bool) -> *const c_char;
    fn viking_pass_state() -> *const c_char;
    fn archive_account_signed_in() -> bool;
    fn pspkg_display_version(
        edition: *const c_char,
        filename: *const c_char,
        out: *mut c_char,
        cap: usize,
    );
    fn debrid_cache_revision_locked(release: *const Release) -> u32;
    fn debrid_size_allowed(size: i64) -> bool;
    fn debrid_link_covered_locked(release: *const Release) -> bool;
    fn remote_pspkg_discovery_locked(
        game: *const c_char,
        listing: *const c_char,
        out: *mut Release,
    ) -> bool;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn job_can_refresh_link(job: *const c_void) -> bool;
    fn storage_rebind_locked(job: *mut c_void) -> bool;
    fn release_find_into_locked(id: *const c_char, out: *mut Release) -> *const Release;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn job_check_capture_locked(
        release: *const Release,
        storage: *const c_void,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
    fn cJSON_AddObjectToObject(object: *mut Json, key: *const c_char) -> *mut Json;
}

impl RawView {
    /// The caller pins native session fields with the state mutex.
    unsafe fn locked() -> Self {
        let mut out = MaybeUninit::uninit();
        unsafe {
            orbit_browser_view_locked(out.as_mut_ptr());
            out.assume_init()
        }
    }

    /// Only used with a field from this lock-held snapshot.
    unsafe fn string(&self, value: *const c_char) -> &CStr {
        unsafe { pointer_text(value) }
    }

    fn unavailable_at(&self, now: i64) -> bool {
        now >= self.expires
    }

    /// No session mutations may occur while using the borrowed choices.
    unsafe fn choices(&self) -> &[PspkgLink] {
        unsafe { slice::from_raw_parts(self.links, self.count) }
    }
}

unsafe fn pointer_text<'a>(value: *const c_char) -> &'a CStr {
    if value.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(value) }
    }
}

fn default<'a>(value: &'a CStr, fallback: &'a CStr) -> &'a CStr {
    if value.is_empty() { fallback } else { value }
}

struct Object(*mut Json);

impl Object {
    fn new() -> Self {
        Self(unsafe { json::cJSON_CreateObject() })
    }

    fn text(&self, key: &CStr, value: &CStr) {
        unsafe { json::add_text(self.0, key, value) };
    }

    fn optional(&self, key: &CStr, value: &CStr) {
        if !value.is_empty() {
            self.text(key, value);
        }
    }

    fn boolean(&self, key: &CStr, value: bool) {
        unsafe { json::cJSON_AddBoolToObject(self.0, key.as_ptr(), c_int::from(value)) };
    }

    fn number(&self, key: &CStr, value: f64) {
        unsafe { json::cJSON_AddNumberToObject(self.0, key.as_ptr(), value) };
    }
}

fn choice_version(link: &PspkgLink) -> [c_char; 32] {
    let mut version = [0; 32];
    if link.patch_version[0] != 0 {
        set(&mut version, text(&link.patch_version).to_bytes());
    } else {
        unsafe {
            pspkg_display_version(
                link.edition.as_ptr(),
                link.filename.as_ptr(),
                version.as_mut_ptr(),
                version.len(),
            );
        }
        if version[0] == 0 {
            version = link.version;
        }
    }
    version
}

fn ordered_choices(links: &[PspkgLink]) -> Vec<(usize, [c_char; 32])> {
    let mut order: Vec<(usize, [c_char; 32])> = Vec::with_capacity(links.len());
    for (index, version) in links.iter().map(choice_version).enumerate() {
        // Some nonnumeric suffixes compare equal. Insert from the end to keep
        // the original slot order and avoid requiring a total version order.
        let position = order
            .iter()
            .rposition(|(_, existing)| {
                !compare_versions(text(existing).to_bytes(), text(&version).to_bytes()).is_lt()
            })
            .map_or(0, |prior| prior + 1);
        order.push((index, version));
        order[position..].rotate_right(1);
    }
    order
}

fn choice_route<'a>(
    object: &Object,
    link: &'a PspkgLink,
    mirrors: impl Iterator<Item = &'a PspkgLink>,
) {
    if link.provider[0] == 0 && link.option_id[0] == 0 {
        return;
    }
    for (index, link) in std::iter::once(link).chain(mirrors).enumerate() {
        let mut route = Release::empty();
        route.remote_page = link.provider[0] != 0;
        if route.remote_page {
            set(
                &mut route.remote_provider_page,
                text(&link.provider).to_bytes(),
            );
        } else if !link.intermediate && link.reason[0] == 0 {
            set(&mut route.source, b"remote");
            set(&mut route.url, text(&link.url).to_bytes());
            set(&mut route.filename, text(&link.filename).to_bytes());
            set(&mut route.format, text(&link.format).to_bytes());
            route.size = if link.size_exact { link.size } else { 0 };
        }
        let mut host = [0; 254];
        unsafe {
            if index == 0 && remote_link_host(&route, host.as_mut_ptr(), host.len()) {
                object.text(c"providerHost", text(&host));
            }
            let cached = link.torbox_cached_revision != 0
                && link.torbox_cached_revision == debrid_cache_revision_locked(&route);
            let allowed = !cached || debrid_size_allowed(link.torbox_size);
            if allowed && !link.archive_requires_login && debrid_link_covered_locked(&route) {
                object.boolean(c"torboxAvailable", true);
                if remote_link_host(&route, host.as_mut_ptr(), host.len()) {
                    object.text(c"torboxHost", text(&host));
                }
                if cached {
                    object.boolean(c"torboxCached", true);
                    if link.torbox_size != 0 {
                        object.number(c"torboxSizeBytes", link.torbox_size as f64);
                    }
                }
                return;
            }
        }
    }
    object.boolean(c"torboxAvailable", false);
}

fn choice_json(index: usize, links: &[PspkgLink], version: &CStr) -> Object {
    let link = &links[index];
    let object = Object::new();
    object.text(
        c"id",
        &CString::new((index + 1).to_string()).expect("decimal ID"),
    );
    object.optional(c"optionId", text(&link.option_id));
    if let Some(source) = super::pspkg_sources::id_for(link) {
        object.text(c"releaseId", text(&source));
    }
    if link.external_page && link.option_id[0] != 0 {
        object.text(c"externalUrl", text(&link.url));
    }
    object.number(c"number", (index + 1) as f64);
    object.optional(c"handoffId", text(&link.link_id));
    object.text(c"label", default(text(&link.label), c"PSPKG"));
    object.text(c"edition", text(&link.edition));
    object.text(
        c"contentKind",
        default(text(&link.content_kind), c"unknown"),
    );
    object.optional(c"group", text(&link.group));
    object.optional(c"filename", text(&link.filename));
    if link.size > 0 {
        object.number(c"sizeBytes", link.size as f64);
        object.boolean(c"sizeExact", link.size_exact);
    }
    if link.archive_password[0] != 0 {
        object.boolean(c"hasArchivePassword", true);
    }
    object.text(
        c"titleId",
        default(text(&link.patch_title_id), text(&link.title_id)),
    );
    object.optional(c"gameName", text(&link.game_name));
    object.text(c"version", version);
    object.text(
        c"region",
        default(text(&link.patch_region), text(&link.region)),
    );
    object.text(c"format", text(&link.format));
    object.text(c"compression", text(&link.compression));
    let login = link.archive_requires_login && !unsafe { archive_account_signed_in() };
    object.text(
        c"reason",
        if login && link.reason[0] == 0 {
            c"archive-login-required"
        } else {
            text(&link.reason)
        },
    );
    if link.mirror_of != 0 {
        object.number(c"mirrorOf", f64::from(link.mirror_of));
    }
    let mirrors = links
        .iter()
        .filter(|candidate| usize::from(candidate.mirror_of) == index + 1);
    choice_route(&object, link, mirrors);
    object
}

fn status_choices(object: &Object, view: &RawView) {
    unsafe {
        let id = view.string(view.pspkg_release_id);
        if id.is_empty() {
            return;
        }
        object.text(c"pspkgReleaseId", id);
        object.text(c"pspkgGameId", view.string(view.pspkg_game));
        let expired = !view.pspkg_fetch && view.expires != 0 && view.unavailable_at(view.now);
        object.text(
            c"pspkgStatus",
            if expired {
                c"expired"
            } else {
                view.string(view.pspkg_status)
            },
        );
        let array = json::cJSON_AddArrayToObject(object.0, c"pspkgLinks".as_ptr());
        if expired {
            if view.count != 0 {
                orbit_browser_clear_choices_locked();
            }
            return;
        }
        if array.is_null() {
            return;
        }
        let links = view.choices();
        for (index, version) in ordered_choices(links) {
            // Every choice is reported with its reason so a link PSPKG listed
            // never silently disappears; the client offers only usable ones.
            let choice = choice_json(index, links, text(&version));
            if choice.0.is_null() {
                break;
            }
            json::cJSON_AddItemToArray(array, choice.0);
        }
    }
}

fn timing(object: &Object, view: &RawView) {
    if view.started == 0 {
        return;
    }
    let timing = Object(unsafe { cJSON_AddObjectToObject(object.0, c"timing".as_ptr()) });
    timing.number(c"elapsedMs", view.elapsed as f64);
    timing.number(c"captureStartedMs", view.capture as f64);
    timing.number(c"linkFoundMs", view.link as f64);
    timing.number(c"validationMs", view.validation as f64);
    timing.number(c"queuedMs", view.queued as f64);
    timing.number(c"scannedBytes", view.scanned_bytes as f64);
    timing.number(c"candidates", f64::from(view.candidates));
    timing.number(c"browserProcesses", f64::from(view.browser_processes));
}

#[unsafe(no_mangle)]
extern "C" fn browser_status() -> *mut Json {
    let object = Object::new();
    unsafe {
        // The foreground-user lookup must run before taking the state lock.
        let browser_account = viking_cached_state(false);
        let native_account = viking_cached_state(true);
        let pass_account = viking_pass_state();
        let _lock = OrbitLock::acquire();
        let view = RawView::locked();
        object.boolean(c"available", view.available);
        object.boolean(c"active", view.busy);
        object.boolean(c"vikingAccountAvailable", view.available);
        object.text(c"vikingBrowserState", pointer_text(browser_account));
        object.text(c"vikingNativeState", pointer_text(native_account));
        object.text(c"vikingPass", pointer_text(pass_account));
        object.boolean(c"accountPage", view.account);
        object.boolean(c"nativeDialogAvailable", view.available);
        if view.native_dialog {
            object.text(c"clientId", view.string(view.client_id));
            object.boolean(c"dialogOpened", view.dialog_opened);
            if view.busy
                && !view.resolving
                && !view.check_account
                && !view.dialog_opened
                && !view.cancelled
            {
                let page = view.string(view.page);
                if view.pspkg_fetch {
                    let mut language_url = [0; 256 + 9];
                    object.text(
                        c"pageUrl",
                        super::browser_capture::pspkg_language(page, &mut language_url),
                    );
                } else {
                    object.text(c"pageUrl", page);
                }
            }
        }
        object.text(c"id", view.string(view.id));
        object.text(c"state", default(view.string(view.state), c"idle"));
        object.text(c"message", view.string(view.message));
        object.text(c"jobId", view.string(view.job_id));
        object.text(c"title", view.string(view.title));
        status_choices(&object, &view);
        timing(&object, &view);
        seen_routes(&object);
    }
    object.0
}

/// Links that looked like the file's but were not taken (masked shapes).
fn seen_routes(object: &Object) {
    let routes = super::browser_capture::seen_routes();
    if routes.is_empty() {
        return;
    }
    let array = unsafe { json::cJSON_AddArrayToObject(object.0, c"seenRoutes".as_ptr()) };
    if array.is_null() {
        return;
    }
    for route in routes {
        let Ok(route) = CString::new(route) else {
            continue;
        };
        let item = unsafe { json::cJSON_CreateString(route.as_ptr()) };
        if !item.is_null() {
            unsafe { json::cJSON_AddItemToArray(array, item) };
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn browser_diagnostics_locked() -> *mut Json {
    let view = unsafe { RawView::locked() };
    let object = Object::new();
    unsafe {
        let state = view.string(view.state);
        let state = match state.to_bytes() {
            b"opening" | b"waiting" | b"waiting-link" | b"validating" | b"links-ready"
            | b"queued" | b"cancelled" | b"failed" => state,
            _ => c"idle",
        };
        object.text(c"state", state);
        object.text(
            c"provider",
            default(view.string(view.diagnostic_provider), c"none"),
        );
        object.text(
            c"operation",
            default(view.string(view.diagnostic_operation), c"none"),
        );
        object.boolean(c"active", view.busy);
        object.boolean(c"nativeDialog", view.native_dialog);
        object.boolean(c"dialogOpened", view.dialog_opened);
        object.text(
            c"nativeFailure",
            default(view.string(view.native_failure_kind), c"none"),
        );
        object.number(c"nativeError", f64::from(view.native_error));
        object.number(c"scannedBytes", view.scanned_bytes as f64);
        object.number(c"browserProcesses", f64::from(view.browser_processes));
        object.number(c"candidates", f64::from(view.candidates));
        object.number(c"validations", f64::from(view.validations));
        object.number(c"validationFailures", f64::from(view.validation_failures));
        let validation = if view.validations == 0 {
            c"none"
        } else if view.last_validation_failed {
            c"failed"
        } else {
            c"passed"
        };
        object.text(c"lastValidation", validation);
        object.number(c"validationMs", view.validation as f64);
        seen_routes(&object);
    }
    object.0
}

struct ActionInput(*const Json);

impl ActionInput {
    fn raw(&self, key: &CStr) -> *const Json {
        unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()) }
    }

    fn text(&self, key: &CStr) -> &CStr {
        unsafe { json::text(self.0, key) }
    }

    fn boolean(&self, key: &CStr) -> Result<Option<bool>, ()> {
        let item = self.raw(key);
        unsafe {
            if item.is_null() {
                Ok(None)
            } else if json::cJSON_IsTrue(item) != 0 {
                Ok(Some(true))
            } else if json::cJSON_IsFalse(item) != 0 {
                Ok(Some(false))
            } else {
                Err(())
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ActionError {
    code: c_int,
    message: Option<&'static CStr>,
}

impl ActionError {
    const fn new(code: c_int, message: &'static CStr) -> Self {
        Self {
            code,
            message: Some(message),
        }
    }
}

const INACTIVE: ActionError = ActionError::new(
    409,
    /* i18n */ c"This verification session is no longer active.",
);
const PROVIDER_START: &CStr = /* i18n */ c"Provider verification could not start. Try again.";
const PSPKG_CHOICE: ActionError = ActionError::new(
    400,
    /* i18n */ c"Select a PSPKG link and connected drive.",
);
const OPTION_UNAVAILABLE: ActionError = ActionError::new(
    409,
    /* i18n */ c"This download option is no longer available.",
);

struct ReturnTarget<'a> {
    native_dialog: bool,
    client: &'a CStr,
    to_browser: bool,
}

impl<'a> ReturnTarget<'a> {
    fn parse(input: &'a ActionInput) -> Result<Self, ActionError> {
        const INVALID_TARGET: ActionError = ActionError::new(
            400,
            /* i18n */ c"Choose a supported Orbit return target.",
        );
        const INVALID_DIALOG: ActionError = ActionError::new(
            400,
            /* i18n */ c"Choose a supported native browser session.",
        );
        let target = input.text(c"returnTarget");
        let has_target = !input.raw(c"returnTarget").is_null();
        let legacy = input
            .boolean(c"returnToOrbit")
            .map_err(|_| INVALID_TARGET)?;
        if has_target && (legacy.is_some() || !matches!(target.to_bytes(), b"native" | b"browser"))
        {
            return Err(INVALID_TARGET);
        }
        let native_dialog = input
            .boolean(c"nativeDialog")
            .map_err(|_| INVALID_DIALOG)?
            .unwrap_or(false);
        let client = input.text(c"clientId");
        if native_dialog && (target != c"native" || !valid_native_client(client.to_bytes())) {
            return Err(INVALID_DIALOG);
        }
        Ok(Self {
            native_dialog,
            client,
            to_browser: target == c"browser" || legacy == Some(true),
        })
    }
}

fn valid_native_client(id: &[u8]) -> bool {
    (1..=64).contains(&id.len())
        && id
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

struct NativeFailure {
    kind: &'static CStr,
    message: &'static CStr,
    code: i32,
}

impl NativeFailure {
    fn parse(input: &ActionInput) -> Result<Option<Self>, ActionError> {
        const INVALID: ActionError =
            ActionError::new(400, /* i18n */ c"Choose a supported browser failure.");
        let code = input.raw(c"errorCode");
        if input.raw(c"nativeFailure").is_null() {
            return if code.is_null() {
                Ok(None)
            } else {
                Err(INVALID)
            };
        }
        let (kind, message) = match input.text(c"nativeFailure").to_bytes() {
            b"open" => (c"open", /* i18n */ c"The PS5 browser could not open. Close any other browser page, then try again."),
            b"browser" => (c"browser", /* i18n */ c"The PS5 browser could not load this page. Check the PS5's date, time and network settings, then open the download page again."),
            b"timeout" => (c"timeout", /* i18n */ c"Verification timed out. Open the download page again and complete verification if shown."),
            b"connection" => (c"connection", /* i18n */ c"Connection to Orbit was lost. Reconnect to Orbit, then open the download page again."),
            _ => return Err(INVALID),
        };
        let code = if code.is_null() {
            0
        } else {
            json::integer(code, i64::from(i32::MIN), 0).ok_or(INVALID)? as i32
        };
        Ok(Some(Self {
            kind,
            message,
            code,
        }))
    }

    fn formatted(&self) -> CString {
        let mut bytes = self.message.to_bytes().to_vec();
        if self.code < 0 {
            bytes.extend_from_slice(
                format!(" Browser error: 0x{:08X}.", self.code as u32).as_bytes(),
            );
        }
        CString::new(bytes).expect("fixed failure message")
    }
}

fn state(state: &CStr, message: &CStr) {
    unsafe { orbit_browser_state_locked(state.as_ptr(), message.as_ptr()) };
}

fn worker_start(message: &'static CStr) -> Result<(), ActionError> {
    if unsafe { orbit_browser_start_worker_locked() } == 0 {
        Ok(())
    } else {
        Err(ActionError::new(503, message))
    }
}

unsafe fn opened(input: &ActionInput, view: &RawView) -> Result<(), ActionError> {
    unsafe {
        if !view.busy
            || !view.native_dialog
            || view.cancelled
            || input.text(c"id") != view.string(view.id)
            || input.text(c"clientId") != view.string(view.client_id)
        {
            return Err(INACTIVE);
        }
        orbit_browser_opened_locked();
        if view.string(view.state) == c"opening" {
            if view.account {
                state(
                    c"waiting",
                    /* i18n */ c"Sign in on Vikingfile, then return to Orbit.",
                );
            } else {
                state(c"waiting-link", /* i18n */ c"Complete verification if shown, then wait for Orbit to check the download link.");
            }
        }
    }
    Ok(())
}

unsafe fn cancel(input: &ActionInput, view: &RawView) -> Result<(), ActionError> {
    let failure = NativeFailure::parse(input)?;
    unsafe {
        if view.string(view.state) == c"queued" {
            return Err(ActionError::new(
                409,
                /* i18n */ c"The file is already in Downloads. Manage it there.",
            ));
        }
        if !view.busy || input.text(c"id") != view.string(view.id) {
            return Err(INACTIVE);
        }
        if failure.is_some()
            && (!view.native_dialog || input.text(c"clientId") != view.string(view.client_id))
        {
            return Err(ActionError::new(
                409,
                /* i18n */ c"This verification session belongs to another browser.",
            ));
        }
        let new_message = failure.filter(|_| !view.cancelled).map(|failure| {
            let message = failure.formatted();
            orbit_browser_failure_locked(failure.kind.as_ptr(), message.as_ptr(), failure.code);
            message
        });
        orbit_browser_cancel_locked();
        let message = new_message
            .as_deref()
            .unwrap_or_else(|| view.string(view.native_failure));
        if message.is_empty() {
            state(
                c"cancelled",
                /* i18n */ c"Verification cancelled. No download was added.",
            );
        } else {
            state(c"failed", message);
        }
    }
    Ok(())
}

fn account(check: bool, target: &ReturnTarget<'_>) -> Result<(), ActionError> {
    worker_start(PROVIDER_START)?;
    lifecycle::account_locked(check, target.native_dialog, target.client);
    Ok(())
}

fn selected_choice<'a>(links: &'a [PspkgLink], id: &CStr) -> Option<(usize, &'a PspkgLink)> {
    links.iter().enumerate().rev().find(|(index, choice)| {
        let option = text(&choice.option_id);
        choice.mirror_of == 0
            && (id.to_bytes() == (index + 1).to_string().as_bytes()
                || (!option.is_empty() && id == option))
    })
}

unsafe fn pspkg_action(
    download: bool,
    input: &ActionInput,
    view: &RawView,
) -> Result<(), ActionError> {
    let game = if download {
        unsafe { view.string(view.pspkg_game) }
    } else {
        input.text(c"gameId")
    };
    let mut release = Release::empty();
    let torbox = input.text(c"delivery") == c"torbox";
    unsafe {
        if !remote_pspkg_discovery_locked(
            game.as_ptr(),
            input.text(c"releaseId").as_ptr(),
            &mut release,
        ) {
            return Err(ActionError::new(
                400,
                /* i18n */ c"Select a PSPKG listing for this game.",
            ));
        }
        if !source_enabled_locked(ptr::from_ref(&release).cast()) {
            return Err(OPTION_UNAVAILABLE);
        }
        let worker_error = c"PSPKG verification could not start. Try again.";
        if !download {
            worker_start(worker_error)?;
            lifecycle::pspkg_locked(&release, ptr::null(), None, torbox, game);
            return Ok(());
        }
        if view.string(view.pspkg_release_id) != release.id() || view.unavailable_at(view.now) {
            return Err(ActionError::new(
                409,
                /* i18n */ c"Fetch this game's PSPKG links again.",
            ));
        }
        let (index, choice) =
            selected_choice(view.choices(), input.text(c"linkId")).ok_or(PSPKG_CHOICE)?;
        let reason = text(&choice.reason);
        if choice.archive_requires_login && !archive_account_signed_in()
            || choice.external_page && (choice.provider[0] == 0 || !torbox)
            || !reason.is_empty() && reason != c"verify-required"
        {
            return Err(PSPKG_CHOICE);
        }
        with_drive_locked(input.text(c"storageId"), |drive, _| {
            worker_start(worker_error)?;
            lifecycle::pspkg_locked(
                &release,
                drive,
                Some((choice, index)),
                torbox && !choice.archive_requires_login,
                game,
            );
            Ok(())
        })
        .ok_or(PSPKG_CHOICE)?
    }
}

fn download_action(
    refresh: bool,
    input: &ActionInput,
    target: &ReturnTarget<'_>,
    error: *mut c_char,
    capacity: usize,
) -> Result<(), ActionError> {
    let mut listing = Release::empty();
    unsafe {
        let (release, storage_id, job) = if refresh {
            let job = job_find(input.text(c"jobId").as_ptr());
            if !job.is_null() {
                storage_rebind_locked(job);
            }
            if !job_can_refresh_link(job) {
                return Err(ActionError::new(
                    409,
                    /* i18n */
                    c"Pause the download and enable its source before refreshing its link.",
                ));
            }
            let release = orbit_browser_job_release(job);
            if !source_enabled_locked(release.cast()) {
                return Err(ActionError::new(
                    409,
                    /* i18n */
                    c"Pause the download and enable its source before refreshing its link.",
                ));
            }
            (release, pointer_text(orbit_browser_job_storage(job)), job)
        } else {
            (
                release_find_into_locked(input.text(c"releaseId").as_ptr(), &mut listing),
                input.text(c"storageId"),
                ptr::null_mut(),
            )
        };
        let Some(release) = release.as_ref() else {
            return Err(ActionError::new(
                400,
                /* i18n */ c"This option has no supported provider browser page.",
            ));
        };
        if !release.pending() && !provider_browser_supported(ptr::from_ref(release).cast()) {
            return Err(ActionError::new(
                400,
                /* i18n */ c"This option has no supported provider browser page.",
            ));
        }
        if !source_enabled_locked(ptr::from_ref(release).cast()) {
            return Err(OPTION_UNAVAILABLE);
        }
        with_drive_locked(storage_id, |drive, _| {
            if refresh && !orbit_browser_storage_matches(drive, job) {
                return Err(ActionError::new(
                    409,
                    /* i18n */ c"Reconnect the original drive first.",
                ));
            }
            if !refresh && !release.pending() {
                let code = job_check_capture_locked(release, drive, error, capacity);
                if code != 200 {
                    return Err(ActionError {
                        code,
                        message: None,
                    });
                }
            }
            worker_start(PROVIDER_START).inspect_err(|_| state(c"failed", PROVIDER_START))?;
            lifecycle::download_locked(
                release,
                drive,
                job,
                target.native_dialog,
                target.client,
                target.to_browser,
            );
            Ok(())
        })
        .ok_or(ActionError::new(
            409,
            /* i18n */ c"Reconnect the selected drive first.",
        ))?
    }
}

fn link_action(
    input: &ActionInput,
    target: &ReturnTarget<'_>,
) -> Result<(), ActionError> {
    let url = input.text(c"url");
    let release = page_release(url).ok_or(ActionError::new(
        400,
        /* i18n */ c"This is not a supported provider file page.",
    ))?;
    with_drive_locked(input.text(c"storageId"), |drive, _| {
        worker_start(PROVIDER_START)?;
        lifecycle::download_locked(
            &release,
            drive,
            ptr::null(),
            target.native_dialog,
            target.client,
            target.to_browser,
        );
        Ok(())
    })
    .ok_or(ActionError::new(
        409,
        /* i18n */ c"Reconnect the selected drive first.",
    ))?
}

unsafe fn action(
    input: &ActionInput,
    view: &RawView,
    error: *mut c_char,
    capacity: usize,
) -> Result<(), ActionError> {
    let name = input.text(c"action").to_bytes();
    match name {
        b"opened" => return unsafe { opened(input, view) },
        b"cancel" => return unsafe { cancel(input, view) },
        b"start" | b"refresh" | b"link" | b"pspkg-links" | b"pspkg-download" | b"viking-account"
        | b"viking-check" => {}
        _ => {
            return Err(ActionError::new(
                400,
                /* i18n */ c"Unknown browser action.",
            ));
        }
    }
    if !view.available {
        return Err(ActionError::new(
            409,
            /* i18n */ c"Provider verification is available on the PS5 only.",
        ));
    }
    if view.busy {
        return Err(ActionError::new(
            409,
            /* i18n */ c"Finish or cancel the current verification first.",
        ));
    }
    let target = ReturnTarget::parse(input)?;
    match name {
        b"viking-account" | b"viking-check" => account(name == b"viking-check", &target),
        b"pspkg-links" | b"pspkg-download" => unsafe {
            pspkg_action(name == b"pspkg-download", input, view)
        },
        b"link" => link_action(input, &target),
        _ => download_action(name == b"refresh", input, &target, error, capacity),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn browser_action(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let _lock = OrbitLock::acquire();
    let view = unsafe { RawView::locked() };
    match unsafe { action(&ActionInput(input), &view, error, capacity) } {
        Ok(()) => 202,
        Err(failure) => {
            if let Some(message) = failure
                .message
                .filter(|_| capacity != 0 && !error.is_null())
            {
                let bytes = message.to_bytes();
                let count = bytes.len().min(capacity - 1);
                unsafe {
                    ptr::copy_nonoverlapping(bytes.as_ptr(), error.cast(), count);
                    *error.add(count) = 0;
                }
            }
            failure.code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pspkg_choices_sort_descending_and_match_their_original_slots() {
        // pspkg display order is descending and ties keep original slots
        {
            let mut links: [PspkgLink; 3] = unsafe { std::mem::zeroed() };
            for (link, version) in links.iter_mut().zip([b"1.2", b"2.1", b"2.1"]) {
                set(&mut link.patch_version, version);
            }
            let sorted: Vec<_> = ordered_choices(&links)
                .into_iter()
                .map(|(index, _)| index)
                .collect();
            assert_eq!(sorted, [1, 2, 0]);

            // A suffix comparing equal stops the insertion, as in the C view.
            set(&mut links[1].patch_version, b"1x");
            set(&mut links[2].patch_version, b"1.3");
            let sorted: Vec<_> = ordered_choices(&links)
                .into_iter()
                .map(|(index, _)| index)
                .collect();
            assert_eq!(sorted, [0, 1, 2]);
        }
        // pspkg choice matching keeps original slots and uses last match
        {
            let mut links: [PspkgLink; 3] = unsafe { std::mem::zeroed() };
            set(&mut links[1].option_id, b"existing");
            set(&mut links[2].option_id, b"1");
            assert_eq!(selected_choice(&links, c"1").map(|(i, _)| i), Some(2));
            assert_eq!(
                selected_choice(&links, c"existing").map(|(i, _)| i),
                Some(1)
            );
            assert!(selected_choice(&links, c"03").is_none());
        }
    }
}
