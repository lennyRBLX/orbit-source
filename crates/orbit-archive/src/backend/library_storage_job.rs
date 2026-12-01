use std::{
    borrow::Cow,
    ffi::{CStr, CString, c_char, c_int},
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed},
    thread,
    time::Duration,
};

use super::{
    extract::copy_text,
    json::{self, Json},
    library_projection::{Owned, Row, add_text, flag, normalize_job, success},
    library_verify::{self, VerifyError},
    library_view::LibraryLock,
    release::text,
};

unsafe extern "C" {
    fn orbit_is_stopping() -> bool;
    fn orbit_library_follow_scan();
    fn orbit_library_storage_job_locked() -> *mut Json;
    fn orbit_library_publish_storage_job_locked(job: *mut Json);
    fn orbit_library_monitor_storage_job_locked();
    fn orbit_library_hold_storage_left(bytes: u64);
    fn cJSON_CreateBool(value: c_int) -> *mut Json;
}

const MOVE_IDLE: u8 = 0;
const MOVE_ACTIVE: u8 = 1;
const MOVE_FINALIZING: u8 = 2;
static MOVE_PHASE: AtomicU8 = AtomicU8::new(MOVE_IDLE);
static MOVE_CANCELLED: AtomicBool = AtomicBool::new(false);

const NO_SOURCE: &CStr = /* i18n */
    c"This game's source is not on an available Orbit drive. Reconnect the drive and try again.";
const MOVE_CANCELLED_MESSAGE: &CStr = /* i18n */ c"Move cancelled. Both copies have been kept.";
const LOCATION_CHANGED: &CStr = /* i18n */
    c"The game location changed during the move. Both copies have been kept.";
const UNCONFIRMED_DELETE: &CStr = /* i18n */
    c"Cannot confirm the storage operation. Check Library before trying again.";
const UNCONFIRMED_MOVE: &CStr = /* i18n */
    c"Cannot confirm the storage operation. Check Library before trying again. The verified destination, if complete, is kept.";

type ErrorBuffer = [c_char; 256];

struct Failure {
    code: c_int,
    message: Cow<'static, CStr>,
}

impl Failure {
    fn failed(message: &'static CStr) -> Self {
        Self {
            code: -1,
            message: Cow::Borrowed(message),
        }
    }

    fn unconfirmed(message: &'static CStr) -> Self {
        Self {
            code: -2,
            message: Cow::Borrowed(message),
        }
    }

    fn write(&self, error: *mut c_char, capacity: usize) -> c_int {
        unsafe { copy_text(error, capacity, self.message.to_bytes()) };
        self.code
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Move,
    Delete,
}

impl Operation {
    fn name(self) -> &'static CStr {
        match self {
            Self::Move => c"move",
            Self::Delete => c"delete",
        }
    }

