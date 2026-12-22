// Get everything adds one release at a time. A provider page can pause the
// sequence until its file is queued, and installInOrder chains the added jobs.
use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::{
    extract::copy_text,
    json::{self, Json},
    queue::{InitialInstall, create_delivery_locked, job_action_locked},
    release::Release,
    state_lock::OrbitLock,
};

const MAX_ITEMS: usize = 64;
const PAGE_POLL: Duration = Duration::from_millis(500);
const MISSING: &CStr =
    c"This item isn't in the PS5's catalogue yet. Refresh the catalogue on the PS5, then try again.";

#[repr(C)]
struct JobView {
    id: *const c_char,
    release_id: *const c_char,
    storage_id: *const c_char,
    status: *const c_char,
    history_removing: bool,
}

unsafe extern "C" {
    fn orbit_queue_stopping() -> bool;
    fn orbit_queue_action_count() -> usize;
    fn orbit_queue_action_at(index: usize) -> *mut c_void;
    fn orbit_state_wake_workers_locked();
    fn orbit_bundle_job_view(job: *const c_void) -> JobView;
    fn orbit_bundle_set_install(job: *mut c_void, after: *const c_char);
    fn orbit_bundle_drive_locked(id: *const c_char) -> *mut c_void;
    fn release_find_into_locked(id: *const c_char, out: *mut Release) -> *const Release;
    fn release_download_title(release: *const Release, title: *mut c_char, capacity: usize);
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn debrid_default_locked(release: *const Release) -> bool;
    fn job_find(id: *const c_char) -> *mut c_void;
    fn job_resumable_cancel_locked(job: *const c_void) -> bool;
    fn job_space_needed(release: *const Release) -> u64;
    fn job_space_fits_locked(drive: *const c_void, bytes: u64) -> bool;
    fn packages_auto_install(id: *const c_char, after: *const c_char);
    fn state_save_locked() -> c_int;
    fn browser_status() -> *mut Json;
    fn browser_action(input: *const Json, error: *mut c_char, capacity: usize) -> c_int;
    fn random_hex(out: *mut c_char, bytes: usize);
}

struct JsonDoc(*mut Json);

impl JsonDoc {
    fn object() -> Self {
        Self(unsafe { json::cJSON_CreateObject() })
    }

    fn set(&self, key: &CStr, value: &CStr) {
        unsafe { json::add_text(self.0, key, value) };
    }

    fn flag(&self, key: &CStr, on: bool) {
        unsafe { json::cJSON_AddBoolToObject(self.0, key.as_ptr(), c_int::from(on)) };
    }

    fn into_raw(mut self) -> *mut Json {
        std::mem::replace(&mut self.0, ptr::null_mut())
    }
}

impl Drop for JsonDoc {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

struct Drive(NonNull<c_void>);

impl Drop for Drive {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.as_ptr()) };
    }
}

// Job views are valid while the caller holds orbit.mutex.
fn storage_jobs(storage: &CStr) -> impl Iterator<Item = (*mut c_void, JobView)> + '_ {
    (0..unsafe { orbit_queue_action_count() }).filter_map(move |index| {
        let job = unsafe { orbit_queue_action_at(index) };
        let view = unsafe { orbit_bundle_job_view(job) };
        let matches = !view.history_removing
            && unsafe {
                !CStr::from_ptr(view.id).is_empty() && CStr::from_ptr(view.storage_id) == storage
            };
        matches.then_some((job, view))
    })
}

fn matching_jobs<'a>(
    release: &'a CStr,
    storage: &'a CStr,
) -> impl Iterator<Item = (*mut c_void, JobView)> + 'a {
    storage_jobs(storage)
        .filter(move |(_, view)| unsafe { CStr::from_ptr(view.release_id) == release })
}

fn release_locked(id: &CStr) -> Option<Release> {
    let mut projected = Release::empty();
    unsafe { release_find_into_locked(id.as_ptr(), &mut projected).as_ref() }.copied()
}

#[derive(Clone, Copy)]
enum Delivery {
    Auto,
    Direct,
    TorBox,
}

