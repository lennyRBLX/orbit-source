use crate::image_format::ImageFormat;
use std::ffi::{CStr, CString, c_char, c_int, c_uint};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::RawFd;

use super::{
    catalog::release_parse,
    firmware, fs,
    json::{self, Json, integer},
    queue::{password_error, range_boundary},
    release::{Release, set, text},
    remote_saved::{direct_release_parse, job_needs_browser, remote_release_parse},
    sources::source_enabled_locked,
    state_codec::{DEBRID_FAILED, DEBRID_MISSING, DEBRID_TRANSIENT, StateJob, StateReplacement},
    text::lower_hex,
};

unsafe extern "C" {
    fn orbit_state_dir() -> c_int;
    fn orbit_state_legacy_backup_created();
    fn orbit_state_restore_settings(settings: *const SavedSettings);
    fn orbit_state_restore_saved_lists(document: *const Json);
    fn orbit_state_restore_hold(index: usize, hold: *const c_char);
    fn orbit_state_add_token(token: *const c_char, used: libc::time_t) -> bool;
    fn orbit_state_add_favorite(id: *const c_char) -> bool;
    fn orbit_state_download_limit() -> usize;
    fn orbit_state_connection_limit() -> usize;
    fn orbit_state_game_id_capacity() -> usize;
    fn notify_event_name(index: c_uint) -> *const c_char;
    fn release_find_into_locked(id: *const c_char, output: *mut Release) -> *const Release;
    fn orbit_state_restore_slot(job: *const StateJob) -> bool;
    fn orbit_state_job_limit() -> usize;
    fn orbit_queue_action_count() -> usize;
    fn random_hex(output: *mut c_char, bytes: usize);
    fn orbit_service_log(message: *const c_char, is_error: bool);
}

const MAX_STATE_BYTES: usize = 1024 * 1024;
const STATE_FILE: &CStr = c"state.json";

struct Document(*mut Json);
impl Drop for Document {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

fn preserve_legacy(directory: RawFd, bytes: &[u8]) -> io::Result<()> {
    preserve_copy(directory, bytes, "state-before-buffered")
}

fn preserve_copy(directory: RawFd, bytes: &[u8], prefix: &str) -> io::Result<()> {
    let mut nonce = [0; 17];
    unsafe { random_hex(nonce.as_mut_ptr(), 8) };
    let nonce = unsafe { CStr::from_ptr(nonce.as_ptr()) };
    let name = CString::new(format!("{prefix}-{}.json", nonce.to_string_lossy()))
    .map_err(io::Error::other)?;
    let fd = fs::open_at(
        directory,
        &name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )?;
    let saved = (|| {
        let mut file = File::from(fd);
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::close(file.into())?;
        fs::sync(directory)
    })();
    if saved.is_err() {
        let _ = fs::unlink(directory, &name, false);
    }
    saved
}

fn member(object: *const Json, name: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(object, name.as_ptr()) }
}

fn children(node: *const Json) -> impl Iterator<Item = *const Json> {
    unsafe { json::children(node) }
}

fn restore(directory: RawFd) -> Result<(), ()> {
    let Some(bytes) =
        fs::read_snapshot(directory, STATE_FILE, 1..=MAX_STATE_BYTES, true).map_err(|_| ())?
    else {
        return Ok(());
    };
    let document =
        Document(unsafe { json::cJSON_ParseWithLength(bytes.as_ptr().cast(), bytes.len()) });
    let schema = integer(member(document.0, c"schema"), 1, 9).ok_or(())? as c_int;
    // Preserve the original bytes before applying a schema older than the buffered queue.
    if schema < 4 {
        preserve_legacy(directory, &bytes[..bytes.len() - 1]).map_err(|_| ())?;
        unsafe { orbit_state_legacy_backup_created() };
    }
    if restore_settings(document.0).is_none() {
        log(c"Saved settings could not be read. Preserving state for recovery.");
        return Err(());
    }
    // One download this version cannot read must not stop Orbit from starting.
    // Keep a copy of the original file, skip that row and start without it.
    let mut rejected = 0;
    for job in children(member(document.0, c"jobs")) {
        if restore_job(job, schema).is_none() {
            rejected += 1;
            let field = |key| unsafe { json::text(job, key) }.to_string_lossy();
            let message = format!(
                "Skipped a saved download Orbit cannot restore: id={} release={} status={}",
                field(c"id"),
                field(c"releaseId"),
                field(c"status"),
            );
            if let Ok(message) = CString::new(message) {
                log(&message);
            }
        }
    }
    if rejected != 0 {
        preserve_copy(directory, &bytes[..bytes.len() - 1], "state-skipped-downloads")
            .map_err(|_| ())?;
    }
    Ok(())
}

