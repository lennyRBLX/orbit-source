//! Queue entry points share route admission, drive identity checks and the same
//! persistence transaction, whether called by HTTP, the browser or Library.
use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr::{self, NonNull},
};

use super::{
    Reply, check_destination, filenames_overlap, orbit_queue_action_at, orbit_queue_action_count,
    orbit_queue_action_job, orbit_queue_stopping, publish_locked, state_save_locked,
};
use crate::backend::{
    debrid_resolve::debrid_job_account_locked,
    links::link_release_valid,
    queue_storage::{
        Drive as DriveIdentity, JobPaths, fits, job_space_needed, orbit_queue_drive,
        orbit_queue_job_paths, orbit_queue_job_remaining, orbit_queue_job_removable,
    },
    release::{Release, text},
    remote_routes::{Delivery, LiveCatalog, remote_mirror_locked, remote_torbox_route_locked},
    remote_saved::job_needs_browser,
    remote_url::{browser_provider, external_page},
    storage::{Drive, storage_rebind_locked},
};

const STOPPING: &CStr = c"Orbit is stopping. Reconnect after restarting it.";
const NO_SOURCE: &CStr = c"This download option is no longer available.";
const HELD: &CStr = c"Another file operation is using this.";
const NO_SPACE: &CStr =
    c"Not enough space after unfinished downloads. Free space or cancel a queued download.";
const NO_UNPACK_SPACE: &CStr = /* i18n */ c"Not enough free space to unpack this download. Free up space on its drive, then select Resume. The downloaded archive was kept.";
const DELIVERY: &CStr = /* i18n */ c"Choose direct or torbox delivery.";
const TORBOX_ACCOUNT: &CStr = /* i18n */
    c"Reconnect the original TorBox account before resuming.";
const PSPKG_UNSUPPORTED: &CStr = /* i18n */ c"TorBox does not support this PSPKG provider.";

#[repr(C)]
struct CreationCandidate {
    job: *const c_void,
    id: *const c_char,
    release: *const c_char,
    storage: *const c_char,
    status: *const c_char,
    order: c_uint,
}

unsafe extern "C" {
    fn orbit_queue_creation_candidate(index: usize) -> CreationCandidate;
}

struct Candidates {
    destination: *const c_void,
    count: usize,
}

impl Candidates {
    // These functions run with orbit.mutex held, which pins the queue slots.
    fn new(destination: *const c_void) -> Self {
        Self {
            destination,
            count: unsafe { orbit_queue_action_count() },
        }
    }

    fn iter(&self) -> impl Iterator<Item = CreationCandidate> + '_ {
        (0..self.count).map(|index| unsafe { orbit_queue_creation_candidate(index) })
    }
}

fn creation_slot(
    candidates: Candidates,
    release_id: &CStr,
    storage_id: &CStr,
    link: bool,
    limit: usize,
) -> Result<(Option<usize>, u32), &'static CStr> {
    let mut unused = None;
    let mut finished = None;
    let mut last_order = 0;
    let destination = unsafe { orbit_queue_job_paths(candidates.destination) };
    for (index, candidate) in candidates.iter().enumerate() {
        let id = unsafe { CStr::from_ptr(candidate.id) };
        if id.is_empty() {
            unused.get_or_insert(index);
            continue;
        }
        last_order = last_order.max(candidate.order);
        let release = unsafe { CStr::from_ptr(candidate.release) };
        let status = unsafe { CStr::from_ptr(candidate.status) };
        let paths = unsafe { orbit_queue_job_paths(candidate.job) };
        let (same_drive, overlaps) = target_relation(&paths, &destination);
        if release != release_id
            && !matches!(status.to_bytes(), b"complete" | b"cancelled")
            && overlaps
        {
            return Err(
                c"Another download uses this filename on that drive. Open Downloads to manage it.",
            );
        }
        if release != release_id || unsafe { CStr::from_ptr(candidate.storage) } != storage_id {
            continue;
        }
        // Retain history for a cancelled job that owns a different drive.
        if status == c"cancelled" && !same_drive {
            continue;
        }
        if unsafe { orbit_queue_job_removable(candidate.job) } {
            finished = Some(index);
            continue;
        }
        return Err(if status == c"cancelled" {
            c"Open Downloads to resume this cancelled download, or reconnect its original drive and delete the partial file before downloading again."
        } else if link {
            c"This link is already in Downloads for that drive."
        } else {
            c"This release already has a job on that drive. Open Downloads to resume or retry it."
        });
    }
    let slot = finished.or(unused);
    if slot.is_none() && candidates.count >= limit {
        return Err(c"Queue is full. Clear finished or cancelled history to make room.");
    }
    Ok((slot, last_order))
}

