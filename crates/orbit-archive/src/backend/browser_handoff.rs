use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::atomic::AtomicBool,
};

use crate::pspkg::PspkgLink;

use super::super::super::{
    browser_pspkg::{
        Handoff, orbit_browser_pspkg_cached_locked, orbit_browser_pspkg_finish_download_locked,
        orbit_browser_pspkg_prepare_choice, orbit_browser_pspkg_try_torbox_locked,
        orbit_browser_pspkg_use_torbox,
    },
    extract::copy_text,
    http_response::Message,
    pspkg_mirrors,
    release::{Release, set, text},
    remote_public::remote_pspkg_route,
    remote_routes::{remote_mirror_file, remote_mirror_locked},
    state_lock::OrbitLock,
};
use super::{
    Download, REMOVED, Resolved, Work, active, lifecycle, orbit_browser_capture, queue,
    release_find_into_locked, remote_mark_missing_locked, selected, source_enabled_locked, state,
    viking_resolve_download,
};

const MISSING: c_int = -2;
const INTERACTIVE: c_int = 1;

#[repr(C)]
struct Choice {
    link: *const PspkgLink,
    storage: *const c_void,
    index: usize,
    intermediate: bool,
}

unsafe extern "C" {
    fn orbit_browser_pspkg_choice_locked() -> Choice;
    fn debrid_link_covered_locked(release: *const Release) -> bool;
    fn remote_direct_route_locked(release: *const Release, route: *mut Release) -> bool;
    fn remote_next_mirror_locked(
        release: *const Release,
        after: *const c_char,
        out: *mut Release,
    ) -> bool;
    fn remote_link_missing_locked(release: *const c_void) -> bool;
    fn remote_download_resolve(
        release: *mut Release,
        locator: *mut Release,
        cancel: *const AtomicBool,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn remote_download_verify(
        release: *mut Release,
        url: *const c_char,
        cancel: *const AtomicBool,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn remote_download_confirm_missing(url: *const c_char, cancel: *const AtomicBool) -> bool;
    fn orbit_browser_verify_community(
        release: *mut Release,
        locator: *const Release,
        url: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn remote_pspkg_identify_choice(release: *mut Release, url: *const c_char, index: usize);
    fn remote_browser_provider(url: *const c_char) -> *const c_char;
}

fn message(error: &mut Message, value: &CStr) {
    unsafe { copy_text(error.0.as_mut_ptr(), error.0.len(), value.to_bytes()) };
}

fn file_from(selected: &mut Release, file: &Release) {
    // A mirror supplies bytes. Keep the selected listing and provider identity.
    set(&mut selected.url, text(&file.url).to_bytes());
    set(&mut selected.filename, text(&file.filename).to_bytes());
    selected.remote_image_suffix_added = file.remote_image_suffix_added;
    set(&mut selected.format, text(&file.format).to_bytes());
    set(
        &mut selected.compression,
        text(&file.compression).to_bytes(),
    );
    set(
        &mut selected.archive_password,
        text(&file.archive_password).to_bytes(),
    );
    selected.size = file.size;
}

fn start_mirror(selected: &Release, candidate: &mut Release) -> Option<(bool, Option<CString>)> {
    let _lock = OrbitLock::acquire();
    let work = Work::locked();
    if let Some(mirror) = queue::mirror_locked(&work) {
        if !mirror.is_empty() {
            return unsafe { remote_mirror_locked(selected, mirror.as_ptr(), candidate, false) }
                .then_some((true, None));
        }
        let mut current = Resolved(Release::empty());
        let found = unsafe { release_find_into_locked(selected.id().as_ptr(), &mut current.0) };
        if let Some(original) = unsafe { found.as_ref() } {
            *candidate = *original;
        } else if candidate.remote_page
            && (candidate.remote_choice[0] == 0 || candidate.remote_provider_page[0] != 0)
        {
            candidate.url[0] = 0;
        }
        return Some((true, None));
    }
    let routed = unsafe { remote_direct_route_locked(selected, candidate) };
    let preferred = (routed && candidate.id() != selected.id()).then(|| candidate.id().to_owned());
    Some((false, preferred))
}

fn try_mirror(
    candidate: &mut Release,
    locator: &mut Release,
    error: &mut Message,
    work: &Work,
) -> c_int {
    let missing = {
        let _lock = OrbitLock::acquire();
        unsafe { remote_link_missing_locked(ptr::from_ref(candidate).cast()) }
    };
    if missing {
        return MISSING;
    }
    let cancel = work.cancel.cast();
    let error_buf = error.0.as_mut_ptr();
    let cap = error.0.len();
    let result = if candidate.pending() {
        unsafe { remote_download_resolve(candidate, locator, cancel, error_buf, cap) }
    } else {
        let url = text(&candidate.url).to_owned();
        unsafe { remote_download_verify(candidate, url.as_ptr(), cancel, error_buf, cap) }
    };
    if result != INTERACTIVE || text(&locator.source) != c"vikingfile" || !active() {
        return result;
    }
    let mut viking_missing = false;
    let checked = if unsafe {
        viking_resolve_download(locator, work.native, work.cancel, &mut viking_missing)
    } {
        unsafe {
            orbit_browser_verify_community(candidate, locator, locator.url.as_ptr(), error_buf, cap)
        }
    } else {
        -1
    };
    if checked == 0 {
        0
    } else if checked == crate::backend::remote_probe::BANNED {
        // Skip the provider page: the next mirror is tried instead.
        checked
    } else if viking_missing {
        MISSING
    } else {
        result
    }
}

fn next_mirror(
    selected: &Release,
    candidate: &mut Release,
    after: &mut CString,
    preferred: Option<&CStr>,
) -> bool {
    let _lock = OrbitLock::acquire();
    while unsafe { remote_next_mirror_locked(selected, after.as_ptr(), candidate) } {
        *after = candidate.id().to_owned();
        if preferred != Some(candidate.id()) {
            return true;
        }
    }
    false
}

#[derive(PartialEq, Eq)]
pub(super) enum Community {
    Failed,
    Found,
    Routed,
}

pub(super) fn community(download: &mut Download, work: &Work) -> Community {
    let primary = &mut download.release.0;
    let mut candidate = Resolved(*primary);
    let Some((queued, preferred)) = start_mirror(primary, &mut candidate.0) else {
        message(
            &mut download.error,
            /* i18n */ c"This mirror is no longer available.",
        );
        return Community::Failed;
    };
    let mut after = CString::default();
    let mut interactive = None;
    let mut all_missing = true;
    while active() {
        let mut locator = Resolved(Release::empty());
        let mut error = Message::new();
        let same = candidate.0.id() == primary.id();
        let result = try_mirror(&mut candidate.0, &mut locator.0, &mut error, work);
        if result == MISSING {
            let _lock = OrbitLock::acquire();
            unsafe { remote_mark_missing_locked(&candidate.0) };
            let current = Work::locked();
            if current.active()
                && selected(&current)
                && unsafe { source_enabled_locked(ptr::from_ref(&candidate.0).cast()) }
                && unsafe { debrid_link_covered_locked(&candidate.0) }
                && queue::recover_locked(primary, &candidate.0)
            {
                return Community::Routed;
            }
        } else {
            all_missing = false;
            if !error.text().is_empty() {
                message(&mut download.error, error.text());
            }
        }
        if result == 0
            && unsafe { remote_mirror_file(primary, &candidate.0) }
            && (!same
                || text(&primary.filename).is_empty()
                || crate::backend::remote_saved::same_file_name(
                    text(&primary.filename).to_bytes(),
                    text(&candidate.0.filename).to_bytes(),
                ))
        {
            file_from(primary, &candidate.0);
            let _lock = OrbitLock::acquire();
            lifecycle::stay_in_orbit_locked();
            return Community::Found;
        }
        if result == INTERACTIVE && interactive.is_none() && !candidate.0.id().is_empty() {
            interactive = Some((Resolved(candidate.0), locator));
        }
        if queued {
            break;
        }
        if preferred.as_deref() == Some(candidate.0.id()) && after.is_empty() {
            candidate.0 = *primary;
        } else if !next_mirror(primary, &mut candidate.0, &mut after, preferred.as_deref()) {
            break;
        }
    }
    if all_missing {
        message(&mut download.error, REMOVED);
    }
    let Some((mut route, mut locator)) = interactive.filter(|_| active()) else {
        return Community::Failed;
    };
    {
        let _lock = OrbitLock::acquire();
        let current = Work::locked();
        lifecycle::open_community_locked(
            (!current.cancelled).then(|| text(&locator.0.browser_url)),
        );
    }
    let mut validated = false;
    download.error.0[0] = 0;
    let captured = unsafe {
        orbit_browser_capture(
            &mut locator.0,
            &mut route.0,
            download.etag.as_mut_ptr(),
            download.modified.as_mut_ptr(),
            &mut validated,
            download.error.0.as_mut_ptr(),
            download.error.0.len(),
        )
    };
    if !captured
        || (route.0.id() != primary.id() && !unsafe { remote_mirror_file(primary, &route.0) })
    {
        return Community::Failed;
    }
    file_from(primary, &route.0);
    Community::Found
}

fn provider(url: &CStr) -> &'static CStr {
    // The canonical provider lookup returns fixed string literals.
    unsafe { CStr::from_ptr(remote_browser_provider(url.as_ptr())) }
}

fn pspkg_route(
    locator: &mut Download,
    choice: &PspkgLink,
    slot: usize,
    intermediate: bool,
    work: &Work,
) -> (bool, &'static CStr) {
    if !active() {
        return (false, c"");
    }
    if !text(&choice.provider).is_empty() {
        set(
            &mut locator.release.0.url,
            text(&choice.provider).to_bytes(),
        );
        return (true, c"");
    }
    if !text(&choice.option_id).is_empty() && !intermediate {
        set(&mut locator.release.0.url, text(&choice.url).to_bytes());
        return (true, c"");
    }
    let route = &mut locator.release.0;
    let result = unsafe {
        CStr::from_ptr(remote_pspkg_route(
            choice.url.as_ptr(),
            intermediate,
            work.cancel.cast::<AtomicBool>().as_ref(),
            route.url.as_mut_ptr(),
            route.url.len(),
            ptr::null_mut(),
        ))
    };
    if result.is_empty() {
        return (true, result);
    }
    if result != c"verify-required" {
        message(
            &mut locator.error,
            /* i18n */ c"The PSPKG provider link could not be resolved.",
        );
        return (false, result);
    }
    message(
        &mut locator.error,
        /* i18n */ c"Open this PSPKG link and complete verification again.",
    );
    let bound = intermediate
        && text(&choice.title_id).count_bytes() == 9
        && text(&choice.url).count_bytes() < route.browser_url.len();
    if !active() {
        return (false, result);
    }
    if !bound {
        if !work.desktop && intermediate {
            unsafe { super::probe_browser_open(choice.url.as_ptr()) };
        }
        return (false, result);
    }
    set(&mut route.title_id, text(&choice.title_id).to_bytes());
    set(&mut route.browser_url, text(&choice.url).to_bytes());
    unsafe { remote_pspkg_identify_choice(route, choice.url.as_ptr(), slot) };
    {
        let _lock = OrbitLock::acquire();
        state(
            c"waiting-link",
            /* i18n */ c"Complete PSPKG verification for this link in the browser.",
        );
    }
    let mut validated = false;
    let ok = unsafe {
        orbit_browser_capture(
            route,
            ptr::null_mut(),
            locator.etag.as_mut_ptr(),
            locator.modified.as_mut_ptr(),
            &mut validated,
            locator.error.0.as_mut_ptr(),
            locator.error.0.len(),
        )
    };
    if ok { (true, c"") } else { (false, result) }
}

pub(super) fn pspkg_download(work: Work, lock: OrbitLock) {
    let selection = unsafe { orbit_browser_pspkg_choice_locked() };
    // PspkgLink is a native value with inline fields. Snapshot it before releasing the lock.
    let choice = unsafe { ptr::read(selection.link) };
    let mut route = Resolved(*work.release());
    let mut locator = Download::new(route.0);
    let mut count = 0;
    let links = unsafe { orbit_browser_pspkg_cached_locked(&mut count) };
    if !links.is_null() {
        let links = unsafe { std::slice::from_raw_parts(links, count) };
        pspkg_mirrors::attach(&mut route.0, links, selection.index);
    }
    drop(lock);
    set(&mut locator.release.0.source, b"pspkg");
    locator.release.0.url[0] = 0;
    let (mut ok, route_status) = pspkg_route(
        &mut locator,
        &choice,
        selection.index,
        selection.intermediate,
        &work,
    );
    unsafe { orbit_browser_pspkg_prepare_choice(&mut route.0, &choice, selection.index) };
    let url = text(&locator.release.0.url).to_owned();
    let provider = if ok { provider(&url) } else { c"" };
    let provider_page = !provider.is_empty() || choice.external_page;
    let mut prefer_torbox = false;
    if provider_page {
        set(&mut route.0.remote_provider_page, url.to_bytes());
        route.0.url[0] = 0;
        prefer_torbox = unsafe { orbit_browser_pspkg_use_torbox(&route.0, &choice, url.as_ptr()) };
    }
    let cancel = work.cancel.cast();
    let mut missing = !provider.is_empty()
        && !prefer_torbox
        && unsafe { remote_download_confirm_missing(url.as_ptr(), cancel) };
    if missing {
        message(&mut locator.error, REMOVED);
        ok = false;
    }
    if ok && !provider_page {
        {
            let _lock = OrbitLock::acquire();
            state(
                c"validating",
                /* i18n */ c"Checking the PSPKG file before adding it to Downloads…",
            );
        }
        let result = unsafe {
            remote_download_verify(
                &mut route.0,
                url.as_ptr(),
                cancel,
                locator.error.0.as_mut_ptr(),
                locator.error.0.len(),
            )
        };
        missing = result == MISSING;
        ok = result == 0;
        if ok {
            prefer_torbox =
                unsafe { orbit_browser_pspkg_use_torbox(&route.0, &choice, url.as_ptr()) };
        }
    }
    let queued = {
        let _lock = OrbitLock::acquire();
        if ok && (provider_page || prefer_torbox) {
            ok = unsafe {
                orbit_browser_pspkg_try_torbox_locked(
                    &route.0,
                    selection.storage,
                    prefer_torbox,
                    choice.external_page,
                    locator.error.0.as_mut_ptr(),
                    locator.error.0.len(),
                )
            };
        }
        let current = Work::locked();
        let queued = unsafe { CStr::from_ptr(current.phase) } == c"queued";
        if ok && !provider.is_empty() && !queued && !current.cancelled() && selected(&current) {
            state(c"waiting-link", /* i18n */ c"Open Download on the provider page. Orbit will check the file before adding it to Downloads.");
        }
        queued
    };
    if ok && !provider.is_empty() && !queued && active() {
        let mut page = Resolved(route.0);
        let result = unsafe {
            remote_download_resolve(
                &mut route.0,
                &mut page.0,
                cancel,
                locator.error.0.as_mut_ptr(),
                locator.error.0.len(),
            )
        };
        missing = result == MISSING;
        let mut validated = result == 0;
        ok = validated;
        if result == INTERACTIVE && active() {
            ok = unsafe {
                orbit_browser_capture(
                    &mut page.0,
                    &mut route.0,
                    locator.etag.as_mut_ptr(),
                    locator.modified.as_mut_ptr(),
                    &mut validated,
                    locator.error.0.as_mut_ptr(),
                    locator.error.0.len(),
                )
            };
        }
        if ok && !validated {
            message(
                &mut locator.error,
                /* i18n */ c"The provider file could not be verified.",
            );
            ok = false;
        }
    }
    if !ok && !queued && active() {
        let fallback = pspkg_mirrors::routes(&route.0, c"").find_map(|mut mirror| {
            let mut page = Resolved(mirror);
            (active()
                && try_mirror(&mut mirror, &mut page.0, &mut locator.error, &work) == 0
                && unsafe { remote_mirror_file(&route.0, &mirror) })
            .then_some(mirror)
        });
        if let Some(mirror) = fallback {
            file_from(&mut route.0, &mirror);
            ok = true;
            missing = false;
        }
    }
    let lock = OrbitLock::acquire();
    unsafe {
        orbit_browser_pspkg_finish_download_locked(&Handoff {
            route: &route.0,
            storage: selection.storage,
            route_status: route_status.as_ptr(),
            etag: locator.etag.as_ptr(),
            modified: locator.modified.as_ptr(),
            error: locator.error.0.as_mut_ptr(),
            error_capacity: locator.error.0.len(),
            selected: selection.index,
            missing,
            ready_to_queue: ok,
        });
    }
    // Back to Orbit once the result is known: queued, or failed with a reason
    // (no space, wrong file) the person should read there.
    let home = super::home_after_locked(&Work::locked(), text(&route.0.game_id));
    lifecycle::finish_pspkg_locked(true);
    drop(lock);
    if let Some(home) = home {
        unsafe { super::probe_browser_open(home.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_mirror_keeps_the_selected_listing_and_provider_page() {
        let mut selected = Release::empty();
        set(&mut selected.id, b"selected");
        set(&mut selected.source, b"remote");
        set(
            &mut selected.browser_url,
            b"https://fixture.example/selection",
        );
        let mut mirror = Release::empty();
        set(&mut mirror.id, b"mirror");
        set(&mut mirror.source, b"akirabox");
        set(&mut mirror.browser_url, b"https://fixture.example/mirror");
        set(&mut mirror.url, b"https://fixture.example/file.pkg");
        set(&mut mirror.filename, b"file.pkg");
        mirror.size = 4096;

        file_from(&mut selected, &mirror);
        assert_eq!(selected.id(), c"selected");
        assert_eq!(text(&selected.source), c"remote");
        assert_eq!(
            text(&selected.browser_url),
            c"https://fixture.example/selection"
        );
        assert_eq!(text(&selected.url), c"https://fixture.example/file.pkg");
        assert_eq!(text(&selected.filename), c"file.pkg");
        assert_eq!(selected.size, 4096);
    }
}