fn log(message: &CStr) {
    unsafe { orbit_service_log(message.as_ptr(), true) };
}

#[unsafe(no_mangle)]
extern "C" fn state_load() -> c_int {
    if restore(unsafe { orbit_state_dir() }).is_ok() {
        0
    } else {
        -1
    }
}

fn restore_password(job: *const Json, compressed: bool, output: &mut [c_char]) -> Option<()> {
    let field = member(job, c"archivePassword");
    if field.is_null() {
        return Some(());
    }
    let password = unsafe { json::cJSON_GetStringValue(field) };
    if !compressed || password.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(password) }.to_bytes();
    if password_error(bytes, output.len()).is_some() {
        return None;
    }
    set(output, bytes);
    Some(())
}

fn valid_split(schema: c_int, count: u32, etag: &[u8]) -> bool {
    let legacy = match schema {
        2 | 3 => count == 2,
        4..=6 => matches!(count, 1 | 2 | 4 | 8),
        7..=9 => count > 0,
        _ => false,
    };
    legacy && (count == 1 || (!etag.is_empty() && !etag.starts_with(b"W/")))
}

fn restore_ranges(
    ranges: *const Json,
    schema: c_int,
    etag: &[u8],
    size: i64,
    output: &mut [i64],
) -> Option<(u32, i64)> {
    if unsafe { json::cJSON_IsArray(ranges) } == 0 || size < 0 {
        return None;
    }
    let count = children(ranges).take(output.len() + 1).count();
    let split = u32::try_from(count).ok()?;
    if count > output.len() || !valid_split(schema, split, etag) {
        return None;
    }
    let mut total = 0;
    for (index, (cursor, slot)) in children(ranges).zip(output).enumerate() {
        let index = index as u32;
        let limit = range_boundary(size, split, index + 1) - range_boundary(size, split, index);
        let received = integer(cursor, 0, limit)?;
        *slot = received;
        total += received;
    }
    Some((split, total))
}

struct SavedJob<'a> {
    mirror_id: &'a CStr,
    mirror_first: &'a CStr,
    install_after: &'a CStr,
    archive_format: &'a CStr,
    account: &'a CStr,
    drive_mark: &'a CStr,
    replacement: *const Json,
    inspected_size: i64,
    debrid_id: i64,
    debrid_file: i64,
    debrid_submitted_at: i64,
    viking_context: u32,
    viking_user: c_int,
    viking_authenticated: bool,
    torbox: bool,
    debrid_submitted: bool,
}

fn flag(object: *const Json, key: &CStr) -> bool {
    unsafe { json::cJSON_IsTrue(member(object, key)) != 0 }
}