fn target_relation(a: &JobPaths, b: &JobPaths) -> (bool, bool) {
    let same = a.drive.same_root(&b.drive);
    let overlap = same && filenames_overlap(a.filename().to_bytes(), b.filename().to_bytes());
    (same, overlap)
}

pub(super) fn destination_claimed(destination: *const c_void) -> bool {
    let rows = Candidates::new(destination);
    let paths = unsafe { orbit_queue_job_paths(destination) };
    rows.iter().any(|row| {
        let active = unsafe { *row.id != 0 && CStr::from_ptr(row.status) != c"complete" };
        active && target_relation(&unsafe { orbit_queue_job_paths(row.job) }, &paths).1
    })
}

#[repr(C)]
struct Config {
    limit: usize,
    desktop: bool,
    extraction: bool,
}

#[repr(C)]
struct Resume {
    release: *const Release,
    inspected: i64,
    torbox: bool,
    browser: bool,
    archive_ready: bool,
    packed: bool,
}

#[repr(C)]
struct DraftInit {
    release: *const Release,
    replacement: *const c_void,
    storage: *const c_char,
    etag: *const c_char,
    modified: *const c_char,
    status: *const c_char,
    order: u32,
    packed: bool,
}

unsafe extern "C" {
    fn orbit_queue_config_locked() -> Config;
    fn orbit_queue_resume_view(job: *const c_void) -> Resume;
    fn orbit_queue_allocate_draft() -> *mut c_void;
    fn orbit_queue_draft_job(draft: *mut c_void) -> *mut c_void;
    fn orbit_queue_draft_target(
        job: *mut c_void,
        root: *const c_char,
        filename: *const c_char,
        device: u64,
        inode: u64,
    );
    fn orbit_queue_set_mirror(job: *mut c_void, id: *const c_char, first: bool, torbox: bool);
    fn orbit_queue_set_route(job: *mut c_void, missing: bool, browser: bool);
    fn orbit_queue_init_draft(job: *mut c_void, init: *const DraftInit);
    fn orbit_queue_draft_stream(job: *mut c_void);
    fn orbit_bundle_set_install(job: *mut c_void, after: *const c_char);
    fn orbit_queue_install_draft(
        draft: *mut c_void,
        slot: usize,
        append: bool,
        delivery: *const c_char,
    ) -> *mut c_void;
    fn orbit_queue_rollback_draft(draft: *const c_void, slot: *mut c_void);
    fn orbit_queue_replacement_path(replacement: *const c_void) -> *const c_char;
    fn orbit_queue_can_save() -> bool;

    fn source_enabled_locked(release: *const c_void) -> bool;
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn remote_link_missing_locked(release: *const c_void) -> bool;
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn storage_hold_conflict_locked(job: *const c_void) -> bool;
    fn storage_mark_locked(job: *mut c_void) -> bool;
    fn storage_open(job: *const c_void) -> c_int;
    fn storage_check_writable(fd: c_int) -> c_int;
    fn debrid_default_locked(release: *const Release) -> bool;
    fn debrid_link_covered_locked(release: *const Release) -> bool;
    fn debrid_prepare_locked(
        release: *const Release,
        job: *mut c_void,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
}

pub(super) unsafe fn resume_source(job: *mut c_void) -> Result<(), &'static CStr> {
    if unsafe { storage_hold_conflict_locked(job) } {
        return Err(HELD);
    }
    let view = unsafe { orbit_queue_resume_view(job) };
    if !unsafe { source_enabled_locked(view.release.cast()) }
        || (!view.torbox && !view.browser && !unsafe { provider_supported(view.release.cast()) })
    {
        return Err(NO_SOURCE);
    }
    if view.torbox && !unsafe { debrid_job_account_locked(job) } {
        return Err(TORBOX_ACCOUNT);
    }
    Ok(())
}

