use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;
use std::sync::atomic::AtomicBool;

use super::{
    extract::copy_text,
    release::{Release, text},
    remote_metadata::remote_mark_missing_locked,
    remote_routes::{remote_mirror_file, remote_mirror_locked},
    remote_saved::job_needs_browser,
    remote_url::browser_provider,
    state_lock::OrbitLock,
    transfer_http::Response,
};

type Job = c_void;
type Transfer = c_void;

#[repr(C)]
struct JobState {
    release: *const Release,
    mirror: *const c_char,
    first: *const c_char,
    cancel: *const AtomicBool,
    error: *mut c_char,
    error_cap: usize,
    filename_empty: bool,
    archive_ready: bool,
    prefer_torbox: bool,
    verified: bool,
    torbox: bool,
    direct_missing: bool,
    state_failed: bool,
}

#[repr(C)]
pub(super) struct Request {
    pub(super) job: *mut Job,
    pub(super) release: *mut Release,
    pub(super) response: *mut Response,
    pub(super) limit: *mut i64,
}

unsafe extern "C" {
    fn orbit_transfer_mirror_state_locked(job: *mut Job) -> JobState;
    fn orbit_transfer_mirror_request(transfer: *mut Transfer) -> Request;
    fn orbit_transfer_mirror_select_locked(job: *mut Job, id: *const c_char, torbox: bool);
    fn orbit_transfer_mirror_reset_locked(job: *mut Job, torbox: bool, browser: bool);
    fn orbit_transfer_mirror_provider_locked(job: *mut Job, browser: bool, result: c_uint);
    fn debrid_prepare_locked(
        release: *const Release,
        job: *mut Job,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn job_delete_partial_locked(job: *mut Job, error: *mut c_char, cap: usize) -> c_int;
    fn job_assign_remote_file_locked(
        job: *mut Job,
        release: *const Release,
        error: *mut c_char,
        cap: usize,
    ) -> bool;
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn provider_supported(release: *const c_void) -> bool;
    fn source_enabled_locked(release: *const c_void) -> bool;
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
}

const DOWNLOAD_MISSING: c_int = -2;

fn current_original(release: &Release) -> Release {
    let mut storage = Release::empty();
    let result = unsafe { release_find_into_locked(release.id.as_ptr(), &mut storage).as_ref() };
    if let Some(result) = result {
        return *result;
    }
    let mut saved = *release;
    if saved.remote_page && (saved.remote_choice[0] == 0 || saved.remote_provider_page[0] != 0) {
        saved.url[0] = 0;
    }
    saved
}

fn route_for(state: &JobState) -> Option<Release> {
    let release = unsafe { &*state.release };
    if unsafe { *state.mirror } == 0 {
        return Some(current_original(release));
    }
    let mut mirror = Release::empty();
    unsafe { remote_mirror_locked(release, state.mirror, &mut mirror, state.torbox) }
        .then_some(mirror)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_fallback_to_provider_locked(
    job: *mut Job,
    route: *const Release,
    result: c_uint,
) -> bool {
    let selected = unsafe { &*route };
    // An external PSPKG page can be opened by a user but has no native route.
    if selected.remote_provider_page[0] != 0
        && browser_provider(text(&selected.remote_provider_page).to_bytes()).is_empty()
    {
        return false;
    }
    let state = unsafe { orbit_transfer_mirror_state_locked(job) };
    if state.direct_missing || state.state_failed || !unsafe { source_enabled_locked(route.cast()) }
    {
        return false;
    }
    let browser = unsafe { job_needs_browser(route) };
    if !(browser || unsafe { provider_supported(route.cast()) })
        || unsafe { job_delete_partial_locked(job, state.error, state.error_cap) } != 0
    {
        return false;
    }
    unsafe { orbit_transfer_mirror_provider_locked(job, browser, result) };
    true
}

/// Drop the old partial and validators before requesting a different mirror.
#[unsafe(no_mangle)]
unsafe extern "C" fn job_advance_mirror_locked(job: *mut Job) -> bool {
    let state = unsafe { orbit_transfer_mirror_state_locked(job) };
    if state.archive_ready {
        return false;
    }
    let original = unsafe { &*state.release };
    let first = unsafe { CStr::from_ptr(state.first) };
    let current = unsafe { CStr::from_ptr(state.mirror) };
    let back_to_original = !first.is_empty() && first == current;
    let candidate = if back_to_original {
        current_original(original)
    } else {
        let mut candidate = Release::empty();
        let mut after = current.to_owned();
        loop {
            if !unsafe {
                super::remote_routes::remote_next_mirror_locked(
                    original,
                    after.as_ptr(),
                    &mut candidate,
                )
            } {
                return false;
            }
            if candidate.id() != first {
                break candidate;
            }
            after = candidate.id().to_owned();
        }
    };
    if unsafe { job_delete_partial_locked(job, state.error, state.error_cap) } != 0 {
        return false;
    }
    let id = if back_to_original {
        c""
    } else {
        candidate.id()
    };
    let prefer_torbox = state.torbox || state.prefer_torbox;
    unsafe { orbit_transfer_mirror_select_locked(job, id.as_ptr(), prefer_torbox) };
    let torbox = prefer_torbox
        && unsafe { debrid_prepare_locked(&candidate, job, state.error, state.error_cap) == 200 };
    let browser = !torbox && unsafe { job_needs_browser(&candidate) };
    unsafe { orbit_transfer_mirror_reset_locked(job, torbox, browser) };
    true
}

fn error(response: *mut Response, text: &[u8]) {
    let response = unsafe { &mut *response };
    unsafe { copy_text(response.error.as_mut_ptr(), response.error.len(), text) };
}

fn verify(request: &Request, selected: &JobState, candidate: &mut Release) -> c_int {
    let (error, cap) = {
        let response = unsafe { &mut *request.response };
        (response.error.as_mut_ptr(), response.error.len())
    };
    let pending = candidate.pending();
    let checked = if pending {
        let mut locator = Release::empty();
        unsafe { remote_download_resolve(candidate, &mut locator, selected.cancel, error, cap) }
    } else {
        let file = ptr::from_mut(candidate);
        unsafe { remote_download_verify(file, (*file).url.as_ptr(), selected.cancel, error, cap) }
    };
    if checked == DOWNLOAD_MISSING && (pending || !candidate.remote_page) {
        let _lock = OrbitLock::acquire();
        unsafe { remote_mark_missing_locked(candidate) };
    }
    checked
}

/// The saved job keeps its identity and output path while a route is verified.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_prepare_mirror(
    transfer: *mut Transfer,
    output: *mut Release,
    source_failed: *mut bool,
    direct_missing: *mut bool,
) -> bool {
    let request = unsafe { orbit_transfer_mirror_request(transfer) };
    let (selected, candidate) = {
        let _lock = OrbitLock::acquire();
        let selected = unsafe { orbit_transfer_mirror_state_locked(request.job) };
        let candidate = route_for(&selected);
        (selected, candidate)
    };
    let Some(mut candidate) = candidate else {
        unsafe { source_failed.write(true) };
        error(request.response, b"This mirror is no longer available.");
        return false;
    };
    if selected.torbox || selected.verified {
        unsafe { output.write(candidate) };
        return true;
    }
    let checked = verify(&request, &selected, &mut candidate);
    unsafe { output.write(candidate) };
    let release = unsafe { &mut *request.release };
    if checked != 0
        || !unsafe { remote_mirror_file(release, &candidate) }
        || (unsafe { *selected.mirror } == 0
            && release.filename[0] != 0
            && !super::remote_saved::same_file_name(
                text(&release.filename).to_bytes(),
                text(&candidate.filename).to_bytes(),
            ))
    {
        unsafe {
            direct_missing.write(checked == DOWNLOAD_MISSING);
            source_failed.write(true);
        }
        if unsafe { (*request.response).error[0] == 0 } {
            error(
                request.response,
                b"The mirror did not return the selected file.",
            );
        }
        return false;
    }
    if selected.filename_empty {
        let mut file = *release;
        file.filename = candidate.filename;
        file.remote_image_suffix_added = candidate.remote_image_suffix_added;
        file.format = candidate.format;
        file.compression = candidate.compression;
        file.size = candidate.size;
        let assigned = {
            let _lock = OrbitLock::acquire();
            let response = unsafe { &mut *request.response };
            unsafe {
                job_assign_remote_file_locked(
                    request.job,
                    &file,
                    response.error.as_mut_ptr(),
                    response.error.len(),
                )
            }
        };
        if !assigned {
            return false;
        }
        *release = file;
        unsafe { request.limit.write(file.size) };
    }
    release.url = candidate.url;
    release.filename = candidate.filename;
    release.remote_image_suffix_added = candidate.remote_image_suffix_added;
    true
}