fn job_fields<'a>(
    job: *const Json,
    schema: c_int,
    release: &Release,
    slot: &StateJob,
) -> Option<SavedJob<'a>> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    let source = text(&release.source);
    let id = release.id();
    let compressed = release.compression[0] != 0;
    let text = |key| unsafe { json::text(job, key) };
    let viking = member(job, c"vikingContext");
    let (viking_context, viking_user, viking_authenticated) = if viking.is_null() {
        (0, 0, false)
    } else {
        if source != c"vikingfile" {
            return None;
        }
        (
            integer(viking, 1, 3)? as u32,
            integer(member(job, c"vikingUser"), -1, i64::from(c_int::MAX))? as c_int,
            flag(job, c"vikingAuthenticated"),
        )
    };

    let (mirror_id, mirror_first) = (text(c"mirrorId"), text(c"mirrorFirst"));
    for mirror in [mirror_id, mirror_first] {
        if mirror.is_empty() {
            continue;
        }
        let bytes = mirror.to_bytes();
        if source != c"remote"
            || mirror == id
            || bytes.len() >= slot.mirror_id.len()
            || !bytes.starts_with(b"rs-")
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return None;
        }
    }

    let replacement = member(job, c"libraryReplacement");
    if !replacement.is_null()
        && (schema != 9
            || !matches!(
                unsafe { json::text(replacement, c"phase") }.to_bytes(),
                b"removal" | b"removed" | b"transfer" | b"install" | b"verify",
            ))
    {
        return None;
    }
    let output = text(c"output").to_bytes();
    // Check the same fixed-length value applied to the native job.
    let output = &output[..output.len().min(slot.output.len() - 1)];
    if output.contains(&b'/') || output == b".." {
        return None;
    }

    let inspected = member(job, c"inspectedBytes");
    let (inspected_size, archive_format) = if inspected.is_null() {
        (0, c"")
    } else {
        let inspected_source = source == c"remote" || source == c"direct-url";
        if !(release.archive_unverified || inspected_source && compressed) {
            return None;
        }
        let format = text(c"detectedFormat");
        if !matches!(
            format.to_bytes(),
            b"" | b"PKG" | b"Game folder" | b"Unknown"
        ) && ImageFormat::from_name(format.to_bytes()).is_none()
        {
            return None;
        }
        (integer(inspected, 0, MAX_SAFE)?, format)
    };
    let install_after = text(c"installAfter");
    if install_after.count_bytes() >= slot.install_after.len()
        || !lower_hex(install_after.to_bytes(), install_after.count_bytes())
    {
        return None;
    }
    let delivery = text(c"delivery");
    if !matches!(delivery.to_bytes(), b"" | b"direct" | b"torbox") {
        return None;
    }
    let torbox = delivery == c"torbox";
    let (account, debrid_id, debrid_file, debrid_submitted, debrid_submitted_at) = if torbox {
        let account = text(c"debridAccount");
        let submitted = member(job, c"debridSubmitted");
        if !matches!(schema, 3 | 5..=9)
            || !lower_hex(account.to_bytes(), 64)
            || (unsafe { json::cJSON_IsTrue(submitted) } == 0
                && unsafe { json::cJSON_IsFalse(submitted) } == 0)
        {
            return None;
        }
        let sent = member(job, c"debridSubmittedAt");
        let sent_at = if unsafe { json::cJSON_IsNumber(sent) } != 0 {
            let value = unsafe { (*sent).number };
            if value > 0.0 && value < MAX_SAFE as f64 {
                value as i64
            } else {
                0
            }
        } else {
            0
        };
        (
            account,
            integer(member(job, c"debridId"), -1, MAX_SAFE)?,
            integer(member(job, c"debridFile"), -1, MAX_SAFE)?,
            unsafe { json::cJSON_IsTrue(submitted) } != 0,
            sent_at,
        )
    } else {
        (c"", 0, 0, false, 0)
    };

    let mark = text(c"driveMark");
    let drive_mark = if lower_hex(mark.to_bytes(), 32) {
        mark
    } else {
        c""
    };
    Some(SavedJob {
        mirror_id,
        mirror_first,
        install_after,
        archive_format,
        account,
        drive_mark,
        replacement,
        inspected_size,
        debrid_id,
        debrid_file,
        debrid_submitted_at,
        viking_context,
        viking_user,
        viking_authenticated,
        torbox,
        debrid_submitted,
    })
}

fn saved_release(job: *const Json, id: &CStr) -> Option<Option<Release>> {
    let mut release = Release::empty();
    let saved = member(job, c"release");
    if saved.is_null() {
        let found = unsafe { release_find_into_locked(id.as_ptr(), &mut release) };
        return Some(unsafe { found.as_ref() }.copied());
    }
    let parsed = match unsafe { json::text(saved, c"sourceId") }.to_bytes() {
        b"direct-url" => unsafe { direct_release_parse(saved, &mut release) },
        b"remote" => unsafe { remote_release_parse(saved, &mut release) },
        _ => unsafe { release_parse(saved, &mut release, true) },
    };
    // A rejected saved identity must never switch to a current catalogue entry.
    (parsed == 0 && release.id() == id).then_some(Some(release))
}

fn restore_replacement(source: *const Json, plan: &mut StateReplacement) {
    for (key, field) in [
        (c"phase", plan.phase.as_mut_slice()),
        (c"path", &mut plan.path),
        (c"parent", &mut plan.parent),
        (c"parentIdentity", &mut plan.parent_identity),
        (c"from", &mut plan.from),
        (c"target", &mut plan.target),
        (c"edition", &mut plan.edition),
    ] {
        set(field, unsafe { json::text(source, key) }.to_bytes());
    }
    plan.native = flag(source, c"native");
}