pub(super) unsafe fn resume_storage(job: *mut c_void) -> Result<(), &'static CStr> {
    if !unsafe { storage_rebind_locked(job) } {
        return Err(c"Reconnect the original destination drive.");
    }
    let paths = unsafe { orbit_queue_job_paths(job) };
    let drive = Drive::find(paths.drive.id()).ok_or(NO_SPACE)?;
    let current = DriveIdentity::selected(&drive);
    if !current.matches(&paths.drive)
        || !fits(&current, unsafe { orbit_queue_job_remaining(job) }, job)
    {
        return Err(NO_SPACE);
    }
    let view = unsafe { orbit_queue_resume_view(job) };
    let release = unsafe { &*view.release };
    if view.archive_ready && release.compression[0] != 0 && !view.packed {
        let unpack = if view.inspected > 0 {
            view.inspected
        } else {
            release.extracted_size
        };
        if unpack > 0 && !fits(&current, unpack as u64, job) {
            return Err(NO_UNPACK_SPACE);
        }
    }
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_resumable_cancel_locked(job: *const c_void) -> bool {
    let paths = unsafe { orbit_queue_job_paths(job) };
    paths.status() == b"cancelled"
        && !unsafe { orbit_queue_job_removable(job) }
        && Drive::find(paths.drive.id())
            .is_some_and(|drive| DriveIdentity::selected(&drive).matches(&paths.drive))
}

struct Draft(NonNull<c_void>);

impl Draft {
    fn new() -> Option<Self> {
        NonNull::new(unsafe { orbit_queue_allocate_draft() }).map(Self)
    }

    fn job(&self) -> *mut c_void {
        unsafe { orbit_queue_draft_job(self.0.as_ptr()) }
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr()) };
    }
}

/// Applied to the unpublished draft. A predecessor of Some(c"") starts
/// an auto-install chain even when there is no earlier job.
#[derive(Default, Clone, Copy)]
pub(in crate::backend) struct InitialInstall<'a> {
    pub(in crate::backend) stream: Option<bool>,
    pub(in crate::backend) after: Option<&'a CStr>,
}

struct Creation<'a> {
    install: InitialInstall<'a>,
    release: &'a Release,
    recovery: Option<&'a Release>,
    pin: *const c_void,
    replacement: *const c_void,
    storage: *const c_char,
    etag: *const c_char,
    modified: *const c_char,
    torbox: bool,
    dry_run: bool,
}

impl<'a> Creation<'a> {
    fn new(release: &'a Release, storage: *const c_char) -> Self {
        Self {
            install: InitialInstall::default(),
            release,
            recovery: None,
            pin: ptr::null(),
            replacement: ptr::null(),
            storage,
            etag: c"".as_ptr(),
            modified: c"".as_ptr(),
            torbox: false,
            dry_run: false,
        }
    }

    unsafe fn pinned(release: &'a Release, pin: *const c_void) -> Self {
        let drive = unsafe { orbit_queue_drive(pin) };
        Self {
            pin,
            ..Self::new(release, drive.id().as_ptr())
        }
    }

    fn route(&self, job: *mut c_void, reply: &Reply) -> Result<bool, c_int> {
        let catalog = LiveCatalog;
        let release = self.release;
        let recovery = self.recovery.is_some();
        let pinned = !self.pin.is_null();
        let torbox = self.torbox && self.prepare_torbox(&catalog, job, reply);
        if self.torbox && !torbox {
            if recovery || text(&release.source) == c"link" {
                return Err(409);
            }
            reply.fail(0, c"");
        }
        if !torbox
            && (!pinned || self.dry_run)
            && unsafe { remote_link_missing_locked(ptr::from_ref(release).cast()) }
            && catalog.next(release, c"", false).is_none()
        {
            return Err(reply.conflict(c"The source no longer has this file. Choose another download option if there is one."));
        }

        let source = text(&release.source);
        let mut alternate = Release::empty();
        let direct = if !torbox
            && !pinned
            && source == c"remote"
            && let Some(route) = Delivery::Direct.select(&catalog, release)
            && route.id() != release.id()
            && unsafe { remote_mirror_locked(release, route.id().as_ptr(), &mut alternate, false) }
        {
            unsafe { orbit_queue_set_mirror(job, alternate.id().as_ptr(), true, false) };
            &alternate
        } else {
            release
        };
        let browser = !torbox && !pinned && unsafe { job_needs_browser(direct) };
        unsafe { orbit_queue_set_route(job, recovery, browser) };
        if !torbox && !browser && !unsafe { provider_supported(ptr::from_ref(direct).cast()) } {
            let supports_browser =
                unsafe { provider_browser_supported(ptr::from_ref(release).cast()) };
            if !self.dry_run || !supports_browser {
                return Err(reply.conflict(if !supports_browser {
                    c"This provider does not support direct console downloads yet."
                } else if matches!(source.to_bytes(), b"akirabox" | b"vikingfile") {
                    c"Complete verification if shown, then wait. Orbit will check the generated download link automatically."
                } else {
                    c"Open this option's download page on PS5 first, select Download, then return to Orbit."
                }));
            }
        }
        Ok(torbox)
    }

