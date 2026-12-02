use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr, slice,
};

use crate::pspkg::{ContentKind, PspkgLink, content_kind, version};

use super::{
    browser_session::{lifecycle, worker},
    extract::copy_text,
    release::{Release, set, text},
    remote_metadata::FileMetadata,
    remote_saved::identify_pspkg_choice,
    state_lock::OrbitLock,
};

unsafe extern "C" {
    fn orbit_browser_state_locked(state: *const c_char, message: *const c_char);
    fn orbit_browser_queue_record_locked(job: *const c_void);
    fn orbit_browser_pspkg_torbox_requested_locked() -> bool;
    fn orbit_browser_pspkg_torbox_job(job: *const c_void) -> bool;
    fn orbit_browser_pspkg_status_locked(status: *const c_char);
    pub(super) fn orbit_browser_pspkg_cached_locked(count: *mut usize) -> *mut PspkgLink;
    fn debrid_size_allowed(size: i64) -> bool;
    fn debrid_cache_revision_locked(release: *const Release) -> u32;
    fn debrid_web_metadata(
        release: *const Release,
        revision: u32,
        check_account_list: bool,
        size: *mut i64,
        retry_at: *mut libc::time_t,
    ) -> bool;
    fn job_create_pspkg_torbox_locked(
        route: *const Release,
        storage: *const c_void,
        error: *mut c_char,
        capacity: usize,
        job: *mut *mut c_void,
    ) -> c_int;
    fn job_create_captured_locked(
        route: *const Release,
        storage: *const c_void,
        etag: *const c_char,
        modified: *const c_char,
        error: *mut c_char,
        capacity: usize,
        job: *mut *mut c_void,
    ) -> c_int;
}

const VERIFY_REQUIRED: &CStr = c"verify-required";

fn copy_if_present(to: &mut [c_char], from: &[c_char]) {
    if !text(from).is_empty() {
        set(to, text(from).to_bytes());
    }
}