fn saved_number(job: *const Json, key: &CStr) -> i64 {
    let node = member(job, key);
    if unsafe { json::cJSON_IsNumber(node) } != 0 {
        unsafe { (*node).number as i64 }
    } else {
        0
    }
}

fn saved_identity(job: *const Json, key: &CStr) -> u64 {
    let value = unsafe { json::text(job, key) };
    if value.is_empty() {
        saved_number(job, key) as u64
    } else {
        // Older builds accepted the C decimal parser's leading whitespace and sign.
        unsafe { libc::strtoull(value.as_ptr(), std::ptr::null_mut(), 10) as u64 }
    }
}

fn restore_job(job: *const Json, schema: c_int) -> Option<()> {
    let field = |key| unsafe { json::text(job, key) };
    let id = field(c"releaseId");
    let Some(mut release) = saved_release(job, id)? else {
        return Some(());
    };
    let count = unsafe { orbit_queue_action_count() };
    if count >= unsafe { orbit_state_job_limit() } {
        return Some(());
    }
    let mut slot = StateJob::empty();
    let saved = job_fields(job, schema, &release, &slot)?;
    let compressed = release.compression[0] != 0;
    let page_pending = release.pending();
    let browser_needed = !saved.torbox && unsafe { job_needs_browser(&release) };
    for (field, value) in [
        (slot.id.as_mut_slice(), field(c"id")),
        (&mut slot.release_id, id),
        (&mut slot.storage_id, field(c"storageId")),
        (&mut slot.root, field(c"root")),
        (&mut slot.filename, text(&release.filename)),
        (&mut slot.status, field(c"status")),
        (&mut slot.error, field(c"error")),
        (&mut slot.removal_error, field(c"removalError")),
        (&mut slot.verification, field(c"verification")),
        (&mut slot.etag, field(c"etag")),
        (&mut slot.modified, field(c"modified")),
        (&mut slot.output, field(c"output")),
        (&mut slot.mirror_id, saved.mirror_id),
        (&mut slot.mirror_first, saved.mirror_first),
        (&mut slot.inspected_format, saved.archive_format),
        (&mut slot.install_after, saved.install_after),
        (&mut slot.drive_mark, saved.drive_mark),
    ] {
        set(field, value.to_bytes());
    }
    restore_password(job, compressed, &mut slot.archive_password)?;
    if !saved.replacement.is_null() {
        restore_replacement(saved.replacement, &mut slot.replacement);
    }
    if saved.viking_context != 0 {
        release.viking_context = saved.viking_context;
        release.viking_user = saved.viking_user;
        release.viking_authenticated = saved.viking_authenticated;
    }
    if saved.torbox {
        set(&mut slot.delivery, b"torbox");
        set(&mut slot.debrid_account, saved.account.to_bytes());
        slot.debrid_id = saved.debrid_id;
        slot.debrid_file = saved.debrid_file;
        slot.debrid_submitted = saved.debrid_submitted;
        slot.debrid_submitted_at = saved.debrid_submitted_at;
    }
    slot.debrid_fallback = match field(c"debridFallback").to_bytes() {
        b"missing" => DEBRID_MISSING,
        b"failed" => DEBRID_FAILED,
        b"indeterminate" => DEBRID_TRANSIENT,
        _ => 0,
    };
    let extracted_firmware = saved_number(job, c"extractedFirmware") as u32;
    if firmware::firmware_known(extracted_firmware) {
        slot.extracted_firmware = extracted_firmware;
    }
    slot.extracted_backport = flag(job, c"extractedBackport");
    slot.archive_ready = compressed && flag(job, c"archiveReady");
    slot.archive_locked = slot.archive_ready && flag(job, c"archiveLocked");
    slot.archive_kept = flag(job, c"archiveKept");
    slot.keep_packed = (compressed || page_pending) && flag(job, c"keepPacked");
    slot.inspected_size = saved.inspected_size;
    slot.auto_install = flag(job, c"autoInstall");
    slot.stream_install = flag(job, c"streamInstall");
    slot.mirror_torbox = release.mirror_key[0] != 0 && flag(job, c"mirrorTorBox");
    let mirror = slot.mirror_id[0] != 0;
    let first_mirror = slot.mirror_first[0] != 0;
    slot.browser_pending =
        !saved.torbox && (browser_needed || mirror || first_mirror) && flag(job, c"browserPending");
    slot.mirror_verified = mirror && release.url[0] != 0 && flag(job, c"mirrorVerified");
    slot.direct_missing = flag(job, c"directMissing");
    slot.device = saved_identity(job, c"device");
    slot.inode = saved_identity(job, c"inode");
    slot.received = saved_number(job, c"received");
    let ranges = member(job, c"rangeReceived");
    let has_data = slot.received != 0 || !ranges.is_null() || text(&slot.status) == c"complete";
    // A pasted provider-page link keeps its partial file while the page is
    // verified again for a fresh link, so its data stays valid.
    let link_page = text(&release.source) == c"link" && release.browser_url[0] != 0;
    if (slot.browser_pending && has_data && !link_page)
        || (page_pending
            && ((release.filename[0] == 0 && has_data)
                || (!mirror && !first_mirror && !slot.browser_pending && !saved.torbox)))
    {
        return None;
    }
    if !ranges.is_null() {
        let (count, received) = restore_ranges(
            ranges,
            schema,
            text(&slot.etag).to_bytes(),
            release.size,
            &mut slot.range_received,
        )?;
        slot.range_count = count;
        slot.received = received;
        slot.segmented = true;
    }
    slot.total = release.size;
    slot.attempts = saved_number(job, c"attempts") as u32;
    let order = saved_number(job, c"order");
    slot.order = if (1..i64::from(c_int::MAX)).contains(&order) {
        order as u32
    } else {
        (count + 1) as u32
    };
    slot.retry_at = saved_number(job, c"retryAt");
    let available = unsafe { source_enabled_locked((&release as *const Release).cast()) };
    let (old_status, old_error) = (slot.status, slot.error);
    let (status, error, reset) = recovered_status(
        text(&old_status),
        text(&old_error),
        slot.retry_worker,
        text(&slot.replacement.phase) == c"transfer",
        available,
        flag(job, c"resumeAfterRestart"),
    );
    set(&mut slot.status, status.to_bytes());
    set(&mut slot.error, error.to_bytes());
    if reset {
        slot.retry_at = 0;
    }
    // Hold the slot until every saved field has been validated.
    slot.release = &release;
    unsafe { orbit_state_restore_slot(&slot) }.then_some(())
}