    fn unconfirmed(self) -> &'static CStr {
        match self {
            Self::Move => UNCONFIRMED_MOVE,
            Self::Delete => UNCONFIRMED_DELETE,
        }
    }

    fn stopped(self) -> &'static CStr {
        const MOVE_STOPPED: &CStr = /* i18n */
            c"Move stopped. Check both drives; no further files were removed.";
        const DELETE_STOPPED: &CStr = /* i18n */
            c"ShadowMount stopped deleting the game. Check Library before trying again.";
        match self {
            Self::Move => MOVE_STOPPED,
            Self::Delete => DELETE_STOPPED,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ShadowMount(pub(super) c_int);

impl ShadowMount {
    pub(super) fn request(
        self,
        route: &CStr,
        data: &CStr,
        error: &mut ErrorBuffer,
    ) -> Option<Owned> {
        super::shadowmount_transport::request(self.0, route, data, Some(error))
    }

    pub(super) fn post(self, route: &CStr, body: Row, error: &mut ErrorBuffer) -> Option<Owned> {
        let data = NonNull::new(unsafe { json::cJSON_PrintUnformatted(body.0) })?;
        let response = self.request(route, unsafe { CStr::from_ptr(data.as_ptr()) }, error);
        unsafe { json::cJSON_free(data.as_ptr().cast()) };
        response
    }

    fn manual_source(self, route: &CStr, path: &CStr, error: &mut ErrorBuffer) -> bool {
        let Some(body) = Owned::object() else {
            return false;
        };
        add_text(body.ptr(), &[(c"path", path)]);
        self.post(route, body.row(), error)
            .is_some_and(|response| success(response.row()))
    }

    fn rescan(self) {
        self.request(c"scan", c"{\"reset_attempts\":false}", &mut [0; 256]);
    }
}

fn new_message(job: *mut Json, key: &CStr, value: &CStr) {
    replace(
        job,
        key,
        Owned::new(unsafe { json::cJSON_CreateString(value.as_ptr()) }),
    );
}

fn new_flag(job: *mut Json, key: &CStr, value: bool) {
    replace(
        job,
        key,
        Owned::new(unsafe { cJSON_CreateBool(c_int::from(value)) }),
    );
}

fn new_number(job: *mut Json, key: &CStr, value: f64) {
    replace(
        job,
        key,
        Owned::new(unsafe { json::cJSON_CreateNumber(value) }),
    );
}

fn replace(job: *mut Json, key: &CStr, value: Option<Owned>) {
    if let Some(value) = value
        && unsafe { json::cJSON_ReplaceItemInObjectCaseSensitive(job, key.as_ptr(), value.ptr()) }
            != 0
    {
        value.into_raw();
    }
}

fn bytes_remaining(job: Row) -> u64 {
    let total = job.integer(c"totalBytes").unwrap_or_default() as u64;
    let done = job.integer(c"processedBytes").unwrap_or_default() as u64;
    total.saturating_sub(done)
}

fn show_job(job: Owned, operation: Operation) {
    let left = {
        let _lock = LibraryLock::acquire();
        let old = Row(unsafe { orbit_library_storage_job_locked() });
        let next = job.row();
        if operation == Operation::Move
            && next.text(c"operation") == c"delete"
            && old.text(c"operation") == c"move"
        {
            for key in [c"titleId", c"destination", c"totalBytes", c"processedBytes"] {
                replace(job.ptr(), key, old.member(key).duplicate());
            }
            new_message(job.ptr(), c"state", c"finalizing");
            new_flag(job.ptr(), c"cancellable", false);
        }
        new_message(job.ptr(), c"operation", operation.name());
        new_flag(job.ptr(), c"active", true);
        let left = bytes_remaining(job.row());
        unsafe { orbit_library_publish_storage_job_locked(job.into_raw()) };
        left
    };
    unsafe { orbit_library_hold_storage_left(left) };
}

fn read_progress(bytes: i64) {
    let _lock = LibraryLock::acquire();
    let job = unsafe { orbit_library_storage_job_locked() };
    new_message(job, c"state", c"verifying");
    new_flag(
        job,
        c"cancellable",
        MOVE_PHASE.load(Relaxed) != MOVE_FINALIZING,
    );
    new_number(job, c"processedBytes", bytes as f64);
    new_number(job, c"speed", 0.0);
}

struct Stage<'a> {
    operation: Operation,
    source: &'a CStr,
    destination: Option<&'a CStr>,
}

impl Stage<'_> {
    fn matches(&self, expected: u64, id: u64, source: &CStr, destination: &CStr) -> bool {
        expected != 0
            && id == expected
            && self.source == source
            && self.destination.is_none_or(|path| path == destination)
    }

    fn wait(
        &self,
        transport: ShadowMount,
        response: Option<Owned>,
        error: &mut ErrorBuffer,
    ) -> Result<(), Failure> {
        let mut current = response.and_then(|response| normalize_job(response.row()));
        let id = current
            .as_ref()
            .and_then(|job| job.row().integer(c"id"))
            .unwrap_or_default() as u64;
        let mut sent_cancel = false;
        loop {
            let Some(job) = current.filter(|job| {
                let row = job.row();
                self.matches(
                    id,
                    row.integer(c"id").unwrap_or_default() as u64,
                    row.text(c"source"),
                    row.text(c"destination"),
                )
            }) else {
                let _lock = LibraryLock::acquire();
                unsafe { orbit_library_monitor_storage_job_locked() };
                return Err(Failure::unconfirmed(self.operation.unconfirmed()));
            };
            let row = job.row();
            let active = row.flag(c"active") == Some(true);
            let complete = matches!(row.text(c"state").to_bytes(), b"complete" | b"completed");
            let failed =
                (!active && (!complete || row.integer(c"result") != Some(0.0))).then(|| {
                    let message = row.text(c"error");
                    if message.is_empty() {
                        Failure::failed(self.operation.stopped())
                    } else {
                        Failure {
                            code: -1,
                            message: Cow::Owned(
                                CString::new(
                                    &message.to_bytes()[..message.to_bytes().len().min(255)],
                                )
                                .expect("C string has no embedded NUL"),
                            ),
                        }
                    }
                });
            show_job(job, self.operation);
            if let Some(failed) = failed {
                return Err(failed);
            }
            if !active {
                return Ok(());
            }
            if self.operation == Operation::Move && !sent_cancel && MOVE_CANCELLED.load(Relaxed) {
                let body = CString::new(format!("{{\"job_id\":{id}}}")).expect("numeric job ID");
                transport.request(c"games/storage/cancel", &body, &mut [0; 256]);
                sent_cancel = true;
            }
            if unsafe { orbit_is_stopping() } {
                return Err(Failure {
                    code: -2,
                    message: Cow::Owned(text(error).to_owned()),
                });
            }
            thread::sleep(Duration::from_millis(200));
            current = transport
                .request(c"games/storage/status", c"{}", error)
                .and_then(|response| normalize_job(response.row()));
        }
    }
}