    fn prepare_torbox(&self, catalog: &LiveCatalog, job: *mut c_void, reply: &Reply) -> bool {
        let mut pspkg = Release::empty();
        let route = if let Some(recovery) = self.recovery {
            Some(recovery)
        } else if text(&self.release.source) == c"link" && self.release.browser_url[0] != 0 {
            Some(self.release)
        } else if self.release.remote_choice[0] != 0 {
            unsafe { remote_torbox_route_locked(self.release, &mut pspkg) }.then_some(&pspkg)
        } else {
            Delivery::Torbox.select(catalog, self.release)
        };
        let Some(route) = route else {
            return false;
        };
        if unsafe { debrid_prepare_locked(route, job, reply.error, reply.capacity) } != 200 {
            return false;
        }
        let missing = unsafe { remote_link_missing_locked(ptr::from_ref(route).cast()) };
        unsafe { orbit_queue_set_route(job, missing, false) };
        if self.release.id() != route.id() {
            unsafe {
                orbit_queue_set_mirror(job, route.id().as_ptr(), self.recovery.is_none(), true)
            };
        }
        true
    }

    fn check_destination(
        &self,
        job: *mut c_void,
        drive: &Drive,
        reply: &Reply,
    ) -> Result<(), c_int> {
        let fd = unsafe { storage_open(job) };
        if fd < 0 {
            return Err(reply.conflict(c"Cannot open the selected homebrew folder."));
        }
        let dir = unsafe { OwnedFd::from_raw_fd(fd) };
        let path = (!self.replacement.is_null())
            .then(|| unsafe { CStr::from_ptr(orbit_queue_replacement_path(self.replacement)) });
        if !check_destination(
            dir.as_raw_fd(),
            text(&self.release.filename),
            &drive.root,
            path,
            job,
            self.dry_run,
        ) {
            return Err(reply.conflict(
                c"A destination or partial file already exists. Orbit will not overwrite it.",
            ));
        }
        if !self.dry_run && unsafe { storage_check_writable(fd) } != 0 {
            return Err(reply.conflict(c"Destination is missing or not writable."));
        }
        Ok(())
    }

    fn prepare(
        &self,
        draft: &Draft,
        config: Config,
        reply: &Reply,
    ) -> Result<(Option<usize>, bool), c_int> {
        let release = self.release;
        if !unsafe { source_enabled_locked(ptr::from_ref(release).cast()) } {
            return Err(reply.conflict(NO_SOURCE));
        }
        let job = draft.job();
        let torbox = self.route(job, reply)?;
        if config.desktop {
            return Err(reply.conflict(
                c"Desktop preview cannot download games. Connect to Orbit on your PS5.",
            ));
        }
        if !unsafe { orbit_queue_can_save() } {
            return Err(reply.fail(503, c"Queue state cannot be saved. Check console storage."));
        }
        let id = unsafe { CStr::from_ptr(self.storage) };
        let drive = Drive::find(id)
            .ok_or_else(|| reply.conflict(c"Selected storage is not connected or writable."))?;
        let identity = DriveIdentity::selected(&drive);
        if !self.pin.is_null() && !identity.same_root(&unsafe { orbit_queue_drive(self.pin) }) {
            return Err(reply.conflict(c"The selected drive changed. Start verification again."));
        }
        unsafe {
            orbit_queue_draft_target(
                job,
                drive.root.as_ptr(),
                release.filename.as_ptr(),
                drive.device,
                drive.inode,
            )
        };
        if unsafe { storage_hold_conflict_locked(job) } {
            return Err(reply.conflict(HELD));
        }
        let link = text(&release.source) == c"link";
        let (slot, order) =
            creation_slot(Candidates::new(job), release.id(), id, link, config.limit)
                .map_err(|message| reply.conflict(message))?;
        if !fits(&identity, unsafe { job_space_needed(release) }, ptr::null()) {
            return Err(reply.conflict(NO_SPACE));
        }
        let init = DraftInit {
            release,
            replacement: self.replacement,
            storage: self.storage,
            etag: self.etag,
            modified: self.modified,
            status: if self.replacement.is_null() {
                c"queued"
            } else {
                c"paused"
            }
            .as_ptr(),
            order: order.wrapping_add(1),
            packed: (release.pending() || release.compression[0] != 0) && !config.extraction,
        };
        unsafe { orbit_queue_init_draft(job, &init) };
        // Single PKG files for the internal drive install straight from their
        // link: the installer's app.pkg is the only copy.
        let stream = self.install.stream.unwrap_or_else(|| {
            crate::backend::package_stream::default_for(release, id, !self.replacement.is_null())
        });
        if stream {
            unsafe { orbit_queue_draft_stream(job) };
        }
        if let Some(after) = self.install.after {
            unsafe { orbit_bundle_set_install(job, after.as_ptr()) };
        }
        self.check_destination(job, &drive, reply)?;
        Ok((slot, torbox))
    }

