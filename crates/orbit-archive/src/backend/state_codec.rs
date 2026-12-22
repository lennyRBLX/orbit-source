use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::MaybeUninit;

use super::{
    catalog::{release_download_title, release_json},
    download_policy::{Policy, download_policy_json},
    favorites::favorites_json_locked,
    firmware::firmware_describe_job,
    json::{self, Json},
    links::link_host,
    queue::active,
    queue_link::{job_can_refresh_link, job_can_replace_link},
    release::{Release, text},
};

include!(concat!(env!("OUT_DIR"), "/state_job.rs"));

pub(super) const DEBRID_MISSING: c_int = 3;
pub(super) const DEBRID_FAILED: c_int = 4;
pub(super) const DEBRID_TRANSIENT: c_int = 5;

#[repr(C)]
struct StateDocument {
    preferred_storage: *const c_char,
    notified_update: *const c_char,
    last_delivery: *const c_char,
    shutdown_job: *const c_char,
    history_files: *const c_char,
    policy: *const Policy,
    token_count: usize,
    hold_count: usize,
    notify_events: u32,
    concurrent_downloads: u32,
    download_connections: u32,
    debrid_next_create: i64,
    delete_archives: bool,
    extract_archives: bool,
    download_notifications: bool,
    delete_packages: bool,
    shutdown_when_done: bool,
}

unsafe extern "C" {
    fn orbit_state_read_job_locked(job: *const c_void, output: *mut StateJob);
    fn orbit_state_read_document_locked(output: *mut StateDocument);
    fn orbit_state_shutdown_hold_locked(index: usize) -> *const c_char;
    fn orbit_state_token_locked(index: usize, used: *mut i64) -> *const c_char;
    fn orbit_state_firmware_locked() -> u32;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_queue_action_count() -> usize;
    fn notify_event_name(index: u32) -> *const c_char;
    fn packages_for_download(id: *const c_char) -> *mut Json;
}

#[derive(Clone, Copy)]
struct Object(*mut Json);

impl Object {
    fn texts(self, fields: &[(&CStr, &CStr)]) {
        for &(key, value) in fields {
            unsafe { json::add_text(self.0, key, value) };
        }
    }

    fn optional_texts(self, fields: &[(&CStr, &CStr)]) {
        for &(key, value) in fields {
            if !value.is_empty() {
                unsafe { json::add_text(self.0, key, value) };
            }
        }
    }

    fn numbers(self, fields: &[(&CStr, f64)]) {
        for &(key, value) in fields {
            unsafe { json::cJSON_AddNumberToObject(self.0, key.as_ptr(), value) };
        }
    }

    fn bools(self, fields: &[(&CStr, bool)]) {
        for &(key, value) in fields {
            unsafe { json::cJSON_AddBoolToObject(self.0, key.as_ptr(), c_int::from(value)) };
        }
    }

    fn when_true(self, fields: &[(&CStr, bool)]) {
        for &(key, value) in fields {
            if value {
                unsafe { json::cJSON_AddTrueToObject(self.0, key.as_ptr()) };
            }
        }
    }

    fn array(self, key: &CStr) -> *mut Json {
        unsafe { json::cJSON_AddArrayToObject(self.0, key.as_ptr()) }
    }

    fn item(self, key: &CStr, item: *mut Json) {
        if !item.is_null()
            && unsafe { json::cJSON_AddItemToObject(self.0, key.as_ptr(), item) } == 0
        {
            unsafe { json::cJSON_Delete(item) };
        }
    }
}

fn element(array: *mut Json, item: *mut Json) {
    if !item.is_null() && unsafe { json::cJSON_AddItemToArray(array, item) } == 0 {
        unsafe { json::cJSON_Delete(item) };
    }
}

fn fallback<'a>(value: &'a CStr, default: &'a CStr) -> &'a CStr {
    if value.is_empty() { default } else { value }
}

fn decimal(value: u64) -> CString {
    CString::new(value.to_string()).expect("numeric storage identity")
}

impl StateJob {
    pub(super) fn empty() -> Self {
        // This view contains integers, C booleans, byte arrays and one raw pointer.
        unsafe { std::mem::zeroed() }
    }

    unsafe fn read(job: *const c_void) -> Self {
        let mut view = MaybeUninit::uninit();
        unsafe {
            orbit_state_read_job_locked(job, view.as_mut_ptr());
            view.assume_init()
        }
    }

