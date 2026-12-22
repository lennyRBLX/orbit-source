use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    mem::MaybeUninit,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    ptr,
    sync::{Mutex, MutexGuard, PoisonError},
};

use super::{
    fs,
    http_response::Request,
    json::{self, Json},
    release::text,
    state_lock::OrbitLock,
};

const EVENT_LIMIT: usize = 64;
const TRACE_LIMIT: usize = 1024;
const CURRENT: &CStr = c"startup-status.json";
const PREVIOUS: &CStr = c"startup-previous.json";
const TEMPORARY: &CStr = c".startup-status.tmp";
const FOLDER: &CStr = c"orbit-diagnostics";
const SAVE_FAILED: (c_int, &CStr) = (503, c"Could not save the diagnostic report on that drive.");

#[repr(C)]
struct Job {
    source: *const c_char,
    status: *const c_char,
    error: *const c_char,
    attempts: c_uint,
    connections: c_uint,
    received: i64,
    total: i64,
    peak_buffered: u64,
    write_calls: u64,
    sync_calls: u64,
    buffer_wait_seconds: f64,
    write_seconds: f64,
    sync_seconds: f64,
}

#[repr(C)]
struct System {
    launcher_status: *const c_char,
    launcher_method: *const c_char,
    process_status: *const c_char,
    firmware: c_uint,
    catalogue_revision: c_uint,
    original_length: c_int,
    current_length: c_int,
    native_result: c_int,
    desktop: bool,
    state_healthy: bool,
    queue_backup: bool,
    launcher_error: bool,
}

#[repr(C)]
struct Drive {
    id: [c_char; 24],
    label: [c_char; 64],
    root: [c_char; 512],
    device: u64,
    inode: u64,
    external: bool,
}

unsafe extern "C" {
    fn orbit_diagnostic_job_locked(job: *const c_void) -> Job;
    fn orbit_diagnostic_system_locked() -> System;
    fn orbit_diagnostic_version() -> *const c_char;
    fn orbit_diagnostic_drives(drives: *mut Drive, capacity: usize) -> usize;
    fn orbit_diagnostic_drive_capacity() -> usize;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_state_job_row(index: usize, order: *mut c_uint) -> *const c_void;
    fn orbit_state_dir() -> RawFd;
    fn browser_diagnostics_locked() -> *mut Json;
    fn remote_sources_diagnostics_locked() -> *mut Json;
    fn storage_diagnostics() -> *mut Json;
    fn cJSON_Print(object: *const Json) -> *mut c_char;
}

#[derive(Clone, Copy)]
struct Event {
    at: libc::time_t,
    phase: Option<&'static CStr>,
    provider: &'static CStr,
    status: &'static CStr,
    reason: &'static CStr,
    download: usize,
    attempts: c_uint,
    connections: c_uint,
    http_status: c_long,
    curl_code: c_int,
    received: i64,
    total: i64,
    result: c_int,
}

impl Event {
    fn empty() -> Self {
        Self {
            at: now(),
            phase: None,
            provider: c"none",
            status: c"none",
            reason: c"none",
            download: 0,
            attempts: 0,
            connections: 0,
            http_status: 0,
            curl_code: 0,
            received: 0,
            total: 0,
            result: 0,
        }
    }

    fn for_job(index: usize, job: &Job) -> Self {
        Self {
            provider: allowed(job.source, PROVIDERS),
            status: allowed(job.status, JOB_STATES),
            reason: reason(unsafe { CStr::from_ptr(job.error) }.to_bytes()),
            download: index,
            attempts: job.attempts,
            connections: job.connections,
            received: job.received,
            total: job.total,
            ..Self::empty()
        }
    }

    fn json(self) -> *mut Json {
        let object = unsafe { json::cJSON_CreateObject() };
        if let Some(phase) = self.phase {
            add_text(object, c"phase", phase);
        }
        for (key, field) in [
            (c"provider", self.provider),
            (c"status", self.status),
            (c"reason", self.reason),
        ] {
            add_text(object, key, field);
        }
        for (key, field) in [
            (c"at", self.at as f64),
            (c"download", self.download as f64),
            (c"httpStatus", self.http_status as f64),
            (c"curlCode", f64::from(self.curl_code)),
            (c"attempts", f64::from(self.attempts)),
            (c"connections", f64::from(self.connections)),
            (c"received", self.received as f64),
            (c"total", self.total as f64),
        ] {
            number(object, key, field);
        }
        if self.download == 0 {
            number(object, c"result", self.result.into());
        }
        object
    }
}

