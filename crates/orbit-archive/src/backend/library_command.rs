use std::{
    borrow::Cow,
    ffi::{CStr, CString, c_char, c_int},
};

use super::{
    extract::copy_text,
    json::{self, Json},
    library_projection::{
        Owned, Row, add_text, normalize_inventory, normalize_job, normalize_storage, number,
        success, valid_title_id,
    },
    library_refresh, library_reservation,
    library_state::Admission,
    library_storage_job::ShadowMount,
    library_view::LibraryLock,
    release::text,
};

unsafe extern "C" {
    fn orbit_library_command_admission_locked() -> Admission;
    fn orbit_library_command_submit_locked(
        command: *mut Json,
        previous: *mut Json,
        result: *mut Json,
    );
    fn orbit_library_command_result(state: *const c_char, message: *const c_char);
    fn orbit_library_cancel_move_locked(id: i64) -> c_int;
    fn library_cancel_replacement(id: *const c_char, error: *mut c_char, cap: usize) -> c_int;
    fn orbit_library_dismiss(input: *const Json, error: *mut c_char, cap: usize) -> c_int;
    fn cJSON_Compare(a: *const Json, b: *const Json, case_sensitive: c_int) -> c_int;
    fn shadowmount_port() -> c_int;
    fn library_version_choices(games: *mut Json, request: bool);
    fn orbit_library_command_publish_measure_locked(games: *mut Json);
    fn orbit_library_command_replace_version(
        port: c_int,
        caps: *const Json,
        games: *const Json,
        input: *const Json,
        error: *mut c_char,
        capacity: usize,
    ) -> c_int;
    fn packages_path_busy(path: *const c_char) -> bool;
    fn orbit_library_monitor_storage_job_locked();
    fn orbit_library_request_locked(storage: bool, at: i64);
    fn orbit_library_follow_scan();
    fn orbit_library_delete_game(
        port: c_int,
        caps: *const Json,
        game: *const Json,
        icon_left: *mut bool,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
    fn orbit_library_verified_move(
        port: c_int,
        body: *const Json,
        source: *const c_char,
        target: *const c_char,
        error: *mut c_char,
        cap: usize,
    ) -> c_int;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Scan,
    Measure,
    Cancel,
    Mount,
    Unmount,
    Copy,
    Move,
    Delete,
    PreviewVersion,
    ReplaceVersion,
}

impl Action {
    fn parse(name: &CStr) -> Option<Self> {
        Some(match name.to_bytes() {
            b"scan" => Self::Scan,
            b"measure" => Self::Measure,
            b"cancel" => Self::Cancel,
            b"mount" => Self::Mount,
            b"unmount" => Self::Unmount,
            b"copy" => Self::Copy,
            b"move" => Self::Move,
            b"delete" => Self::Delete,
            b"preview-version" => Self::PreviewVersion,
            b"replace-version" => Self::ReplaceVersion,
            _ => return None,
        })
    }

    fn capability(self) -> &'static CStr {
        match self {
            Self::Scan => c"rescan",
            Self::Measure | Self::PreviewVersion | Self::ReplaceVersion => c"list_games",
            Self::Cancel => c"storage_job_cancel",
            Self::Mount => c"mount_game",
            Self::Unmount => c"unmount_game",
            Self::Copy => c"copy_game_source",
            Self::Move => c"move_game_source",
            Self::Delete => c"delete_game_source",
        }
    }

    fn needs_confirmation(self) -> bool {
        matches!(
            self,
            Self::Scan | Self::Move | Self::Unmount | Self::Delete | Self::ReplaceVersion
        )
    }

    fn transfer(self) -> bool {
        matches!(self, Self::Copy | Self::Move)
    }

    fn storage(self) -> bool {
        self.transfer() || matches!(self, Self::Cancel | Self::Delete)
    }

    fn uses_source(self) -> bool {
        !matches!(self, Self::Scan | Self::Measure | Self::Cancel)
    }
}

const BUSY: &CStr = /* i18n */
    c"Another Library operation is in progress. Wait for it to finish.";
const BAD_IDS: &CStr = /* i18n */
    c"Expected a supported action and its current Library identifiers.";
const FAILED: &CStr = /* i18n */
    c"Could not complete the Library action. Try again in a moment.";