fn prepare_choice(route: &mut Release, choice: &PspkgLink, index: usize) {
    if text(&choice.content_kind) == c"addon" {
        let group = text(&choice.group).to_bytes();
        let name = if content_kind(b"", b"", group, b"") == ContentKind::AddOn {
            group
        } else {
            [&choice.filename[..], &choice.label, &choice.edition]
                .into_iter()
                .map(text)
                .find(|value| !value.is_empty())
                .unwrap_or(c"")
                .to_bytes()
        };
        let title = [text(&route.title).to_bytes(), " · ".as_bytes(), name].concat();
        set(&mut route.title, &title);
    }
    copy_if_present(&mut route.archive_password, &choice.archive_password);
    copy_if_present(&mut route.format, &choice.format);
    copy_if_present(&mut route.remote_edition, &choice.edition);
    copy_if_present(&mut route.remote_version, &choice.version);
    copy_if_present(&mut route.remote_region, &choice.region);
    if choice.compression[0] != 0 {
        let compression = text(&choice.compression).to_bytes().to_ascii_lowercase();
        set(&mut route.compression, &compression);
    }
    if choice.size != 0 && !choice.size_exact {
        route.display_size = choice.size;
    }
    identify_pspkg_choice(route, text(&choice.url), index);
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_browser_pspkg_prepare_choice(
    route: *mut Release,
    choice: *const PspkgLink,
    index: usize,
) {
    unsafe { prepare_choice(&mut *route, &*choice, index) };
}

pub(super) fn identify_option(listing: &Release, link: &mut PspkgLink, index: usize) {
    let mut route = *listing;
    prepare_choice(&mut route, link, index);
    set(&mut link.option_id, route.id().to_bytes());
}

pub(super) fn update_metadata(link: &mut PspkgLink, info: &FileMetadata) {
    link.archive_requires_login = info.archive_requires_login;
    if link.format[0] == 0 {
        copy_if_present(&mut link.format, &info.format);
    }
    copy_if_present(&mut link.compression, &info.compression);
    if info.filename[0] != 0 {
        copy_if_present(&mut link.filename, &info.filename);
        let content = content_kind(
            text(&link.label).to_bytes(),
            text(&link.filename).to_bytes(),
            text(&link.group).to_bytes(),
            text(&link.edition).to_bytes(),
        );
        if content != ContentKind::Unknown && text(&link.content_kind) != c"addon" {
            set(&mut link.content_kind, content.name().to_bytes());
        }
        let parsed = version(
            text(&link.edition).to_bytes(),
            text(&link.filename).to_bytes(),
            false,
            link.version.len(),
        );
        set(
            &mut link.version,
            parsed.map_or(b"".as_slice(), str::as_bytes),
        );
    }
    if info.size != 0 {
        link.size = info.size;
        link.size_exact = info.exact;
    }
}

pub(super) fn update_provider(link: &mut PspkgLink, url: &CStr) {
    let url = url.to_bytes();
    set(&mut link.provider, url);
    let mut route = Release::empty();
    route.remote_page = true;
    if link.size_exact {
        route.size = link.size;
    }
    set(&mut route.filename, text(&link.filename).to_bytes());
    set(&mut route.remote_provider_page, url);
    let revision = {
        let _lock = OrbitLock::acquire();
        if link.archive_requires_login {
            0
        } else {
            unsafe { debrid_cache_revision_locked(&route) }
        }
    };
    link.torbox_size = 0;
    let cached = revision != 0
        && unsafe {
            debrid_web_metadata(
                &route,
                revision,
                !link.size_exact,
                &mut link.torbox_size,
                ptr::null_mut(),
            )
        };
    link.torbox_cached_revision = if cached { revision } else { 0 };
}

fn state(status: &CStr, message: &CStr) {
    unsafe { orbit_browser_state_locked(status.as_ptr(), message.as_ptr()) };
}

pub(super) fn cache_status(status: &CStr) {
    unsafe { orbit_browser_pspkg_status_locked(status.as_ptr()) };
}

fn available_choices(links: &[PspkgLink]) -> (&'static CStr, bool) {
    let mut usable = 0;
    let mut waiting = false;
    for link in links {
        let reason = text(&link.reason);
        let verify = reason == VERIFY_REQUIRED;
        usable += usize::from(link.option_id[0] != 0 && (reason.is_empty() || verify));
        waiting |= verify;
    }
    let status = if usable == 0 {
        if waiting {
            VERIFY_REQUIRED
        } else {
            c"rejected"
        }
    } else if usable < links.len() {
        c"partial"
    } else {
        c"ready"
    };
    (status, usable != 0)
}

fn cache_failure(cancelled: bool, current: bool, error: &CStr) -> &'static CStr {
    if cancelled {
        c"cancelled"
    } else if !current {
        c"scan-miss"
    } else {
        match error.to_bytes() {
            b"missing-page" => c"missing-page",
            b"no-anchors" => c"no-anchors",
            _ => VERIFY_REQUIRED,
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_browser_pspkg_finish_choices_locked(
    release: *const Release,
    links: *const PspkgLink,
    count: usize,
    ok: bool,
    cancelled: bool,
    error: *const c_char,
    native_failure: *const c_char,
) {
    if ok && !cancelled && worker::selected_locked() {
        let release = unsafe { &*release };
        let links = unsafe { slice::from_raw_parts(links, count) };
        let (status, usable) = available_choices(links);
        super::pspkg_sources::register(release, links);
        lifecycle::store_pspkg_choices_locked(links, Some(release.id()));
        cache_status(status);
        state(
            c"links-ready",
            if usable {
                c"PSPKG download choices are ready. Select one to continue."
            } else {
                c"PSPKG links need verification or were rejected by download policy."
            },
        );
        return;
    }
    let error = unsafe { CStr::from_ptr(error) };
    let native_failure = unsafe { CStr::from_ptr(native_failure) };
    let status = cache_failure(cancelled, !cancelled && worker::selected_locked(), error);
    cache_status(status);
    if !native_failure.is_empty() {
        state(c"failed", native_failure);
    } else {
        const PAGE_MISSING: &CStr = /* i18n */ c"The PSPKG download page is missing.";
        const NO_ANCHORS: &CStr = /* i18n */
            c"PSPKG verification completed without usable download links.";
        let message = match status.to_bytes() {
            b"missing-page" => PAGE_MISSING,
            b"no-anchors" => NO_ANCHORS,
            _ if !error.is_empty() => error,
            _ =>
            /* i18n */
            {
                c"PSPKG verification stopped."
            }
        };
        state(if cancelled { c"cancelled" } else { c"failed" }, message);
    }
    if cancelled {
        let mut count = 0;
        let links = unsafe { orbit_browser_pspkg_cached_locked(&mut count) };
        for link in unsafe { slice::from_raw_parts_mut(links, count) } {
            if text(&link.reason) == c"resolving" {
                set(&mut link.reason, b"provider-unavailable");
            }
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_browser_pspkg_use_torbox(
    route: *const Release,
    choice: *const PspkgLink,
    provider_url: *const c_char,
) -> bool {
    let _lock = OrbitLock::acquire();
    let choice = unsafe { &*choice };
    let provider_url = unsafe { CStr::from_ptr(provider_url) };
    unsafe {
        let mut candidate = Release::empty();
        orbit_browser_pspkg_torbox_requested_locked()
            && super::remote_routes::remote_torbox_route_locked(route, &mut candidate)
            && (candidate.id() != (*route).id()
                || text(&choice.provider) != provider_url
                || choice.torbox_cached_revision == 0
                || choice.torbox_cached_revision != debrid_cache_revision_locked(route)
                || debrid_size_allowed(choice.torbox_size))
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_browser_pspkg_try_torbox_locked(
    route: *const Release,
    storage: *const c_void,
    prefer_torbox: bool,
    external_page: bool,
    error: *mut c_char,
    capacity: usize,
) -> bool {
    if prefer_torbox && !lifecycle::cancelled_locked() && worker::selected_locked() {
        let mut job = ptr::null_mut();
        let code =
            unsafe { job_create_pspkg_torbox_locked(route, storage, error, capacity, &mut job) };
        if code == 201 && !job.is_null() && unsafe { orbit_browser_pspkg_torbox_job(job) } {
            const QUEUED: &CStr = /* i18n */
                c"The PSPKG provider has been added to Downloads through TorBox.";
            unsafe { orbit_browser_queue_record_locked(job) };
            state(c"queued", QUEUED);
            return false;
        }
        if !external_page {
            unsafe { copy_text(error, capacity, b"") };
        }
    }
    if external_page {
        if unsafe { CStr::from_ptr(error) }.is_empty() {
            const UNSUPPORTED: &CStr = /* i18n */
                c"TorBox does not support this PSPKG provider.";
            unsafe { copy_text(error, capacity, UNSUPPORTED.to_bytes()) };
        }
        return false;
    }
    true
}

#[repr(C)]
pub(super) struct Handoff {
    pub(super) route: *const Release,
    pub(super) storage: *const c_void,
    pub(super) route_status: *const c_char,
    pub(super) etag: *const c_char,
    pub(super) modified: *const c_char,
    pub(super) error: *mut c_char,
    pub(super) error_capacity: usize,
    pub(super) selected: usize,
    pub(super) missing: bool,
    pub(super) ready_to_queue: bool,
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_browser_pspkg_finish_download_locked(
    request: *const Handoff,
) {
    if worker::queued_locked() {
        return;
    }
    let request = unsafe { &*request };
    let reason = if request.missing {
        c"missing-page"
    } else {
        unsafe { CStr::from_ptr(request.route_status) }
    };
    if !reason.is_empty() {
        let mut count = 0;
        let links = unsafe { orbit_browser_pspkg_cached_locked(&mut count) };
        if let Some(link) =
            unsafe { slice::from_raw_parts_mut(links, count) }.get_mut(request.selected)
        {
            set(&mut link.reason, reason.to_bytes());
        }
    }
    if lifecycle::cancelled_locked() {
        state(
            c"cancelled",
            c"PSPKG verification cancelled. No download was added.",
        );
    } else if !worker::selected_locked() {
        state(
            c"failed",
            /* i18n */ c"The source or catalogue option changed. Fetch PSPKG links again.",
        );
    } else if request.ready_to_queue {
        let mut job = ptr::null_mut();
        let code = unsafe {
            job_create_captured_locked(
                request.route,
                request.storage,
                request.etag,
                request.modified,
                request.error,
                request.error_capacity,
                &mut job,
            )
        };
        if code == 201 && !job.is_null() {
            const QUEUED: &CStr = /* i18n */
                c"The verified PSPKG file has been added to Downloads.";
            unsafe { orbit_browser_queue_record_locked(job) };
            state(c"queued", QUEUED);
        } else {
            state(c"failed", unsafe { CStr::from_ptr(request.error) });
        }
    } else {
        const STOPPED: &CStr = c"PSPKG verification stopped. Try this link again.";
        let message = unsafe { CStr::from_ptr(request.error) };
        state(
            c"failed",
            if message.is_empty() { STOPPED } else { message },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice() -> PspkgLink {
        // The shared native choice consists of zero-valid arrays and scalars.
        unsafe { std::mem::zeroed() }
    }

    #[test]
    fn cache_distinguishes_usable_waiting_and_rejected_choices() {
        let mut links = [choice(), choice()];
        assert_eq!(available_choices(&links), (c"rejected", false));
        set(&mut links[0].reason, VERIFY_REQUIRED.to_bytes());
        assert_eq!(available_choices(&links), (VERIFY_REQUIRED, false));
        set(&mut links[0].option_id, b"stable");
        assert_eq!(available_choices(&links), (c"partial", true));
        set(&mut links[1].option_id, b"other");
        assert_eq!(available_choices(&links), (c"ready", true));
        set(&mut links[1].reason, b"provider-unavailable");
        assert_eq!(available_choices(&links), (c"partial", true));
    }

    #[test]
    fn cancellation_takes_precedence_over_stale_choice_and_provider_errors() {
        assert_eq!(cache_failure(true, false, c"missing-page"), c"cancelled");
        assert_eq!(cache_failure(false, false, c"no-anchors"), c"scan-miss");
        assert_eq!(cache_failure(false, true, c"no-anchors"), c"no-anchors");
        assert_eq!(
            cache_failure(false, true, c"network-error"),
            VERIFY_REQUIRED
        );
    }

    #[test]
    fn enriching_an_addon_keeps_the_classification_and_reuses_choice_identity() {
        let mut link = choice();
        set(&mut link.content_kind, b"addon");
        set(&mut link.group, b"DLC");
        set(&mut link.url, b"https://pspkg.com/example");
        let mut metadata = FileMetadata::EMPTY;
        set(&mut metadata.filename, b"Game v1.10.zip");
        set(&mut metadata.compression, b"ZIP");
        metadata.size = 100;
        metadata.archive_requires_login = true;
        update_metadata(&mut link, &metadata);
        assert_eq!(text(&link.content_kind), c"addon");
        assert_eq!(text(&link.version), c"1.10");
        assert!(link.archive_requires_login);

        let mut listing = Release::empty();
        set(&mut listing.title, b"Fixture");
        set(&mut listing.id, b"listing");
        let mut route = listing;
        prepare_choice(&mut route, &link, 2);
        set(&mut listing.remote_version, b"1.10");
        identify_pspkg_choice(&mut listing, text(&link.url), 2);
        assert_eq!(text(&route.title).to_bytes(), "Fixture · DLC".as_bytes());
        assert_eq!(text(&route.compression), c"zip");
        assert_eq!(route.display_size, 100);
        assert_eq!(route.id(), listing.id());
    }
}