fn copied_path(source: &CStr, directory: &CStr) -> Option<CString> {
    let source = source.to_bytes();
    let leaf = source.iter().rposition(|&byte| byte == b'/')?;
    let joined = [directory.to_bytes(), &source[leaf..]].concat();
    (joined.len() < 1024).then(|| CString::new(joined).expect("joined C strings"))
}

fn source_body(key: &CStr, value: &CStr, confirm: bool) -> Option<Owned> {
    let body = Owned::object()?;
    add_text(body.ptr(), &[(key, value)]);
    if confirm {
        flag(body.ptr(), c"confirm", true);
    }
    Some(body)
}

fn run_move(
    transport: ShadowMount,
    body: Row,
    source: &CStr,
    destination: &CStr,
    original: library_verify::Identity,
) -> Result<(), Failure> {
    let mut error = [0; 256];
    let started = transport.post(c"games/copy", body, &mut error);
    Stage {
        operation: Operation::Move,
        source,
        destination: Some(destination),
    }
    .wait(transport, started, &mut error)?;

    read_progress(0);
    library_verify::verify_copy(
        source,
        destination,
        original,
        &|| MOVE_CANCELLED.load(Relaxed) || unsafe { orbit_is_stopping() },
        &mut read_progress,
    ).map_err(|error| match error {
        VerifyError::Cancelled => Failure { code: 1, message: Cow::Borrowed(MOVE_CANCELLED_MESSAGE) },
        VerifyError::Changed => Failure::failed(
            c"The copied files could not be verified. The original has been kept; check both drives before trying again.",
        ),
    })?;
    if library_verify::source_identity(source) != Some(original) {
        return Err(Failure::failed(LOCATION_CHANGED));
    }
    let verified =
        library_verify::source_identity(destination).ok_or(Failure::failed(LOCATION_CHANGED))?;
    if !transport.manual_source(c"manual/add", destination, &mut error) {
        return Err(Failure::failed(/* i18n */
            c"The copy is verified, but ShadowMount could not register its new location. The original has been kept.",
        ));
    }
    if library_verify::source_identity(source) != Some(original)
        || library_verify::source_identity(destination) != Some(verified)
    {
        return Err(Failure::failed(LOCATION_CHANGED));
    }
    {
        let _lock = LibraryLock::acquire();
        if MOVE_CANCELLED.load(Relaxed) || unsafe { orbit_is_stopping() } {
            return Err(Failure::failed(MOVE_CANCELLED_MESSAGE));
        }
        MOVE_PHASE.store(MOVE_FINALIZING, Relaxed);
        let job = unsafe { orbit_library_storage_job_locked() };
        new_message(job, c"state", c"finalizing");
        new_flag(job, c"cancellable", false);
    }

    // The copy may be selected for this title now. Remove only the pinned source path.
    let body = source_body(c"path", source, true);
    let response = body.and_then(|body| transport.post(c"sources/delete", body.row(), &mut error));
    if response
        .as_ref()
        .is_some_and(|response| !success(response.row()))
    {
        return Err(Failure::failed(/* i18n */
            c"The copy is verified, but ShadowMount could not remove the original. Both locations are kept; update ShadowMount or check its storage status.",
        ));
    }
    Stage {
        operation: Operation::Move,
        source,
        destination: None,
    }
    .wait(transport, response, &mut error)?;
    if !transport.manual_source(c"manual/remove", source, &mut error) {
        return Err(Failure::failed(/* i18n */
            c"The verified game has moved, but ShadowMount's old source entry could not be removed. The new copy is kept.",
        ));
    }
    transport.rescan();
    Ok(())
}

fn verified_move(
    transport: ShadowMount,
    body: Row,
    source: &CStr,
    target: &CStr,
) -> Result<(), Failure> {
    let original = library_verify::source_identity(source).ok_or(Failure::failed(NO_SOURCE))?;
    let destination = copied_path(source, target).ok_or(Failure::failed(c""))?;
    {
        let _lock = LibraryLock::acquire();
        MOVE_CANCELLED.store(false, Relaxed);
        MOVE_PHASE.store(MOVE_ACTIVE, Relaxed);
    }
    let result = run_move(transport, body, source, &destination, original);
    let _lock = LibraryLock::acquire();
    MOVE_PHASE.store(MOVE_IDLE, Relaxed);
    let job = unsafe { orbit_library_storage_job_locked() };
    let failure = result.as_ref().err();
    if !job.is_null() && failure.is_none_or(|failure| failure.code != -2) {
        new_flag(job, c"active", false);
        new_flag(job, c"cancellable", false);
        new_message(
            job,
            c"state",
            if failure.is_some() {
                c"failed"
            } else {
                c"completed"
            },
        );
        new_message(
            job,
            c"error",
            failure.map_or(c"", |failure| &failure.message),
        );
    }
    result
}