    fn durable_ranges(&self) -> &[i64] {
        &self.range_received[..(self.range_count as usize).min(self.range_received.len())]
    }

    fn legacy_ranges(&self) -> bool {
        matches!(self.range_count, 1 | 2 | 4 | 8)
    }

    fn whole_range(&self) -> bool {
        text(&self.status) == c"complete" && !self.legacy_ranges()
    }

    fn flags(&self) -> u32 {
        let release = unsafe { &*self.release };
        u32::from(text(&self.delivery) == c"torbox")
            | (u32::from(release.compression[0] != 0) << 1)
            | (u32::from(self.segmented && !self.legacy_ranges() && !self.whole_range()) << 2)
            | (u32::from(text(&release.source) == c"link") << 3)
            | (u32::from(self.replacement.phase[0] != 0) << 4)
    }

    fn json(&self, native: *const c_void, private: bool) -> *mut Json {
        let out = Object(unsafe { json::cJSON_CreateObject() });
        if out.0.is_null() {
            return out.0;
        }
        let release = unsafe { &*self.release };
        out.texts(&[
            (c"id", text(&self.id)),
            (c"releaseId", text(&self.release_id)),
            (c"storageId", text(&self.storage_id)),
            (c"filename", text(&self.filename)),
            (c"status", text(&self.status)),
            (c"error", text(&self.error)),
            (c"removalError", text(&self.removal_error)),
            (c"verification", text(&self.verification)),
        ]);
        out.bools(&[(c"removingFiles", self.history_removing)]);
        let facts = unsafe { release_json(release) };
        unsafe {
            firmware_describe_job(
                out.0,
                facts,
                self.inspected_format.as_ptr(),
                self.extracted_firmware,
                self.extracted_backport,
                text(&release.platform) == c"ps5",
                orbit_state_firmware_locked(),
            );
            json::cJSON_Delete(facts);
        }
        out.bools(&[(c"canRefreshLink", unsafe { job_can_refresh_link(native) })]);
        if text(&release.source) == c"link" {
            let mut host = [0; 128];
            unsafe { link_host(release.url.as_ptr(), host.as_mut_ptr(), host.len()) };
            out.texts(&[(c"sourceId", c"link"), (c"linkHost", text(&host))]);
            out.bools(&[(c"canReplaceLink", unsafe { job_can_replace_link(native) })]);
        }
        out.texts(&[
            (c"delivery", fallback(text(&self.delivery), c"direct")),
            (c"deliveryPhase", text(&self.delivery_phase)),
        ]);
        let received = if private && self.segmented {
            self.durable_ranges().iter().sum()
        } else {
            self.received
        };
        out.numbers(&[
            (c"received", received as f64),
            (c"total", self.total as f64),
            (c"speed", self.speed),
            (c"retryAt", self.retry_at as f64),
            (c"order", f64::from(self.order)),
        ]);
        let mut title = [0; 512];
        unsafe { release_download_title(release, title.as_mut_ptr(), title.len()) };
        out.texts(&[(c"title", text(&title))]);
        if release.addon_id[0] != 0 {
            out.texts(&[
                (c"addonId", text(&release.addon_id)),
                (c"addonTitle", text(&release.title)),
                (c"baseGameId", text(&release.base_game_id)),
                (c"baseGameTitle", text(&release.base_title)),
                (c"addonType", text(&release.addon_type)),
                (c"contentId", text(&release.content_id)),
            ]);
            let requirements = text(&release.requirements);
            out.item(c"requirements", unsafe {
                json::cJSON_ParseWithLength(
                    requirements.as_ptr(),
                    requirements.to_bytes_with_nul().len(),
                )
            });
        }
        out.bools(&[(c"autoInstall", self.auto_install)]);
        out.when_true(&[(c"streamInstall", self.stream_install)]);
        out.texts(&[
            (c"installAfter", text(&self.install_after)),
            (c"titleId", text(&release.title_id)),
            (c"format", text(&release.format)),
            (c"gameId", text(&release.game_id)),
        ]);
        out.optional_texts(&[
            (c"contentFormat", text(&release.content_format)),
            (c"assetCompression", text(&release.asset_compression)),
        ]);
        if release.compression[0] != 0 {
            self.archive_json(out, release);
        }
        let leaf = fallback(text(&self.output), text(&self.filename));
        let mut path = [text(&self.root).to_bytes(), b"/homebrew/", leaf.to_bytes()].concat();
        path.truncate(699);
        let path = CString::new(path).expect("download path from terminated job fields");
        out.texts(&[(c"path", &path)]);
        if private {
            self.private_json(out, release);
        } else if text(&self.status) == c"complete" {
            out.item(c"installation", unsafe {
                packages_for_download(self.id.as_ptr())
            });
        }
        out.0
    }