impl Delivery {
    fn parse(value: &CStr) -> Option<Self> {
        match value.to_bytes() {
            b"" => Some(Self::Auto),
            b"direct" => Some(Self::Direct),
            b"torbox" => Some(Self::TorBox),
            _ => None,
        }
    }

    fn arg(self) -> *const c_char {
        match self {
            Self::Auto => ptr::null(),
            Self::Direct => c"direct".as_ptr(),
            Self::TorBox => c"torbox".as_ptr(),
        }
    }
}

struct Item {
    release_id: CString,
    delivery: Delivery,
    kind: &'static CStr,
    title: CString,
    state: &'static CStr,
    job_id: CString,
    message: CString,
}

impl Item {
    fn new(release: &Release, delivery: Delivery) -> Self {
        let mut title = [0; 512];
        unsafe { release_download_title(release, title.as_mut_ptr(), title.len()) };
        Self {
            release_id: release.id().to_owned(),
            delivery,
            kind: if release.addon_id[0] == 0 {
                c"game"
            } else {
                c"dlc"
            },
            title: super::release::text(&title).to_owned(),
            state: c"pending",
            job_id: CString::default(),
            message: CString::default(),
        }
    }

    fn json(&self) -> JsonDoc {
        let row = JsonDoc::object();
        row.set(c"releaseId", &self.release_id);
        row.set(c"title", &self.title);
        row.set(c"kind", self.kind);
        row.set(c"state", self.state);
        row.set(c"jobId", &self.job_id);
        row.set(c"message", &self.message);
        row
    }

    fn done(&mut self, state: &'static CStr, message: &CStr) {
        self.state = state;
        self.message = CString::new(&message.to_bytes()[..message.to_bytes().len().min(255)])
            .expect("source is a CStr");
    }
}

struct Page {
    id: CString,
    cancel_sent: bool,
}

struct Bundle {
    id: CString,
    state: &'static CStr,
    message: CString,
    storage: CString,
    client: CString,
    install_in_order: bool,
    return_to_orbit: bool,
    page: Option<Page>,
    last_job: CString,
    items: Vec<Item>,
    next: usize,
    active: bool,
    cancel: bool,
}

impl Bundle {
    fn skip_remaining(&mut self) {
        for item in &mut self.items[self.next..] {
            item.done(c"skipped", c"");
        }
        self.next = self.items.len();
    }

    fn fail(&mut self, message: &CStr) {
        let item = &mut self.items[self.next];
        item.done(c"failed", message);
        self.next += 1;
        if self.install_in_order {
            self.message = item.message.clone();
            self.skip_remaining();
            self.state = c"stopped";
        }
    }

    fn predecessor(&self) -> &CStr {
        if self.install_in_order {
            self.last_job.as_c_str()
        } else {
            c""
        }
    }

    // Browser handoffs and reused jobs are already durable.
    fn add(&mut self, job: *mut c_void) {
        unsafe {
            orbit_bundle_set_install(job, self.predecessor().as_ptr());
            // Save failure is shown by /system stateHealthy.
            state_save_locked();
        }
        self.record(job);
        unsafe { orbit_state_wake_workers_locked() };
    }

    fn record(&mut self, job: *mut c_void) {
        let id = unsafe { CStr::from_ptr(orbit_bundle_job_view(job).id) }.to_owned();
        unsafe { packages_auto_install(id.as_ptr(), self.predecessor().as_ptr()) };
        self.last_job = id.clone();
        let item = &mut self.items[self.next];
        item.job_id = id;
        item.done(c"added", c"");
        self.next += 1;
    }

    fn finish(&mut self) {
        self.skip_remaining();
        self.state = if self.cancel || self.state == c"stopped" {
            c"stopped"
        } else {
            c"done"
        };
        self.active = false;
        self.page = None;
    }