#[repr(C)]
struct SavedSettings {
    preferred: *const c_char,
    notified: *const c_char,
    shutdown_job: *const c_char,
    history_files: *const c_char,
    last_delivery: *const c_char,
    next_create: libc::time_t,
    notifications: c_uint,
    downloads: c_uint,
    connections: c_uint,
    present: c_uint,
    enabled: c_uint,
}

fn json_string(node: *const Json) -> Option<*const c_char> {
    let value = unsafe { json::cJSON_GetStringValue(node) };
    (!value.is_null()).then_some(value)
}

fn restore_settings(document: *const Json) -> Option<()> {
    let mut present = 0;
    let mut enabled = 0;
    let next_create = member(document, c"debridNextCreate");
    let next_create = if next_create.is_null() {
        0
    } else {
        present |= 1;
        integer(next_create, 0, 4_102_444_800)?
    };
    for (mask, key) in [
        (2, c"deleteArchives"),
        (4, c"extractArchives"),
        (8, c"downloadNotifications"),
        (32, c"deletePackages"),
    ] {
        let node = member(document, key);
        if unsafe { json::cJSON_IsTrue(node) } != 0 {
            present |= mask;
            enabled |= mask;
        } else if unsafe { json::cJSON_IsFalse(node) } != 0 {
            present |= mask;
        }
    }
    if flag(document, c"shutdownWhenDone") {
        enabled |= 64;
    }
    let list = member(document, c"notificationEvents");
    let mut notifications = 0;
    if unsafe { json::cJSON_IsArray(list) } != 0 {
        present |= 16;
        for index in 0..u32::BITS {
            let name = unsafe { notify_event_name(index) };
            if name.is_null() {
                break;
            }
            let name = unsafe { CStr::from_ptr(name) };
            if children(list)
                .filter_map(json_string)
                .any(|event| unsafe { CStr::from_ptr(event) } == name)
            {
                notifications |= 1 << index;
            }
        }
    }
    let text = |key| unsafe { json::text(document, key) };
    let history = text(c"historyFiles");
    let delivery = text(c"lastDelivery");
    let settings = SavedSettings {
        preferred: text(c"preferredStorage").as_ptr(),
        notified: text(c"notifiedUpdate").as_ptr(),
        shutdown_job: text(c"shutdownJob").as_ptr(),
        history_files: if matches!(history.to_bytes(), b"keep" | b"delete") {
            history
        } else {
            c"ask"
        }
        .as_ptr(),
        last_delivery: if delivery == c"torbox" {
            delivery
        } else {
            c"direct"
        }
        .as_ptr(),
        next_create,
        notifications,
        present,
        enabled,
        downloads: integer(member(document, c"concurrentDownloads"), 1, unsafe {
            orbit_state_download_limit()
        }
            as i64)
        .unwrap_or(0) as u32,
        connections: integer(member(document, c"downloadConnections"), 1, unsafe {
            orbit_state_connection_limit()
        }
            as i64)
        .unwrap_or(0) as u32,
    };
    unsafe { orbit_state_restore_settings(&settings) };

    let holds = children(member(document, c"shutdownHolds"))
        .filter_map(json_string)
        .filter(|&hold| {
            let hold = unsafe { CStr::from_ptr(hold) }.to_bytes();
            lower_hex(hold, 64)
        });
    for (index, hold) in holds.take(16).enumerate() {
        unsafe { orbit_state_restore_hold(index, hold) };
    }

    // Read tokenUsed by index even when one of the token entries is unusable.
    let mut used = children(member(document, c"tokenUsed"));
    for node in children(member(document, c"tokens")) {
        let when = used
            .next()
            .filter(|&item| unsafe { json::cJSON_IsNumber(item) } != 0)
            .map_or(0, |item| unsafe { (*item).number }.max(0.0) as libc::time_t);
        let Some(token) = json_string(node) else {
            continue;
        };
        if unsafe { CStr::from_ptr(token) }.to_bytes().len() == 64
            && !unsafe { orbit_state_add_token(token, when) }
        {
            break;
        }
    }
    let game_id_capacity = unsafe { orbit_state_game_id_capacity() };
    for id in children(member(document, c"favorites")).filter_map(json_string) {
        let length = unsafe { CStr::from_ptr(id) }.to_bytes().len();
        if length != 0 && length < game_id_capacity && !unsafe { orbit_state_add_favorite(id) } {
            break;
        }
    }
    unsafe { orbit_state_restore_saved_lists(document) };
    Some(())
}