    fn archive_json(&self, out: Object, release: &Release) {
        out.texts(&[
            (c"compression", text(&release.compression)),
            (c"output", text(&self.output)),
        ]);
        let total = if self.inspected_size > 0 {
            self.inspected_size
        } else {
            release.extracted_size
        };
        out.numbers(&[
            (c"extracted", self.extracted as f64),
            (c"extractTotal", total as f64),
        ]);
        if release.archive_unverified {
            out.texts(&[(c"archiveContents", c"unverified")]);
        }
        if release.archive_unverified || self.inspected_size > 0 {
            out.numbers(&[(c"inspectedBytes", self.inspected_size as f64)]);
            out.texts(&[(c"detectedFormat", text(&self.inspected_format))]);
        }
        let password = self.archive_ready
            && self.archive_locked
            && !active(text(&self.status).to_bytes(), self.retry_worker)
            && matches!(text(&self.status).to_bytes(), b"error" | b"paused");
        out.bools(&[
            (c"archiveKept", self.archive_kept),
            (c"canEnterArchivePassword", password),
        ]);
        out.when_true(&[(c"keepPacked", self.keep_packed)]);
    }

    fn private_json(&self, out: Object, release: &Release) {
        let plan = &self.replacement;
        if plan.phase[0] != 0 {
            let item = Object(unsafe { json::cJSON_CreateObject() });
            item.texts(&[
                (c"phase", text(&plan.phase)),
                (c"path", text(&plan.path)),
                (c"parent", text(&plan.parent)),
                (c"parentIdentity", text(&plan.parent_identity)),
                (c"from", text(&plan.from)),
                (c"target", text(&plan.target)),
                (c"edition", text(&plan.edition)),
            ]);
            item.bools(&[(c"native", plan.native)]);
            out.item(c"libraryReplacement", item.0);
        }
        out.numbers(&[(c"extractedFirmware", f64::from(self.extracted_firmware))]);
        if text(&self.delivery) == c"torbox" {
            out.texts(&[(c"debridAccount", text(&self.debrid_account))]);
            out.numbers(&[
                (c"debridId", self.debrid_id as f64),
                (c"debridFile", self.debrid_file as f64),
            ]);
            out.bools(&[(c"debridSubmitted", self.debrid_submitted)]);
            if self.debrid_submitted_at > 0 {
                out.numbers(&[(c"debridSubmittedAt", self.debrid_submitted_at as f64)]);
            }
        }
        if self.segmented {
            let array = out.array(c"rangeReceived");
            let whole = [self.received];
            let values = if self.whole_range() {
                &whole[..]
            } else {
                self.durable_ranges()
            };
            for &value in values {
                element(array, unsafe { json::cJSON_CreateNumber(value as f64) });
            }
        }
        out.when_true(&[
            (c"extractedBackport", self.extracted_backport),
            (c"archiveReady", self.archive_ready),
            (c"archiveLocked", self.archive_locked),
            (c"resumeAfterRestart", self.resume_after_restart),
            (c"mirrorTorBox", self.mirror_torbox),
            (c"browserPending", self.browser_pending),
            (c"mirrorVerified", self.mirror_verified),
            (c"directMissing", self.direct_missing),
        ]);
        out.optional_texts(&[
            (c"archivePassword", text(&self.archive_password)),
            (c"mirrorId", text(&self.mirror_id)),
            (c"mirrorFirst", text(&self.mirror_first)),
            (c"driveMark", text(&self.drive_mark)),
            (
                c"debridFallback",
                match self.debrid_fallback {
                    DEBRID_MISSING => c"missing",
                    DEBRID_FAILED => c"failed",
                    DEBRID_TRANSIENT => c"indeterminate",
                    _ => c"",
                },
            ),
        ]);
        out.item(c"release", unsafe { release_json(release) });
        if release.viking_context != 0 {
            out.numbers(&[
                (c"vikingContext", f64::from(release.viking_context)),
                (c"vikingUser", f64::from(release.viking_user)),
            ]);
            out.bools(&[(c"vikingAuthenticated", release.viking_authenticated)]);
        }
        out.texts(&[
            (c"root", text(&self.root)),
            (c"etag", text(&self.etag)),
            (c"modified", text(&self.modified)),
            (c"device", &decimal(self.device)),
            (c"inode", &decimal(self.inode)),
        ]);
        out.numbers(&[(c"attempts", f64::from(self.attempts))]);
    }
}