struct Log {
    events: VecDeque<Event>,
    started: libc::time_t,
    trace: Option<RawFd>,
}

static LOG: Mutex<Log> = Mutex::new(Log {
    events: VecDeque::new(),
    started: 0,
    trace: None,
});

fn log() -> MutexGuard<'static, Log> {
    LOG.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Log {
    fn push(&mut self, event: Event) {
        if self.started == 0 {
            self.started = event.at;
        }
        if self.events.len() == EVENT_LIMIT {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

fn now() -> libc::time_t {
    unsafe { libc::time(ptr::null_mut()) }
}
fn version() -> &'static CStr {
    unsafe { CStr::from_ptr(orbit_diagnostic_version()) }
}

fn add_text(object: *mut Json, key: &CStr, value: &CStr) {
    unsafe { json::add_text(object, key, value) };
}

fn number(object: *mut Json, key: &CStr, value: f64) {
    unsafe { json::cJSON_AddNumberToObject(object, key.as_ptr(), value) };
}

fn flag(object: *mut Json, key: &CStr, value: bool) {
    unsafe { json::cJSON_AddBoolToObject(object, key.as_ptr(), value.into()) };
}

fn array(object: *mut Json, key: &CStr) -> *mut Json {
    unsafe { json::cJSON_AddArrayToObject(object, key.as_ptr()) }
}

fn add_owned(object: *mut Json, key: &CStr, value: *mut Json) {
    if unsafe { json::cJSON_AddItemToObject(object, key.as_ptr(), value) } == 0 {
        unsafe { json::cJSON_Delete(value) };
    }
}

fn child(object: *mut Json, key: &CStr) -> *mut Json {
    let value = unsafe { json::cJSON_CreateObject() };
    if unsafe { json::cJSON_AddItemToObject(object, key.as_ptr(), value) } == 0 {
        unsafe { json::cJSON_Delete(value) };
        ptr::null_mut()
    } else {
        value
    }
}

fn append(array: *mut Json, value: *mut Json) {
    if unsafe { json::cJSON_AddItemToArray(array, value) } == 0 {
        unsafe { json::cJSON_Delete(value) };
    }
}

fn allowed(value: *const c_char, options: &[&'static CStr]) -> &'static CStr {
    if value.is_null() {
        return c"unknown";
    }
    let value = unsafe { CStr::from_ptr(value) };
    options
        .iter()
        .copied()
        .find(|&option| option == value)
        .unwrap_or(c"unknown")
}

fn reason(error: &[u8]) -> &'static CStr {
    if error.is_empty() {
        return c"none";
    }
    if error == b"This download option is no longer available." {
        return c"source-disabled";
    }
    const GROUPS: &[(&[&[u8]], &CStr)] = &[
        (&[b"page instead of"], c"provider-returned-page"),
        (&[b"Source check failed"], c"source-check-failed"),
        (&[b"Source size changed"], c"source-size-changed"),
        (
            &[b"Source identity", b"Source changed"],
            c"source-identity-changed",
        ),
        (&[b"space"], c"insufficient-space"),
        (&[b"missing", b"Reconnect"], c"destination-unavailable"),
        (&[b"already exists"], c"destination-exists"),
        (&[b"SHA", b"checksum"], c"checksum-mismatch"),
        (&[b"partial"], c"partial-file-error"),
        (&[b"write", b"persist", b"save"], c"storage-write-failed"),
        (&[b"range", b"Range"], c"range-response-invalid"),
        (&[b"Transfer failed"], c"transfer-failed"),
        (&[b"archive", b"extract"], c"archive-error"),
    ];
    GROUPS
        .iter()
        .find_map(|(terms, bucket)| {
            terms
                .iter()
                .any(|term| error.windows(term.len()).any(|part| part == *term))
                .then_some(*bucket)
        })
        .unwrap_or(c"other-error")
}

fn trace_regular(stat: &fs::Metadata) -> bool {
    stat.is_file() && stat.links == 1 && (0..=TRACE_LIMIT as i64).contains(&stat.size)
}

fn trace_safe(dir: RawFd, name: &CStr) -> bool {
    match fs::metadata(dir, Some(name)) {
        Ok(stat) => trace_regular(&stat),
        Err(error) => error.kind() == ErrorKind::NotFound,
    }
}

#[unsafe(no_mangle)]
extern "C" fn diagnostics_begin() {
    // Main calls this after claiming the instance and before starting any workers.
    let dir = unsafe { orbit_state_dir() };
    if dir < 0 || !trace_safe(dir, CURRENT) || !trace_safe(dir, PREVIOUS) {
        return;
    }
    if fs::rename(dir, CURRENT, dir, PREVIOUS).is_err_and(|err| err.kind() != ErrorKind::NotFound) {
        return;
    }
    let _ = fs::sync(dir);
    log().trace = Some(dir);
}

fn write_file(fd: OwnedFd, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::close(file.into())
}

fn trace_write(dir: RawFd, event: Event) {
    if !trace_safe(dir, CURRENT)
        || !trace_safe(dir, TEMPORARY)
        || fs::unlink(dir, TEMPORARY, false).is_err_and(|err| err.kind() != ErrorKind::NotFound)
    {
        return;
    }
    let Ok(fd) = fs::open_at(
        dir,
        TEMPORARY,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    ) else {
        return;
    };
    // Trace strings come from static, allowlisted stage names and the compiled version.
    let bytes = format!(
        "{{\"schema\":1,\"version\":\"{}\",\"at\":{},\"phase\":\"{}\",\"status\":\"{}\",\"result\":{}}}\n",
        version().to_string_lossy(),
        event.at,
        event.phase.unwrap_or(c"unknown").to_string_lossy(),
        event.status.to_string_lossy(),
        event.result
    );
    if write_file(fd, bytes.as_bytes()).is_ok() && fs::rename(dir, TEMPORARY, dir, CURRENT).is_ok()
    {
        let _ = fs::sync(dir);
    } else {
        let _ = fs::unlink(dir, TEMPORARY, false);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn diagnostics_event_locked(
    phase: *const c_char,
    job: *const c_void,
    http_status: c_long,
    curl_code: c_int,
) {
    let base = if job.is_null() {
        Event::empty()
    } else {
        let index = (0..unsafe { orbit_queue_action_count() })
            .find(|&index| unsafe { orbit_queue_action_at(index) }.cast_const() == job)
            .map_or(0, |index| index + 1);
        Event::for_job(index, &unsafe { orbit_diagnostic_job_locked(job) })
    };
    log().push(Event {
        phase: Some(allowed(phase, PHASES)),
        http_status: if (100..=599).contains(&http_status) {
            http_status
        } else {
            0
        },
        curl_code: if (0..=999).contains(&curl_code) {
            curl_code
        } else {
            0
        },
        ..base
    });
}

#[unsafe(no_mangle)]
extern "C" fn diagnostics_stage(phase: *const c_char, status: *const c_char, result: c_int) {
    let _lock = OrbitLock::acquire();
    let event = Event {
        phase: Some(allowed(phase, PHASES)),
        status: allowed(status, STAGE_STATES),
        result,
        ..Event::empty()
    };
    let mut log = log();
    log.push(event);
    if let Some(dir) = log.trace {
        trace_write(dir, event);
    }
}

/// Record how long one step of a link installation took, in milliseconds.
/// Must not be called with the Orbit state lock held.
pub(super) fn stage_ms(phase: &CStr, ok: bool, started: std::time::Instant) {
    let ms = c_int::try_from(started.elapsed().as_millis()).unwrap_or(c_int::MAX);
    diagnostics_stage(
        phase.as_ptr(),
        if ok { c"ok" } else { c"error" }.as_ptr(),
        ms,
    );
}

const PHASES: &[&CStr] = &[
    c"startup",
    c"catalogue-cache",
    c"https",
    c"saved-state",
    c"process-identity",
    c"pairing",
    c"firmware",
    c"listener",
    c"listener-recovery",
    c"download-worker",
    c"launcher",
    c"integrations",
    c"catalogue",
    c"remote-sources",
    c"remote-refresh",
    c"updates",
    c"library",
    c"browser",
    c"artwork",
    c"notification",
    c"ready",
    c"shutdown",
    c"browser-modules",
    c"browser-user-service",
    c"browser-launch",
    c"browser-user-cleanup",
    c"browser-native-identity",
    c"browser-native-identity-cleanup",
    c"browser-native-return",
    c"queued",
    c"pause",
    c"resume",
    c"retry",
    c"cancel",
    c"transfer-start",
    c"transfer-end",
    c"extract-start",
    c"drive-recognised",
    c"stream-probe",
    c"stream-turn",
    c"stream-submit",
    c"stream-first-range",
];

const PROVIDERS: &[&CStr] = &[
    c"archive",
    c"vikingfile",
    c"akirabox",
    c"datanodes",
    c"1fichier",
    c"remote",
    c"link",
    c"direct-url",
];

const JOB_STATES: &[&CStr] = &[
    c"queued",
    c"downloading",
    c"verifying",
    c"waiting-extraction",
    c"inspecting",
    c"extracting",
    c"retrying",
    c"paused",
    c"cancelled",
    c"complete",
    c"error",
];

const STAGE_STATES: &[&CStr] = &[c"started", c"ok", c"error", c"skipped", c"requested"];

pub(super) fn snapshot() -> *mut Json {
    let object = unsafe { json::cJSON_CreateObject() };
    if object.is_null() {
        return object;
    }
    number(object, c"schema", 1.0);
    add_text(object, c"version", version());
    number(object, c"generatedAt", now() as f64);

    {
        let _lock = OrbitLock::acquire();
        let (started, events) = {
            let log = log();
            (log.started, log.events.clone())
        };
        let system = unsafe { orbit_diagnostic_system_locked() };
        number(object, c"startedAt", started as f64);
        add_text(
            object,
            c"platform",
            if system.desktop { c"desktop" } else { c"ps5" },
        );
        if system.firmware == 0 {
            add_text(object, c"firmware", c"unknown");
        } else {
            let firmware =
                CString::new(format!("0x{:08x}", system.firmware)).expect("hex firmware");
            add_text(object, c"firmware", &firmware);
        }
        add_text(object, c"loaderVersion", c"unknown");

        let process = child(object, c"processIdentity");
        add_text(process, c"status", unsafe {
            CStr::from_ptr(system.process_status)
        });
        number(
            process,
            c"originalNameLength",
            system.original_length.into(),
        );
        number(process, c"currentNameLength", system.current_length.into());
        number(process, c"nativeResult", system.native_result.into());

        flag(object, c"stateHealthy", system.state_healthy);
        flag(object, c"queueBackupCreated", system.queue_backup);
        number(
            object,
            c"catalogueRevision",
            system.catalogue_revision.into(),
        );

        let launcher = child(object, c"launcher");
        add_text(
            launcher,
            c"status",
            allowed(
                system.launcher_status,
                &[c"ready", c"error", c"checking", c"not-included"],
            ),
        );
        add_text(
            launcher,
            c"method",
            allowed(
                system.launcher_method,
                &[
                    c"title-directory",
                    c"system-refresh",
                    c"unavailable",
                    c"not-needed",
                ],
            ),
        );
        flag(launcher, c"hasError", system.launcher_error);
        add_owned(object, c"browser", unsafe { browser_diagnostics_locked() });
        add_owned(object, c"remoteSources", unsafe {
            remote_sources_diagnostics_locked()
        });

        let downloads = array(object, c"downloads");
        for index in 0..unsafe { orbit_queue_action_count() } {
            let mut order = 0;
            let job = unsafe { orbit_state_job_row(index, &mut order) };
            if job.is_null() {
                continue;
            }
            let job = unsafe { orbit_diagnostic_job_locked(job) };
            let event = Event::for_job(index + 1, &job).json();
            let writer = child(event, c"writer");
            number(writer, c"peakBufferedBytes", job.peak_buffered as f64);
            number(writer, c"writeCalls", job.write_calls as f64);
            number(writer, c"syncCalls", job.sync_calls as f64);
            number(writer, c"bufferWaitSeconds", job.buffer_wait_seconds);
            number(writer, c"writeSeconds", job.write_seconds);
            number(writer, c"syncSeconds", job.sync_seconds);
            append(downloads, event);
        }

        let recent = array(object, c"events");
        for event in events {
            append(recent, event.json());
        }
    }
    number(
        object,
        c"receiveSocketBuffer",
        f64::from(super::http_listener::orbit_http_listener_receive_buffer()),
    );
    let pools = child(object, c"connectionPools");
    for (name, status) in [c"public", c"other"]
        .into_iter()
        .zip(super::transfer_curl::share::diagnostics())
    {
        if let Some((features, failures)) = status {
            let pool = child(pools, name);
            flag(pool, c"dns", features & 1 != 0);
            flag(pool, c"tlsSessions", features & 2 != 0);
            flag(pool, c"connections", features & 4 != 0);
            number(pool, c"attachmentFailures", failures as f64);
        }
    }
    number(object, c"eventLimit", EVENT_LIMIT as f64);
    add_owned(object, c"storage", unsafe { storage_diagnostics() });
    object
}

fn short_word(text: &CStr) -> bool {
    let bytes = text.to_bytes();
    (1..=32).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'.' | b'-' | b'_'))
}

fn read_previous(dir: RawFd) -> Option<Request> {
    let fd = fs::open_at(
        dir,
        PREVIOUS,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    if !trace_regular(&fs::metadata(fd.as_raw_fd(), None).ok()?) {
        return None;
    }
    let mut content = Vec::new();
    File::from(fd)
        .take((TRACE_LIMIT + 1) as u64)
        .read_to_end(&mut content)
        .ok()?;
    if content.is_empty() || content.len() > TRACE_LIMIT {
        return None;
    }
    let value = content.split(|&byte| byte == 0).next()?;
    let value = CString::new(value).ok()?;
    let request = Request::parse(&value);
    (unsafe { json::cJSON_IsObject(request.0) } != 0).then_some(request)
}

fn previous_start() -> Option<*mut Json> {
    let dir = unsafe { orbit_state_dir() };
    if dir < 0 {
        return None;
    }
    let saved = read_previous(dir)?;
    let phase = saved.text(c"phase");
    let status = saved.text(c"status");
    if !short_word(phase) || !short_word(status) {
        return None;
    }
    let object = unsafe { json::cJSON_CreateObject() };
    if object.is_null() {
        return None;
    }
    for key in [c"schema", c"at", c"result"] {
        let field = saved.field(key);
        if unsafe { json::cJSON_IsNumber(field) } != 0 {
            number(object, key, unsafe { (*field).number });
        }
    }
    let version = saved.text(c"version");
    if short_word(version) {
        add_text(object, c"version", version);
    }
    add_text(object, c"phase", phase);
    add_text(object, c"status", status);
    Some(object)
}

fn client_info(input: &Request) -> *mut Json {
    let object = unsafe { json::cJSON_CreateObject() };
    let client = input.field(c"client");
    for key in [c"app", c"version", c"language", c"interface"] {
        let value = unsafe { json::text(client, key) };
        if short_word(value) {
            add_text(object, key, value);
        }
    }
    object
}

fn drives() -> Vec<Drive> {
    let capacity = unsafe { orbit_diagnostic_drive_capacity() };
    let mut records = Vec::<Drive>::with_capacity(capacity);
    let count = unsafe { orbit_diagnostic_drives(records.as_mut_ptr(), capacity) };
    // Native enumeration initialized these records and never writes beyond capacity.
    unsafe { records.set_len(count.min(capacity)) };
    records
}

fn open_report_folder(drive: &Drive) -> io::Result<OwnedFd> {
    let root = fs::open_at(libc::AT_FDCWD, text(&drive.root), fs::DIRECTORY_FLAGS, 0)?;
    let stat = fs::metadata(root.as_raw_fd(), None)?;
    if stat.device != drive.device || stat.inode != drive.inode {
        return Err(ErrorKind::NotFound.into());
    }
    match fs::mkdir(root.as_raw_fd(), FOLDER) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    fs::open_at(root.as_raw_fd(), FOLDER, fs::DIRECTORY_FLAGS, 0)
}

fn report_stamp() -> Option<CString> {
    let now = now();
    let mut utc = MaybeUninit::<libc::tm>::uninit();
    if unsafe { libc::gmtime_r(&now, utc.as_mut_ptr()) }.is_null() {
        return None;
    }
    let mut buffer = [0; 48];
    let size = unsafe {
        libc::strftime(
            buffer.as_mut_ptr(),
            buffer.len(),
            c"orbit-diagnostics-%Y%m%d-%H%M%S".as_ptr(),
            utc.as_ptr(),
        )
    };
    (size != 0).then(|| text(&buffer).to_owned())
}

fn save_report(drive: &Drive, report: &[u8]) -> io::Result<CString> {
    let folder = open_report_folder(drive)?;
    let stamp = report_stamp().ok_or(ErrorKind::InvalidData)?;
    let stamp = stamp.to_str().map_err(|_| ErrorKind::InvalidData)?;
    for copy in 1..=9 {
        let name = if copy == 1 {
            format!("{stamp}.txt")
        } else {
            format!("{stamp}-{copy}.txt")
        };
        let name = CString::new(name).expect("ASCII diagnostic filename");
        let dir = folder.as_raw_fd();
        let fd = match fs::open_at(
            dir,
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o644,
        ) {
            Ok(fd) => fd,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = write_file(fd, report) {
            let _ = fs::unlink(dir, &name, false);
            return Err(error);
        }
        return Ok(name);
    }
    Err(ErrorKind::AlreadyExists.into())
}

pub(super) fn export(input: &Request) -> Result<*mut Json, (c_int, &'static CStr)> {
    let wanted = input.text(c"storageId");
    let drives = drives();
    let drive = if wanted.is_empty() {
        drives
            .iter()
            .find(|drive| drive.external)
            .or_else(|| drives.last())
    } else {
        drives.iter().find(|drive| text(&drive.id) == wanted)
    };
    let Some(drive) = drive else {
        let error = if wanted.is_empty() {
            c"Connect a writable drive to your PS5."
        } else {
            c"That drive is unavailable. Connect it or choose another."
        };
        return Err((409, error));
    };

    let report = Request(unsafe { json::cJSON_CreateObject() });
    if report.0.is_null() {
        return Err(SAVE_FAILED);
    }
    add_text(report.0, c"report", c"orbit-diagnostics");
    let excluded = array(report.0, c"excludes");
    for item in [
        c"game titles",
        c"download links",
        c"file paths",
        c"passwords",
        c"tokens",
    ] {
        append(excluded, unsafe { json::cJSON_CreateString(item.as_ptr()) });
    }
    add_owned(report.0, c"client", client_info(input));
    if let Some(previous) = previous_start() {
        add_owned(report.0, c"previousStart", previous);
    }
    add_owned(report.0, c"service", snapshot());
    let rendered = unsafe { cJSON_Print(report.0) };
    if rendered.is_null() {
        return Err(SAVE_FAILED);
    }
    let result = save_report(drive, unsafe { CStr::from_ptr(rendered) }.to_bytes());
    unsafe { json::cJSON_free(rendered.cast()) };
    let name = result.map_err(|_| SAVE_FAILED)?;
    let path = CString::new(
        [
            text(&drive.root).to_bytes(),
            b"/",
            FOLDER.to_bytes(),
            b"/",
            name.to_bytes(),
        ]
        .concat(),
    )
    .expect("path has no interior NUL");
    let result = unsafe { json::cJSON_CreateObject() };
    add_text(result, c"path", &path);
    add_text(result, c"storageId", text(&drive.id));
    add_text(result, c"label", text(&drive.label));
    Ok(result)
}