    fn browser_request(&mut self) -> JsonDoc {
        let input = JsonDoc::object();
        let item = &mut self.items[self.next];
        input.set(c"action", c"start");
        input.set(c"releaseId", &item.release_id);
        input.set(c"storageId", &self.storage);
        if !self.client.is_empty() {
            input.set(c"returnTarget", c"native");
            input.flag(c"nativeDialog", true);
            input.set(c"clientId", &self.client);
        } else if self.return_to_orbit {
            input.flag(c"returnToOrbit", true);
        }
        item.state = c"page";
        self.state = c"page";
        input
    }

    fn next_item(&mut self) -> Step {
        let item = &mut self.items[self.next];
        let Some(release) = release_locked(&item.release_id) else {
            self.fail(MISSING);
            return Step::Continue;
        };
        item.state = c"adding";
        let mut error = [0; 256];
        let reuse = matching_jobs(release.id(), &self.storage).find_map(|(job, view)| {
            let status = unsafe { CStr::from_ptr(view.status) };
            let action = match status.to_bytes() {
                b"cancelled" if unsafe { job_resumable_cancel_locked(job) } => c"resume",
                b"cancelled" => return None,
                b"error" | b"paused" => c"retry",
                _ => c"",
            };
            Some((job, action))
        });
        if let Some((job, action)) = reuse {
            if action.is_empty()
                || unsafe {
                    job_action_locked(job, action.as_ptr(), false, error.as_mut_ptr(), error.len())
                } == 200
            {
                self.add(job);
            } else {
                self.fail(super::release::text(&error));
            }
            return Step::Continue;
        }
        let torbox = matches!(item.delivery, Delivery::TorBox)
            || matches!(item.delivery, Delivery::Auto)
                && unsafe { debrid_default_locked(&release) };
        let direct = torbox
            || unsafe { provider_supported(ptr::from_ref(&release).cast()) }
            || !release.pending()
                && !unsafe { provider_browser_supported(ptr::from_ref(&release).cast()) };
        if !direct {
            return Step::OpenPage(self.browser_request());
        }
        let mut job = ptr::null_mut();
        let delivery = item.delivery.arg();
        let code = unsafe {
            create_delivery_locked(
                release.id().as_ptr(),
                self.storage.as_ptr(),
                delivery,
                InitialInstall {
                    stream: None,
                    after: Some(self.predecessor()),
                },
                error.as_mut_ptr(),
                error.len(),
                &mut job,
            )
        };
        if code == 201 && !job.is_null() {
            self.record(job);
        } else {
            self.fail(super::release::text(&error));
        }
        Step::Continue
    }

    fn json(&self, reply: &JsonDoc) {
        reply.set(c"id", &self.id);
        reply.set(c"state", self.state);
        reply.set(c"message", &self.message);
        reply.flag(c"installInOrder", self.install_in_order);
        let list = unsafe { json::cJSON_AddArrayToObject(reply.0, c"items".as_ptr()) };
        for item in &self.items {
            let row = item.json();
            if unsafe { json::cJSON_AddItemToArray(list, row.0) } == 0 {
                break;
            }
            row.into_raw();
        }
    }
}

struct State {
    worker: Option<JoinHandle<()>>,
    stopping: bool,
    bundle: Option<Bundle>,
}

// Serialize native lifecycle entry points through worker shutdown and join.
static LIFECYCLE: Mutex<()> = Mutex::new(());
static STATE: Mutex<State> = Mutex::new(State {
    worker: None,
    stopping: false,
    bundle: None,
});

fn locked() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Step {
    Continue,
    Idle,
    OpenPage(JsonDoc),
    FollowPage,
    Exit,
}

fn next_step() -> Step {
    let _orbit = OrbitLock::acquire();
    let mut state = locked();
    if state.stopping || unsafe { orbit_queue_stopping() } {
        return Step::Exit;
    }
    let Some(bundle) = state.bundle.as_mut().filter(|bundle| bundle.active) else {
        return Step::Idle;
    };
    if bundle.page.is_some() {
        return Step::FollowPage;
    }
    if bundle.cancel || bundle.next == bundle.items.len() {
        bundle.finish();
        return Step::Continue;
    }
    bundle.next_item()
}