const IN_USE: &CStr = /* i18n */ c"A download or transfer is using this.";
const SOURCE_CHANGED: &CStr = /* i18n */ c"This game's source changed. Select it again.";
const CONFIRM: &CStr = /* i18n */ c"Confirm this action first.";

fn valid_input(action: Action, input: Row) -> bool {
    let exact =
        |field: &CStr| input.text_field(field, 64) && input.text(field).to_bytes().len() == 64;
    input.text_field(c"requestId", 64)
        && input.text(c"requestId").to_bytes().len() >= 8
        && (!action.uses_source()
            || (valid_title_id(input.text(c"titleId").to_bytes()) && exact(c"sourceKey")))
        && (!action.transfer() || exact(c"destinationId"))
        && (action != Action::Cancel || input.integer(c"jobId").is_some_and(|id| id > 0.0))
}

fn confirmed_preview(result: Row, input: Row) -> bool {
    result.text(c"action") == c"preview-version"
        && result.text(c"state") == c"complete"
        && input.text(c"previewId") == result.text(c"id")
        && [
            c"from",
            c"target",
            c"identity",
            c"sourceKey",
            c"storageId",
            c"releaseId",
        ]
        .into_iter()
        .all(|key| input.text(key) == result.text(key))
}

fn queued_or_running(result: Row) -> bool {
    matches!(result.text(c"state").to_bytes(), b"queued" | b"running")
}

fn busy(snapshot: &Admission) -> bool {
    snapshot.pending || queued_or_running(Row(snapshot.result))
}