fn delete_game(transport: ShadowMount, capabilities: Row, game: Row) -> Result<bool, Failure> {
    let path = game.text(c"path");
    let title = game.text(c"titleId");
    let original = library_verify::source_identity(path).ok_or(Failure::failed(NO_SOURCE))?;
    let mut error = [0; 256];
    if game.flag(c"mounted") == Some(true) {
        if !capabilities.has(c"unmount_game") {
            return Err(Failure::failed(
                /* i18n */ c"Update ShadowMount to delete a mounted game.",
            ));
        }
        let unmounted = source_body(c"title_id", title, false)
            .and_then(|body| transport.post(c"games/unmount", body.row(), &mut error))
            .is_some_and(|response| {
                let row = response.row();
                success(row)
                    && row.text(c"title_id") == title
                    && row.flag(c"mounted") == Some(false)
            });
        if !unmounted {
            return Err(Failure::failed(/* i18n */
                c"ShadowMount couldn't unmount this game, so it was kept. Close the game and try again.",
            ));
        }
    }
    if library_verify::source_identity(path) != Some(original) {
        return Err(Failure::failed(
            /* i18n */ c"This game's source changed. Select it again.",
        ));
    }
    let body = source_body(c"title_id", title, true);
    error[0] = 0;
    let response = body.and_then(|body| transport.post(c"games/delete", body.row(), &mut error));
    let refused = response.as_ref().map_or_else(
        || text(&error).to_bytes().starts_with(b"ShadowMount: "),
        |response| !success(response.row()),
    );
    if refused {
        return Err(Failure::failed(
            /* i18n */ c"ShadowMount could not delete this game. It was kept.",
        ));
    }
    Stage {
        operation: Operation::Delete,
        source: path,
        destination: None,
    }
    .wait(transport, response, &mut error)?;

    if capabilities.has(c"remove_manual_source") {
        transport.manual_source(c"manual/remove", path, &mut error);
    }
    let icon_left = game.flag(c"installed") == Some(true)
        && !(capabilities.has(c"uninstall_game")
            && source_body(c"title_id", title, false)
                .and_then(|body| transport.post(c"games/uninstall", body.row(), &mut error))
                .is_some_and(|response| success(response.row())));
    transport.rescan();
    unsafe { orbit_library_follow_scan() };
    Ok(icon_left)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_verified_move(
    port: c_int,
    body: *const Json,
    source: *const c_char,
    target: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let result = verified_move(
        ShadowMount(port),
        Row(body),
        unsafe { CStr::from_ptr(source) },
        unsafe { CStr::from_ptr(target) },
    );
    result.map_or_else(|failure| failure.write(error, capacity), |()| 0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_delete_game(
    port: c_int,
    caps: *const Json,
    game: *const Json,
    icon_left: *mut bool,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    match delete_game(ShadowMount(port), Row(caps), Row(game)) {
        Ok(left) => {
            unsafe { icon_left.write(left) };
            0
        }
        Err(failure) => failure.write(error, capacity),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_manual_source(
    port: c_int,
    route: *const c_char,
    path: *const c_char,
    error: *mut c_char,
    capacity: usize,
) -> bool {
    let mut detail = [0; 256];
    let ok = ShadowMount(port).manual_source(
        unsafe { CStr::from_ptr(route) },
        unsafe { CStr::from_ptr(path) },
        &mut detail,
    );
    if detail[0] != 0 {
        unsafe { copy_text(error, capacity, text(&detail).to_bytes()) };
    }
    ok
}

/// The caller holds the library mutex and has already validated a positive job ID.
#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_library_cancel_move_locked(id: i64) -> c_int {
    let phase = MOVE_PHASE.load(Relaxed);
    if phase == MOVE_IDLE {
        return 0;
    }
    let job = Row(unsafe { orbit_library_storage_job_locked() });
    if job.integer(c"id") != Some(id as f64) {
        return 0;
    }
    if phase == MOVE_FINALIZING {
        return 409;
    }
    MOVE_CANCELLED.store(true, Relaxed);
    202
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_matches_the_pinned_job_and_both_paths() {
        let source = c"/user/homebrew/game";
        let destination = c"/mnt/ext0/homebrew/game";
        let stage = Stage {
            operation: Operation::Move,
            source,
            destination: Some(destination),
        };
        assert!(stage.matches(7, 7, source, destination));
        assert!(!stage.matches(0, 0, source, destination));
        assert!(!stage.matches(7, 8, source, destination));
        assert!(!stage.matches(7, 7, source, c"/mnt/ext1/homebrew/game"));
        assert!(!stage.matches(7, 7, c"/user/homebrew/other", destination));
    }
}