fn open_page(input: JsonDoc) {
    let mut error = [0; 256];
    let code = unsafe { browser_action(input.0, error.as_mut_ptr(), error.len()) };
    let status = JsonDoc(if code == 202 {
        unsafe { browser_status() }
    } else {
        ptr::null_mut()
    });
    let _orbit = OrbitLock::acquire();
    let mut state = locked();
    let Some(bundle) = state.bundle.as_mut() else {
        return;
    };
    if code == 202 && bundle.active {
        let id = unsafe { json::text(status.0, c"id") };
        if !id.is_empty() {
            bundle.page = Some(Page {
                id: id.to_owned(),
                cancel_sent: false,
            });
        }
    } else {
        bundle.state = c"running";
        bundle.fail(super::release::text(&error));
    }
}

fn follow_page() -> bool {
    // The browser acquires orbit.mutex itself.
    let reply = JsonDoc(unsafe { browser_status() });
    let phase = unsafe { json::text(reply.0, c"state") };
    let job_id = unsafe { json::text(reply.0, c"jobId") };
    let id = unsafe { json::text(reply.0, c"id") };
    let busy = unsafe { json::cJSON_IsTrue(field(reply.0, c"active")) } != 0;
    let _orbit = OrbitLock::acquire();
    let mut state = locked();
    let Some(bundle) = state.bundle.as_mut().filter(|bundle| bundle.active) else {
        return false;
    };
    let Some(page) = bundle.page.as_mut() else {
        return false;
    };
    let same = id == page.id.as_c_str();
    let job = if same && phase == c"queued" && !job_id.is_empty() {
        unsafe { job_find(job_id.as_ptr()) }
    } else {
        ptr::null_mut()
    };
    if !job.is_null() {
        bundle.page = None;
        bundle.state = c"running";
        bundle.add(job);
        return false;
    }
    if !same || (!busy && phase != c"queued") {
        bundle.page = None;
        bundle.state = c"running";
        let index = bundle.next;
        let reason = if same {
            unsafe { json::text(reply.0, c"message") }
        } else {
            c""
        };
        let message = if bundle.install_in_order {
            c"The page was closed, so the rest wasn't added."
        } else {
            reason
        };
        bundle.fail(message);
        if bundle.install_in_order && !reason.is_empty() {
            bundle.items[index].done(c"failed", reason);
        }
        return false;
    }
    if bundle.cancel && !page.cancel_sent {
        page.cancel_sent = true;
        let input = JsonDoc::object();
        input.set(c"action", c"cancel");
        input.set(c"id", &page.id);
        drop(state);
        drop(_orbit);
        let mut error = [0; 256];
        unsafe { browser_action(input.0, error.as_mut_ptr(), error.len()) };
    }
    true
}