/// Orbit's mutex pins the native queue job for the serialization.
pub(super) unsafe fn job_json(job: *const c_void) -> *mut Json {
    unsafe { StateJob::read(job) }.json(job, false)
}

pub(super) fn schema(flags: u32) -> u32 {
    // Successive schemas add TorBox, extraction, flexible ranges, links, and replacement plans.
    4 + (u32::BITS - flags.leading_zeros())
}

pub(super) fn document_locked() -> *mut Json {
    let mut settings = MaybeUninit::uninit();
    let settings = unsafe {
        orbit_state_read_document_locked(settings.as_mut_ptr());
        settings.assume_init()
    };
    let output = Object(unsafe { json::cJSON_CreateObject() });
    if output.0.is_null() {
        return output.0;
    }
    let (jobs, tokens, used) = (
        output.array(c"jobs"),
        output.array(c"tokens"),
        output.array(c"tokenUsed"),
    );
    let mut flags = 0;
    for i in 0..unsafe { orbit_queue_action_count() } {
        let native = unsafe { orbit_queue_action_at(i) };
        let view = unsafe { StateJob::read(native) };
        if view.id[0] != 0 {
            flags |= view.flags();
            element(jobs, view.json(native, true));
        } else if view.replacement.phase[0] != 0 {
            flags |= 1 << 4;
        }
    }
    output.numbers(&[
        (c"schema", f64::from(schema(flags))),
        (
            c"concurrentDownloads",
            f64::from(settings.concurrent_downloads),
        ),
        (
            c"downloadConnections",
            f64::from(settings.download_connections),
        ),
        (c"debridNextCreate", settings.debrid_next_create as f64),
    ]);
    let view = |ptr| unsafe { CStr::from_ptr(ptr) };
    let last_delivery = if view(settings.last_delivery) == c"torbox" {
        c"torbox"
    } else {
        c"direct"
    };
    output.texts(&[
        (c"preferredStorage", view(settings.preferred_storage)),
        (c"notifiedUpdate", view(settings.notified_update)),
        (c"lastDelivery", last_delivery),
        (c"shutdownJob", view(settings.shutdown_job)),
        (
            c"historyFiles",
            fallback(view(settings.history_files), c"ask"),
        ),
    ]);
    output.bools(&[
        (c"deleteArchives", settings.delete_archives),
        (c"extractArchives", settings.extract_archives),
        (c"downloadNotifications", settings.download_notifications),
        (c"deletePackages", settings.delete_packages),
        (c"shutdownWhenDone", settings.shutdown_when_done),
    ]);
    let events = output.array(c"notificationEvents");
    let holds = output.array(c"shutdownHolds");
    for index in 0..u32::BITS {
        let name = unsafe { notify_event_name(index) };
        if name.is_null() {
            break;
        }
        if settings.notify_events & (1 << index) != 0 {
            element(events, unsafe { json::cJSON_CreateString(name) });
        }
    }
    for index in 0..settings.hold_count {
        let name = unsafe { orbit_state_shutdown_hold_locked(index) };
        if !view(name).is_empty() {
            element(holds, unsafe { json::cJSON_CreateString(name) });
        }
    }
    for index in 0..settings.token_count {
        let mut when = 0;
        let name = unsafe { orbit_state_token_locked(index, &mut when) };
        element(tokens, unsafe { json::cJSON_CreateString(name) });
        element(used, unsafe { json::cJSON_CreateNumber(when as f64) });
    }
    unsafe { download_policy_json(output.0, settings.policy) };
    // Omitting a failed list would publish an apparently successful state
    // file that loses every favorite on restart.
    unsafe {
        let list = favorites_json_locked();
        if list.is_null() || json::cJSON_AddItemToObject(output.0, c"favorites".as_ptr(), list) == 0
        {
            json::cJSON_Delete(list);
            json::cJSON_Delete(output.0);
            return std::ptr::null_mut();
        }
    }
    output.0
}