    fn create(&self, reply: &Reply, result: *mut *mut c_void) -> c_int {
        if unsafe { orbit_queue_stopping() } {
            return reply.fail(503, STOPPING);
        }
        let Some(draft) = Draft::new() else {
            return reply.fail(503, c"Queue state cannot be saved. Check console storage.");
        };
        let config = unsafe { orbit_queue_config_locked() };
        let (slot, torbox) = match self.prepare(&draft, config, reply) {
            Ok(prepared) => prepared,
            Err(status) => return status,
        };
        if self.dry_run {
            return 200;
        }
        let index = slot.unwrap_or_else(|| unsafe { orbit_queue_action_count() });
        let delivery = if torbox { c"torbox" } else { c"direct" }.as_ptr();
        let new_job = unsafe {
            storage_mark_locked(draft.job());
            orbit_queue_install_draft(draft.0.as_ptr(), index, slot.is_none(), delivery)
        };
        if unsafe { state_save_locked() } != 0 {
            unsafe { orbit_queue_rollback_draft(draft.0.as_ptr(), new_job) };
            return reply.fail(503, c"Could not persist the queue.");
        }
        if !result.is_null() {
            unsafe { result.write(new_job) };
        }
        crate::backend::package_receipts::history_changed();
        unsafe { publish_locked(new_job, c"queued") };
        201
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_delivery_locked(
    id: *const c_char,
    storage: *const c_char,
    delivery: *const c_char,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    unsafe {
        create_delivery_locked(
            id,
            storage,
            delivery,
            InitialInstall::default(),
            error,
            capacity,
            result,
        )
    }
}

pub(in crate::backend) unsafe fn create_delivery_locked(
    id: *const c_char,
    storage: *const c_char,
    delivery: *const c_char,
    install: InitialInstall<'_>,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    let reply = Reply { error, capacity };
    let requested = if delivery.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(delivery) }
    };
    if !matches!(requested.to_bytes(), b"" | b"auto" | b"direct" | b"torbox") {
        return reply.fail(400, DELIVERY);
    }
    let mut scratch = Release::empty();
    let release = unsafe { release_find_into_locked(id, &mut scratch) };
    // HTTP resolves "auto" before taking the lock (it may ask TorBox). Here,
    // with the lock held, automatic delivery uses TorBox only for files the
    // catalogue already knows are cached.
    let torbox = requested == c"torbox"
        || (matches!(requested.to_bytes(), b"" | b"auto")
            && unsafe { debrid_default_locked(release) });
    if unsafe { orbit_queue_stopping() } {
        return reply.fail(503, STOPPING);
    }
    let Some(release) = (unsafe { release.as_ref() }) else {
        return reply.fail(404, c"Unknown curated release.");
    };
    Creation {
        install,
        torbox,
        ..Creation::new(release, storage)
    }
    .create(&reply, result)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_locked(
    id: *const c_char,
    storage: *const c_char,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    unsafe { job_create_delivery_locked(id, storage, ptr::null(), error, capacity, result) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_replacement_locked(
    release: *const Release,
    drive: *const c_void,
    replacement: *const c_void,
    preview: bool,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    let reply = Reply { error, capacity };
    let release = unsafe { &*release };
    if (0..unsafe { orbit_queue_action_count() })
        .any(|index| unsafe { orbit_queue_action_job(orbit_queue_action_at(index)).replacement })
    {
        const MESSAGE: &CStr = /* i18n */
            c"Another Library operation is in progress. Wait for it to finish.";
        return reply.conflict(MESSAGE);
    }
    if release.compression[0] != 0
        && (!unsafe { orbit_queue_config_locked() }.extraction || release.extracted_size == 0)
    {
        const MESSAGE: &CStr = /* i18n */
            c"Enable extraction and choose a build with a known extracted size.";
        return reply.conflict(MESSAGE);
    }
    Creation {
        replacement,
        dry_run: preview,
        ..unsafe { Creation::pinned(release, drive) }
    }
    .create(&reply, result)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_torbox_recovery_locked(
    release: *const Release,
    route: *const Release,
    pin: *const c_void,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    if !unsafe { source_enabled_locked(route.cast()) && debrid_link_covered_locked(route) } {
        return 409;
    }
    let input = Creation {
        recovery: Some(unsafe { &*route }),
        torbox: true,
        ..unsafe { Creation::pinned(&*release, pin) }
    };
    input.create(&Reply { error, capacity }, result)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_check_capture_locked(
    release: *const Release,
    pin: *const c_void,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    Creation {
        dry_run: true,
        ..unsafe { Creation::pinned(&*release, pin) }
    }
    .create(&Reply { error, capacity }, ptr::null_mut())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_captured_locked(
    release: *const Release,
    pin: *const c_void,
    etag: *const c_char,
    modified: *const c_char,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    let reply = Reply { error, capacity };
    let release = unsafe { &*release };
    let verified = if release.remote_page && text(&release.source) == c"remote" {
        (unsafe { provider_supported(ptr::from_ref(release).cast()) })
            && release.filename[0] != 0
            && release.size > 0
    } else {
        unsafe {
            provider_capture_url(release, release.url.as_ptr()) && (*etag != 0 || *modified != 0)
        }
    };
    if !verified {
        const MESSAGE: &CStr = /* i18n */ c"The provider file has not been validated.";
        return reply.conflict(MESSAGE);
    }
    Creation {
        etag,
        modified,
        ..unsafe { Creation::pinned(release, pin) }
    }
    .create(&reply, result)
}

fn pspkg_torbox_route(release: &Release) -> bool {
    if text(&release.source) != c"remote"
        || !release.remote_page
        || !matches!(
            text(&release.remote_catalog_id).to_bytes(),
            b"pspkg-ps5" | b"pspkg-ps4"
        )
        || browser_provider(text(&release.browser_url).to_bytes()) != c"pspkg"
    {
        return false;
    }
    let page = text(&release.remote_provider_page).to_bytes();
    if page.is_empty() {
        return release.remote_choice[0] != 0 && release.url[0] != 0 && release.size > 0;
    }
    match browser_provider(page).to_bytes() {
        b"pspkg" => false,
        b"" => release.remote_choice[0] != 0 && external_page(page),
        _ => true,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_pspkg_torbox_locked(
    release: *const Release,
    pin: *const c_void,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    let reply = Reply { error, capacity };
    let Some(release) = (unsafe { release.as_ref() }) else {
        return reply.conflict(PSPKG_UNSUPPORTED);
    };
    let mut selected = Release::empty();
    if pin.is_null()
        || !pspkg_torbox_route(release)
        || !unsafe { remote_torbox_route_locked(release, &mut selected) }
    {
        return reply.conflict(PSPKG_UNSUPPORTED);
    }
    // The general queue can fall back to direct delivery. This provider page
    // has no direct file until TorBox prepares one.
    let Some(scratch) = Draft::new() else {
        return reply.fail(503, c"Queue state cannot be saved. Check console storage.");
    };
    if unsafe { debrid_prepare_locked(&selected, scratch.job(), error, capacity) } != 200 {
        return 409;
    }
    drop(scratch);
    Creation {
        torbox: true,
        ..unsafe { Creation::pinned(release, pin) }
    }
    .create(&reply, result)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn job_create_link_locked(
    release: *const Release,
    pin: *const c_void,
    etag: *const c_char,
    modified: *const c_char,
    torbox: bool,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    unsafe {
        create_link_locked(
            release,
            pin,
            etag,
            modified,
            torbox,
            InitialInstall::default(),
            error,
            capacity,
            result,
        )
    }
}

pub(in crate::backend) unsafe fn create_link_locked(
    release: *const Release,
    pin: *const c_void,
    etag: *const c_char,
    modified: *const c_char,
    torbox: bool,
    install: InitialInstall<'_>,
    error: *mut c_char,
    capacity: usize,
    result: *mut *mut c_void,
) -> c_int {
    let reply = Reply { error, capacity };
    if !unsafe { link_release_valid(release) } {
        const MESSAGE: &CStr = /* i18n */ c"This link didn't give Orbit a file it can save.";
        return reply.fail(400, MESSAGE);
    }
    Creation {
        install,
        etag,
        modified,
        torbox,
        ..unsafe { Creation::pinned(&*release, pin) }
    }
    .create(&reply, result)
}