fn worker() {
    loop {
        match next_step() {
            Step::Continue => {}
            Step::Idle => thread::park(),
            Step::OpenPage(input) => open_page(input),
            Step::FollowPage => {
                if follow_page() {
                    thread::park_timeout(PAGE_POLL);
                }
            }
            Step::Exit => return,
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn bundle_start() -> c_int {
    let _lifecycle = LIFECYCLE.lock().unwrap_or_else(PoisonError::into_inner);
    let _orbit = OrbitLock::acquire();
    let mut state = locked();
    if state.worker.is_some() {
        return 0;
    }
    state.stopping = false;
    match thread::Builder::new()
        .name("Orbit bundle".into())
        .stack_size(1024 * 1024)
        .spawn(worker)
    {
        Ok(thread) => {
            state.worker = Some(thread);
            0
        }
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn bundle_stop() {
    let _lifecycle = LIFECYCLE.lock().unwrap_or_else(PoisonError::into_inner);
    let thread = {
        let _orbit = OrbitLock::acquire();
        let mut state = locked();
        state.stopping = true;
        state.worker.take()
    };
    if let Some(thread) = thread {
        thread.thread().unpark();
        let _ = thread.join();
    }
}

unsafe fn field(input: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(input, key.as_ptr()) }
}

fn flag(field: *const Json) -> Option<bool> {
    if field.is_null() || unsafe { json::cJSON_IsFalse(field) } != 0 {
        Some(false)
    } else if unsafe { json::cJSON_IsTrue(field) } != 0 {
        Some(true)
    } else {
        None
    }
}

unsafe fn optional_string<'a>(field: *const Json) -> Option<&'a CStr> {
    if field.is_null() {
        return Some(c"");
    }
    let value = unsafe { json::cJSON_GetStringValue(field) };
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
}

type Error = (c_int, &'static CStr);

fn prepare(input: *const Json) -> Result<Bundle, Error> {
    let items = unsafe { field(input, c"items") };
    let count = unsafe { json::cJSON_GetArraySize(items) } as usize;
    let item_error = (400, c"Choose between 1 and 64 items.");
    if unsafe { json::cJSON_IsArray(items) } == 0 || !(1..=MAX_ITEMS).contains(&count) {
        return Err(item_error);
    }
    let install_in_order = flag(unsafe { field(input, c"installInOrder") }).ok_or(item_error)?;
    let return_to_orbit = flag(unsafe { field(input, c"returnToOrbit") }).ok_or(item_error)?;
    let client_field = unsafe { field(input, c"clientId") };
    let client = unsafe { optional_string(client_field) }
        .filter(|client| {
            client_field.is_null()
                || (!return_to_orbit
                    && (1..=64).contains(&client.to_bytes().len())
                    && client
                        .to_bytes()
                        .iter()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
        })
        .ok_or((400, c"Choose a supported native browser session."))?;
    let storage = unsafe { json::text(input, c"storageId") };
    let drive = NonNull::new(unsafe { orbit_bundle_drive_locked(storage.as_ptr()) }).map(Drive);
    let mut plan: Vec<Item> = Vec::with_capacity(count);
    // These borrowed keys never outlive the admission lock. next_item rechecks
    // live state (including resumable cancellations) before reusing a job.
    let reusable = (count > 1 && drive.is_some()).then(|| {
        storage_jobs(storage)
            .filter_map(|(_, view)| unsafe {
                let id = CStr::from_ptr(view.release_id);
                (!id.is_empty() && CStr::from_ptr(view.status) != c"cancelled").then_some(id)
            })
            .collect::<HashSet<_>>()
    });
    let mut seen = HashSet::with_capacity(if count > 1 { count } else { 0 });
    let mut required = 0_u64;
    for row in unsafe { json::children(items) } {
        let delivery_error = (400, c"Choose direct or torbox delivery.");
        if unsafe { json::cJSON_IsObject(row) } == 0 {
            return Err(delivery_error);
        }
        let id = unsafe { json::text(row, c"releaseId") };
        let delivery = unsafe { optional_string(field(row, c"delivery")) }
            .and_then(Delivery::parse)
            .ok_or(delivery_error)?;
        if count > 1 && !seen.insert(id) {
            return Err((400, c"Choose each item once."));
        }
        let release = release_locked(id)
            .filter(|release| release.id() != c"orbit-network-check")
            .ok_or((404, MISSING))?;
        if !unsafe { source_enabled_locked(ptr::from_ref(&release).cast()) } {
            return Err((409, c"This download option is no longer available."));
        }
        let reused = if let Some(index) = &reusable {
            index.contains(release.id())
        } else {
            drive.is_some()
                && matching_jobs(release.id(), storage)
                    .any(|(_, view)| (unsafe { CStr::from_ptr(view.status) }) != c"cancelled")
        };
        if !reused {
            required = required.saturating_add(unsafe { job_space_needed(&release) });
        }
        plan.push(Item::new(&release, delivery));
    }
    let drive = drive.ok_or((409, c"Selected storage is not connected or writable."))?;
    if !unsafe { job_space_fits_locked(drive.0.as_ptr(), required) } {
        return Err((409, c"Not enough space for everything on this drive."));
    }

    let mut id = [0; 33];
    unsafe { random_hex(id.as_mut_ptr(), 16) };
    Ok(Bundle {
        id: super::release::text(&id).to_owned(),
        state: c"running",
        message: CString::default(),
        storage: storage.to_owned(),
        client: client.to_owned(),
        install_in_order,
        return_to_orbit,
        page: None,
        last_job: CString::default(),
        items: plan,
        next: 0,
        active: true,
        cancel: false,
    })
}

fn apply(input: *const Json, state: &mut State) -> Result<(), Error> {
    match unsafe { json::text(input, c"action") }.to_bytes() {
        b"start" if state.stopping || unsafe { orbit_queue_stopping() } => {
            return Err((503, c"Orbit is stopping. Reconnect after restarting it."));
        }
        b"start" if state.worker.is_none() => {
            return Err((
                503,
                c"Download all isn't available right now. Restart Orbit, then try again.",
            ));
        }
        b"start" if state.bundle.as_ref().is_some_and(|bundle| bundle.active) => {
            return Err((409, c"Wait for the current Download all to finish."));
        }
        b"start" => state.bundle = Some(prepare(input)?),
        b"cancel" => {
            let id = unsafe { json::text(input, c"id") };
            let bundle = state
                .bundle
                .as_mut()
                .filter(|bundle| bundle.active && id == bundle.id.as_c_str())
                .ok_or((409, c"This Download all is no longer running."))?;
            bundle.cancel = true;
        }
        _ => return Err((400, c"Choose start or cancel.")),
    }
    if let Some(worker) = &state.worker {
        worker.thread().unpark();
    }
    Ok(())
}

#[unsafe(export_name = "bundle_action")]
pub(super) unsafe extern "C" fn action(
    input: *const Json,
    error: *mut c_char,
    capacity: usize,
) -> c_int {
    let _orbit = OrbitLock::acquire();
    match apply(input, &mut locked()) {
        Ok(()) => 202,
        Err((code, message)) => {
            unsafe { copy_text(error, capacity, message.to_bytes()) };
            code
        }
    }
}

#[unsafe(export_name = "bundle_status")]
pub(super) unsafe extern "C" fn status() -> *mut Json {
    let _orbit = OrbitLock::acquire();
    let state = locked();
    let reply = JsonDoc::object();
    if let Some(bundle) = &state.bundle {
        bundle.json(&reply);
    } else {
        reply.set(c"id", c"");
        reply.set(c"state", c"idle");
        reply.set(c"message", c"");
        reply.flag(c"installInOrder", false);
        unsafe { json::cJSON_AddArrayToObject(reply.0, c"items".as_ptr()) };
    }
    reply.into_raw()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(install_in_order: bool) -> Bundle {
        let item = |release_id: &CStr| Item {
            release_id: release_id.to_owned(),
            delivery: Delivery::Direct,
            kind: c"game",
            title: CString::default(),
            state: c"pending",
            job_id: CString::default(),
            message: CString::default(),
        };
        Bundle {
            id: CString::default(),
            state: c"running",
            message: CString::default(),
            storage: CString::default(),
            client: CString::default(),
            install_in_order,
            return_to_orbit: false,
            page: None,
            last_job: CString::default(),
            items: vec![item(c"first"), item(c"second")],
            next: 0,
            active: true,
            cancel: false,
        }
    }

    #[test]
    fn bundle_failure_stops_ordered_downloads_and_continues_unordered_ones() {
        // ordered failure stops and skips the remaining downloads
        {
            let mut bundle = bundle(true);
            bundle.fail(c"Unavailable");
            bundle.finish();
            assert_eq!(bundle.state, c"stopped");
            assert_eq!(bundle.message.as_c_str(), c"Unavailable");
            assert_eq!(bundle.items[0].state, c"failed");
            assert_eq!(bundle.items[1].state, c"skipped");
            assert!(!bundle.active);
        }
        // unordered failure keeps the next download pending
        {
            let mut bundle = bundle(false);
            bundle.fail(c"Unavailable");
            assert_eq!(bundle.state, c"running");
            assert_eq!(bundle.items[0].state, c"failed");
            assert_eq!(bundle.items[1].state, c"pending");
            assert_eq!(bundle.next, 1);
        }
    }
}