fn recovered_status<'a>(
    mut status: &'a CStr,
    mut error: &'a CStr,
    retry: bool,
    replacement: bool,
    available: bool,
    resume: bool,
) -> (&'a CStr, &'a CStr, bool) {
    if super::queue::active(status.to_bytes(), retry) {
        (status, error) = if replacement && available {
            (c"queued", c"")
        } else {
            (c"paused", c"Interrupted. Resume to continue.")
        };
    }
    let reset_timer = resume && status == c"paused";
    if reset_timer {
        (status, error) = (c"queued", c"");
    }
    if !available && matches!(status.to_bytes(), b"queued" | b"retrying" | b"paused") {
        (status, error) = (c"paused", c"This download option is no longer available.");
    } else if available
        && status != c"paused"
        && error == c"Source disabled. Enable it in Sources before resuming."
    {
        error = c"";
    }
    (status, error, reset_timer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_recovery_requires_compatible_schema_and_strong_etag() {
        assert!(!valid_split(1, 2, b"valid"));
        assert!(valid_split(2, 2, b"valid"));
        assert!(!valid_split(2, 4, b"valid"));
        assert!(!valid_split(6, 3, b"valid"));
        assert!(valid_split(7, 3, b"valid"));
        assert!(!valid_split(7, 3, b"W/\"weak\""));
        assert!(!valid_split(7, 3, b""));
        assert!(valid_split(4, 1, b""));
        assert_eq!(range_boundary(i64::MAX, 3, 3), i64::MAX);
    }
}