fn submit(action: Action, input: Row) -> Result<c_int, (c_int, &'static CStr)> {
    if !valid_input(action, input) {
        return Err((400, BAD_IDS));
    }
    if action.needs_confirmation() && input.flag(c"confirmed") != Some(true) {
        return Err((400, CONFIRM));
    }
    let _lock = LibraryLock::acquire();
    let snapshot = unsafe { orbit_library_command_admission_locked() };
    if !snapshot.available {
        return Err((503, /* i18n */ c"Library is unavailable."));
    }
    if action == Action::Cancel {
        match unsafe {
            orbit_library_cancel_move_locked(input.integer(c"jobId").unwrap_or_default() as i64)
        } {
            0 => {}
            409 => {
                return Err((
                    409,
                    /* i18n */
                    c"The verified move is finishing and can no longer be cancelled.",
                ));
            }
            accepted => return Ok(accepted),
        }
    }
    let request = input.text(c"requestId");
    let previous = Row(snapshot.previous);
    if request == previous.text(c"requestId") {
        return if unsafe { cJSON_Compare(input.0, previous.0, 1) } != 0 {
            Ok(202)
        } else {
            Err((
                409,
                /* i18n */ c"This request ID was already used for another action.",
            ))
        };
    }
    if busy(&snapshot) || (snapshot.monitoring && action != Action::Cancel) {
        return Err((409, BUSY));
    }
    if !snapshot.ready || !Row(snapshot.caps).has(action.capability()) {
        return Err((
            409,
            /* i18n */ c"This action needs a compatible ShadowMount version.",
        ));
    }
    if action == Action::ReplaceVersion && !confirmed_preview(Row(snapshot.result), input) {
        return Err((
            409,
            /* i18n */ c"This check is no longer available. Check the game again.",
        ));
    }
    const WAITING: &CStr = /* i18n */ c"Waiting to start…";
    let unavailable = (503, /* i18n */ c"Library is unavailable.");
    let command = input.duplicate().ok_or(unavailable)?;
    let previous = input.duplicate().ok_or(unavailable)?;
    let result = Owned::object().ok_or(unavailable)?;
    add_text(
        result.ptr(),
        &[
            (c"id", request),
            (c"action", input.text(c"action")),
            (c"titleId", input.text(c"titleId")),
            (c"state", c"queued"),
            (c"message", WAITING),
        ],
    );
    unsafe {
        orbit_library_command_submit_locked(
            command.into_raw(),
            previous.into_raw(),
            result.into_raw(),
        )
    };
    Ok(202)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_action(raw: *const Json, error: *mut c_char, cap: usize) -> c_int {
    let input = Row(raw);
    let name = input.text(c"action");
    if name == c"cancel-replacement" {
        let idle = {
            let _lock = LibraryLock::acquire();
            unsafe { orbit_library_command_admission_locked() }.idle
        };
        if idle {
            return unsafe {
                library_cancel_replacement(input.text(c"jobId").as_ptr(), error, cap)
            };
        }
        unsafe { copy_text(error, cap, BUSY.to_bytes()) };
        return 409;
    }
    if name == c"dismiss" {
        return unsafe { orbit_library_dismiss(raw, error, cap) };
    }
    let result = Action::parse(name)
        .ok_or((400, BAD_IDS))
        .and_then(|action| submit(action, input));
    result.unwrap_or_else(|(status, message)| {
        unsafe { copy_text(error, cap, message.to_bytes()) };
        status
    })
}

#[unsafe(no_mangle)]
extern "C" fn library_package_waiting() -> bool {
    let _lock = LibraryLock::acquire();
    let snapshot = unsafe { orbit_library_command_admission_locked() };
    busy(&snapshot) || snapshot.monitoring
}

pub(super) type Message = Cow<'static, CStr>;
type Outcome = Result<Message, Message>;
type Error = [c_char; 256];

fn message(value: &'static CStr) -> Message {
    Cow::Borrowed(value)
}

fn error_from(buffer: &Error, fallback: &'static CStr) -> Message {
    let value = text(buffer);
    if value.is_empty() {
        message(fallback)
    } else {
        Cow::Owned(value.to_owned())
    }
}

fn finished(state: &CStr, value: &CStr) {
    unsafe { orbit_library_command_result(state.as_ptr(), value.as_ptr()) };
}

pub(super) struct Hold(bool);

impl Hold {
    pub(super) fn acquire() -> Result<Self, Message> {
        if library_reservation::acquire() {
            Ok(Self(true))
        } else {
            Err(message(
                /* i18n */
                c"Another file operation is running. Wait for it to finish, or cancel it.",
            ))
        }
    }

    fn handed_off(&mut self) {
        self.0 = false;
    }

    fn monitor(&mut self) {
        monitor();
        self.handed_off();
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.0 {
            library_reservation::set_gate(false);
        }
    }
}

fn monitor() {
    let _lock = LibraryLock::acquire();
    unsafe { orbit_library_monitor_storage_job_locked() };
}

fn hold_paths(writing: &CStr, removing: &CStr, check: &CStr) -> Result<(), Message> {
    if library_reservation::hold_paths(writing, removing, check) {
        Err(message(IN_USE))
    } else {
        Ok(())
    }
}

fn inventory(port: ShadowMount, measured: bool, error: &mut Error) -> Result<Owned, Message> {
    let request = if measured {
        c"{\"include_size\":true}"
    } else {
        c"{\"include_size\":false}"
    };
    port.request(c"games", request, error)
        .and_then(|reply| normalize_inventory(reply.row(), error.as_mut_ptr(), error.len()))
        .ok_or_else(|| error_from(error, FAILED))
}

fn source(games: &Owned, input: Row, action: Action) -> Result<Row, Message> {
    let id = input.text(c"titleId");
    let mut matches = games
        .row()
        .rows()
        .filter(|game| game.text(c"titleId") == id);
    let row = matches.next();
    if matches.next().is_some() {
        return Err(message(
            /* i18n */ c"Multiple copies use this title ID.",
        ));
    }
    let game = row
        .filter(|game| game.text(c"sourceKey") == input.text(c"sourceKey"))
        .ok_or(message(SOURCE_CHANGED))?;
    if game.flag(c"managed") != Some(true)
        || game.flag(c"onDrive") != Some(true)
        || (action.storage() && game.flag(c"canManageSource") != Some(true))
    {
        return Err(message(
            /* i18n */ c"This source is missing or does not support that action.",
        ));
    }
    Ok(game)
}

fn title_body(title: &CStr) -> Result<Owned, Message> {
    let body = Owned::object().ok_or(message(FAILED))?;
    add_text(body.ptr(), &[(c"title_id", title)]);
    Ok(body)
}

fn storage_status(
    port: ShadowMount,
    caps: Row,
    action: Action,
    input: Row,
    error: &mut Error,
) -> Result<u64, Message> {
    if !caps.has(c"storage_job_status") {
        return Err(message(
            /* i18n */
            c"ShadowMount cannot report storage progress. Update it before managing files.",
        ));
    }
    let job = port
        .request(c"games/storage/status", c"{}", error)
        .and_then(|reply| normalize_job(reply.row()))
        .ok_or(message(
            /* i18n */ c"Cannot confirm the current storage job. Try again in a moment.",
        ))?;
    let active = job.row().flag(c"active") == Some(true);
    let cancellable = job.row().flag(c"cancellable") == Some(true);
    let id = job.row().integer(c"id").unwrap_or_default();
    library_refresh::accept_job(job);
    if action == Action::Cancel {
        if !active || !cancellable || input.integer(c"jobId") != Some(id) {
            return Err(message(
                /* i18n */ c"This job has finished or can no longer be cancelled.",
            ));
        }
    } else if active {
        return Err(message(
            c"A storage job is already running. Wait for it to finish.",
        ));
    }
    Ok(id as u64)
}

fn copied_path(source: &CStr, target: &CStr) -> Option<CString> {
    let (source, target) = (source.to_bytes(), target.to_bytes());
    let split = source.iter().rposition(|&byte| byte == b'/')?;
    if target == source
        || target == &source[..split]
        || target
            .strip_prefix(source)
            .is_some_and(|rest| rest.starts_with(b"/"))
    {
        return None;
    }
    let mut path = [target, &source[split..]].concat();
    path.truncate(1099); // Match the native storage-hold path's capacity.
    CString::new(path).ok()
}

fn destination_room(free: u64, requested: u64) -> Option<u64> {
    const MARGIN: u64 = 16 * 1024 * 1024;
    free.checked_sub(requested)?.checked_sub(MARGIN)
}

fn setup_copy(
    port: ShadowMount,
    game: Row,
    input: Row,
    action: Action,
    body: &Owned,
    error: &mut Error,
) -> Result<CString, Message> {
    const STALE: &CStr = /* i18n */
        c"The selected destination changed or is no longer writable. Choose it again.";
    const SIZE: &CStr = /* i18n */
        c"Could not verify this game's source size. Try again in a moment.";
    const SPACE: &CStr = /* i18n */
        c"Not enough free space after unfinished downloads on the destination drive.";
    let drives = port
        .request(c"storage", c"{}", error)
        .and_then(|reply| normalize_storage(reply.row()))
        .ok_or(message(STALE))?;
    let destination = drives
        .row()
        .member(c"destinations")
        .rows()
        .find(|row| row.text(c"id") == input.text(c"destinationId"))
        .filter(|row| row.flag(c"readOnly") != Some(true))
        .ok_or(message(STALE))?;
    let target = destination.text(c"path");
    let source = game.text(c"path");
    let writing = copied_path(source, target).ok_or(message(
        /* i18n */
        c"Choose a different destination outside the source folder.",
    ))?;
    hold_paths(
        &writing,
        if action == Action::Move { source } else { c"" },
        &writing,
    )?;
    let info = port
        .post(c"games/info", body.row(), error)
        .ok_or(message(SIZE))?;
    let info = info.row();
    if !success(info) || info.text(c"path") != source || info.integer(c"size_status") != Some(0.0) {
        return Err(message(SIZE));
    }
    let size = info.integer(c"size_bytes").ok_or(message(SIZE))? as u64;
    let free = destination.integer(c"freeBytes").unwrap_or_default() as u64;
    let room = destination_room(free, size).ok_or(message(SPACE))?;
    if !library_reservation::reserve(target, destination.text(c"mountPoint"), size, room) {
        return Err(message(SPACE));
    }
    add_text(body.ptr(), &[(c"destination_dir", target)]);
    Ok(target.to_owned())
}

fn failed_post(response: Option<&Owned>, error: &Error) -> Message {
    const UNCONFIRMED: &CStr = /* i18n */
        c"The action could not be confirmed. Try again in a moment.";
    if text(error).is_empty()
        && let Some(response) = response
    {
        let row = response.row();
        let detail = row.text(c"error");
        if !detail.is_empty() {
            let bytes = detail.to_bytes();
            return Cow::Owned(
                CString::new(&bytes[..bytes.len().min(255)]).expect("C string contains no NUL"),
            );
        }
    }
    error_from(error, UNCONFIRMED)
}

fn accept_response(response: Owned) -> Result<(), Message> {
    if let Some(job) = normalize_job(response.row()) {
        library_refresh::accept_job(job);
        Ok(())
    } else {
        monitor();
        Err(message(
            /* i18n */
            c"Storage request sent, but its result is unconfirmed. Check storage progress.",
        ))
    }
}

fn transfer_game(
    port: ShadowMount,
    action: Action,
    input: Row,
    caps: Row,
    game: Row,
    error: &mut Error,
) -> Outcome {
    let path = game.text(c"path");
    if unsafe { packages_path_busy(path.as_ptr()) } {
        let detail = if action == Action::Delete {
            /* i18n */
            c"Wait for package installation to finish before deleting this game."
        } else {
            /* i18n */
            c"Wait for package installation to finish before moving or copying its source."
        };
        return Err(message(detail));
    }
    if action != Action::Delete && game.flag(c"mounted") == Some(true) {
        return Err(message(
            /* i18n */ c"Unmount this game before copying or moving its source.",
        ));
    }
    let mut hold = Hold::acquire()?;
    if action == Action::Delete {
        hold_paths(c"", path, path)?;
        let mut icon = false;
        let code = unsafe {
            orbit_library_delete_game(
                port.0,
                caps.0,
                game.0,
                &mut icon,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if code == -2 {
            hold.handed_off();
        }
        if code != 0 {
            return Err(error_from(error, FAILED));
        }
        const ICON: &CStr = /* i18n */
            c"Game deleted. Delete its icon from the PS5 home screen.";
        const DELETED: &CStr = /* i18n */ c"Game deleted.";
        return Ok(message(if icon { ICON } else { DELETED }));
    }

    let body = title_body(input.text(c"titleId"))?;
    let target = setup_copy(port, game, input, action, &body, error)?;
    if action == Action::Move {
        if ![
            c"copy_game_source",
            c"delete_game_source",
            c"add_manual_source",
            c"remove_manual_source",
        ]
        .into_iter()
        .all(|cap| caps.has(cap))
        {
            return Err(message(
                /* i18n */
                c"Update ShadowMount to move games with copy verification and source registration.",
            ));
        }
        let status = unsafe {
            orbit_library_verified_move(
                port.0,
                body.ptr(),
                path.as_ptr(),
                target.as_ptr(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == -2 {
            hold.handed_off();
        }
        return if status == 0 {
            Ok(message(
                /* i18n */
                c"Game moved. The copy was verified before the original was removed.",
            ))
        } else {
            Err(error_from(error, FAILED))
        };
    }

    let reply = port.post(c"games/copy", body.row(), error);
    match reply {
        Some(reply) if success(reply.row()) => {
            let result = accept_response(reply);
            hold.handed_off();
            result?;
            Ok(message(
                /* i18n */
                c"Storage operation started. Progress is available in Library and Storage.",
            ))
        }
        reply => {
            // An unconfirmed POST can have started a copy. Keep the gate through the next poll.
            hold.monitor();
            Err(failed_post(reply.as_ref(), error))
        }
    }
}

fn run_action(port: ShadowMount, action: Action, input: Row) -> Outcome {
    let mut error = [0; 256];
    let version = port.request(c"version", c"{}", &mut error);
    let caps = version
        .as_ref()
        .map(Owned::row)
        .filter(|row| success(*row) && row.integer(c"api_version") == Some(1.0))
        .map(|row| row.member(c"capabilities"))
        .filter(|caps| unsafe { json::cJSON_IsArray(caps.0) != 0 })
        .filter(|caps| caps.has(action.capability()))
        .ok_or(message(
            /* i18n */
            c"This action is unavailable in the running ShadowMount version.",
        ))?;

    if matches!(
        action,
        Action::PreviewVersion | Action::ReplaceVersion | Action::Measure
    ) {
        let measured = action == Action::Measure;
        let games = inventory(port, measured, &mut error)?;
        super::library_installed::add_installed_packages(games.ptr(), caps);
        if measured {
            unsafe { library_version_choices(games.ptr(), false) };
            let _lock = LibraryLock::acquire();
            unsafe { orbit_library_command_publish_measure_locked(games.into_raw()) };
            return Ok(message(
                /* i18n */ c"Game sizes updated. Unavailable sizes are shown separately.",
            ));
        }
        let code = unsafe {
            orbit_library_command_replace_version(
                port.0,
                caps.0,
                games.ptr(),
                input.0,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        return if code == 0 {
            Ok(Cow::Owned(text(&error).to_owned()))
        } else {
            Err(error_from(&error, FAILED))
        };
    }

    let job_id = if action.storage() {
        storage_status(port, caps, action, input, &mut error)?
    } else {
        0
    };
    if action == Action::Scan {
        let reply = port.request(c"scan", c"{\"reset_attempts\":false}", &mut error);
        if !reply.as_ref().is_some_and(|reply| success(reply.row())) {
            return Err(failed_post(reply.as_ref(), &error));
        }
        unsafe { orbit_library_follow_scan() };
        return Ok(message(
            /* i18n */
            c"Scan requested. Games ShadowMount finds appear here in a minute or so.",
        ));
    }
    if action == Action::Cancel {
        let body = Owned::object().ok_or(message(FAILED))?;
        number(body.ptr(), c"job_id", job_id as f64);
        let reply = port.post(c"games/storage/cancel", body.row(), &mut error);
        match reply {
            Some(reply) if success(reply.row()) => accept_response(reply)?,
            reply => return Err(failed_post(reply.as_ref(), &error)),
        }
        return Ok(message(
            /* i18n */ c"Cancellation requested. Waiting for the storage job to stop.",
        ));
    }

    let games = inventory(port, false, &mut error)?;
    let game = source(&games, input, action)?;
    if action.storage() {
        return transfer_game(port, action, input, caps, game, &mut error);
    }
    let mounted = action == Action::Mount;
    let id = input.text(c"titleId");
    if (game.flag(c"mounted") == Some(true)) == mounted {
        const MOUNTED: &CStr = /* i18n */ c"Already mounted.";
        const UNMOUNTED: &CStr = /* i18n */ c"Already unmounted.";
        return Ok(message(if mounted { MOUNTED } else { UNMOUNTED }));
    }
    let body = title_body(id)?;
    let route = if mounted {
        c"games/mount"
    } else {
        c"games/unmount"
    };
    let reply = port.post(route, body.row(), &mut error);
    let result = reply
        .as_ref()
        .map(Owned::row)
        .filter(|reply| success(*reply))
        .ok_or_else(|| failed_post(reply.as_ref(), &error))?;
    if result.text(c"title_id") != id || result.flag(c"mounted") != Some(mounted) {
        return Err(message(
            /* i18n */ c"The mount result could not be confirmed. Try again in a moment.",
        ));
    }
    const MOUNTED: &CStr = /* i18n */ c"Game mounted.";
    const UNMOUNTED: &CStr = /* i18n */ c"Game unmounted.";
    Ok(message(if mounted { MOUNTED } else { UNMOUNTED }))
}

#[unsafe(no_mangle)]
extern "C" fn orbit_library_worker_execute_command(raw: *mut Json) {
    finished(
        c"running",
        /* i18n */ c"Checking current game and drive status…",
    );
    let input = Row(raw);
    let result = Action::parse(input.text(c"action"))
        .ok_or(message(BAD_IDS))
        .and_then(|action| run_action(ShadowMount(unsafe { shadowmount_port() }), action, input));
    let succeeded = match result {
        Ok(detail) => {
            const UPDATED: &CStr = /* i18n */ c"Library updated.";
            finished(
                c"complete",
                if detail.is_empty() { UPDATED } else { &detail },
            );
            true
        }
        Err(detail) => {
            finished(c"error", &detail);
            false
        }
    };
    let _lock = LibraryLock::acquire();
    unsafe {
        orbit_library_request_locked(false, -1);
        if succeeded {
            orbit_library_request_locked(true, -1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_rejects_source_parent_and_descendants() {
        let source = c"/drive/homebrew/foo";
        for dir in [
            c"/drive/homebrew",
            c"/drive/homebrew/foo",
            c"/drive/homebrew/foo/sub",
        ] {
            assert!(copied_path(source, dir).is_none());
        }
        assert_eq!(
            copied_path(source, c"/drive/homebrew/foobar")
                .unwrap()
                .as_c_str(),
            c"/drive/homebrew/foobar/foo"
        );
    }

    #[test]
    fn copy_headroom_never_consumes_reserved_margin() {
        let margin = 16 * 1024 * 1024;
        assert_eq!(destination_room(margin + 19, 19), Some(0));
        assert_eq!(destination_room(margin + 19, 20), None);
        assert_eq!(destination_room(margin, u64::MAX), None);
    }
}
