use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use sha2::{Digest, Sha256};

use super::{
    catalog::{release_context_json, release_context_parse},
    http_pairing,
    http_response::Request,
    json::{self, Json, integer},
    receive_disk::{
        FileIdentity as Identity, hex_digest, orbit_receive_check_bytes,
        orbit_receive_checked_bytes,
    },
    receive_journal::{Journal, MAX_BYTES, save},
    receive_worker::{self, MAX_CHUNK_BYTES, NativeLock, WINDOW},
    release::Release,
    state_lock::OrbitLock,
    text::lower_hex,
};

#[path = "receive_actions.rs"]
pub(super) mod actions;

#[path = "receive_io.rs"]
pub(super) mod io;

#[repr(C)]
struct Pin {
    storage: *const c_char,
    root: *const c_char,
    content: *const Release,
    device: u64,
    inode: u64,
}

#[repr(C)]
struct FileView {
    pin: Pin,
    id: *const c_char,
    owner: *const c_char,
    state: *const c_char,
    error: *const c_char,
    hash: *const c_char,
    folder: *const c_char,
    filename: *const c_char,
    offset: i64,
    size: i64,
    identity: Identity,
    active: bool,
    partials_retained: bool,
    recovery_proof: bool,
}

#[repr(C)]
struct BundleView {
    pin: Pin,
    id: *const c_char,
    owner: *const c_char,
    state: *const c_char,
    name: *const c_char,
    last: *const c_char,
    files: i64,
    bytes: i64,
    total: i64,
    identity: Identity,
    open: bool,
}

unsafe extern "C" {
    fn orbit_receive_file_view(work: *const c_void, output: *mut FileView);
    fn orbit_receive_bundle_view_locked(output: *mut BundleView);
    fn orbit_receive_install_file(view: *const FileView);
    fn orbit_receive_install_bundle(view: *const BundleView);
    fn orbit_receive_change_owners_locked(owner: *const c_char, file: bool, bundle: bool);
    fn orbit_receive_record_bundle_file_locked(id: *const c_char, size: i64);
    fn orbit_receive_publish_work_locked(work: *const c_void);
    fn orbit_receive_file_finished_locked();
    fn orbit_receive_update_file_locked(state: *const c_char, hash: *const c_char);
    fn orbit_receive_work_fail(work: *mut c_void, message: *const c_char);
    fn orbit_receive_set_reservation_locked(
        active: bool,
        device: u64,
        bytes: u64,
        path: *const c_char,
        wake: bool,
    );
    fn orbit_state_dir() -> c_int;
    fn orbit_backend_test_mode() -> bool;
    fn random_hex(output: *mut c_char, bytes: usize);
    fn CRYPTO_memcmp(left: *const c_void, right: *const c_void, length: usize) -> c_int;
}

struct Activity {
    seen: Option<Instant>,
    nonce: [u8; 65],
}

static OWNER: Mutex<Activity> = Mutex::new(Activity {
    seen: None,
    nonce: [0; 65],
});

#[unsafe(no_mangle)]
extern "C" fn orbit_receive_touch() {
    let mut activity = OWNER.lock().unwrap_or_else(PoisonError::into_inner);
    activity.seen = Some(Instant::now());
    activity.nonce[0] = 0;
}

fn idle_ms() -> u64 {
    OWNER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .seen
        .map_or(u64::MAX, |seen| {
            seen.elapsed().as_millis().min(u64::MAX as u128) as u64
        })
}

fn recovery_wait() -> u32 {
    let wait =
        receive_worker::test_ms("ORBIT_TEST_RECEIVE_RECOVERY_IDLE_MS", 120_000).unwrap_or(120_000);
    wait.saturating_sub(idle_ms()).div_ceil(1000) as u32
}

fn recovery_ticket(owner: &CStr) -> [u8; 65] {
    let mut activity = OWNER.lock().unwrap_or_else(PoisonError::into_inner);
    if activity.nonce[0] == 0 {
        unsafe { random_hex(activity.nonce.as_mut_ptr().cast(), 32) };
    }
    let mut digest = Sha256::new();
    digest.update(&activity.nonce[..64]);
    digest.update(b":");
    digest.update(owner.to_bytes());
    hex_digest(digest.finalize().into())
}

fn ticket_matches(owner: &CStr, ticket: &CStr) -> bool {
    if !lower_hex(ticket.to_bytes(), 64) {
        return false;
    }
    let expected = recovery_ticket(owner);
    unsafe { CRYPTO_memcmp(ticket.as_ptr().cast(), expected.as_ptr().cast(), 64) == 0 }
}

#[derive(Clone, Copy)]
struct Object(*mut Json);

impl Object {
    fn new() -> Self {
        Self(unsafe { json::cJSON_CreateObject() })
    }

    fn text(self, key: &CStr, value: &CStr) {
        unsafe { json::add_text(self.0, key, value) };
    }

    fn texts(self, fields: &[(&CStr, *const c_char)]) {
        for &(key, field) in fields {
            self.text(key, cstr(field));
        }
    }

    fn numbers(self, fields: &[(&CStr, f64)]) {
        for &(key, number) in fields {
            unsafe { json::cJSON_AddNumberToObject(self.0, key.as_ptr(), number) };
        }
    }

    fn bools(self, fields: &[(&CStr, bool)]) {
        for &(key, value) in fields {
            unsafe { json::cJSON_AddBoolToObject(self.0, key.as_ptr(), c_int::from(value)) };
        }
    }

    fn identities(self, fields: &[(&CStr, u64)]) {
        for &(key, number) in fields {
            let number = CString::new(number.to_string()).expect("numeric receiver identity");
            self.text(key, &number);
        }
    }

    fn item(self, key: &CStr, item: *mut Json) {
        if !item.is_null()
            && unsafe { json::cJSON_AddItemToObject(self.0, key.as_ptr(), item) } == 0
        {
            unsafe { json::cJSON_Delete(item) };
        }
    }
}

// A live view is used with the receiver mutex held, or references the disk worker's private copy.
fn cstr<'a>(field: *const c_char) -> &'a CStr {
    unsafe { CStr::from_ptr(field) }
}

impl FileView {
    fn from_native(work: *const c_void) -> Self {
        let mut view = MaybeUninit::uninit();
        unsafe {
            orbit_receive_file_view(work, view.as_mut_ptr());
            view.assume_init()
        }
    }

    fn save(&self) -> c_int {
        save(
            unsafe { orbit_state_dir() },
            Journal::File,
            self.json(true).0,
        )
    }

    fn in_bundle(&self, bundle: &BundleView) -> bool {
        let id = cstr(bundle.id).to_bytes();
        !id.is_empty()
            && cstr(self.folder)
                .to_bytes()
                .strip_prefix(b".orbit-bundle-")
                .and_then(|part| part.strip_prefix(id))
                .is_some_and(|tail| tail.is_empty() || tail.starts_with(b"/"))
    }

    fn abandon(&mut self) -> bool {
        self.state = c"cancelled".as_ptr();
        self.error = c"".as_ptr();
        self.partials_retained = true;
        self.recovery_proof = false;
        if self.save() != 0 {
            return false;
        }
        unsafe { orbit_receive_install_file(self) };
        receive_worker::set_accepted(self.offset);
        true
    }

    fn json(&self, disk: bool) -> Object {
        let doc = Object::new();
        doc.numbers(&[
            (c"protocol", 1.0),
            (c"chunkBytes", MAX_CHUNK_BYTES as f64),
            (c"size", self.size as f64),
            (c"offset", self.offset as f64),
        ]);
        doc.texts(&[
            (c"id", self.id),
            (c"error", self.error),
            (c"filename", self.filename),
            (c"storageId", self.pin.storage),
        ]);
        doc.text(
            c"state",
            if cstr(self.id).is_empty() {
                c"idle"
            } else {
                cstr(self.state)
            },
        );
        doc.bools(&[
            (c"partialsRetained", self.partials_retained),
            (c"recoveryProofRequired", self.recovery_proof),
        ]);
        doc.item(c"content", unsafe {
            release_context_json(self.pin.content)
        });
        if disk {
            doc.texts(&[
                (c"owner", self.owner),
                (c"folder", self.folder),
                (c"root", self.pin.root),
                (c"sha256", self.hash),
            ]);
            doc.identities(&[
                (c"device", self.pin.device),
                (c"inode", self.pin.inode),
                (c"fileDevice", self.identity.device),
                (c"fileInode", self.identity.inode),
            ]);
        }
        doc
    }
}

impl BundleView {
    fn from_native() -> Self {
        let mut view = MaybeUninit::uninit();
        unsafe {
            orbit_receive_bundle_view_locked(view.as_mut_ptr());
            view.assume_init()
        }
    }

    fn save(&self) -> c_int {
        save(
            unsafe { orbit_state_dir() },
            Journal::Bundle,
            self.json(false, true).0,
        )
    }

    fn abandon(&mut self) -> bool {
        self.state = c"abandoned".as_ptr();
        if self.save() != 0 {
            return false;
        }
        unsafe { orbit_receive_install_bundle(self) };
        true
    }

    fn json(&self, detailed: bool, disk: bool) -> Object {
        let doc = Object::new();
        doc.texts(&[
            (c"id", self.id),
            (c"state", self.state),
            (c"name", self.name),
        ]);
        doc.numbers(&[(c"files", self.files as f64), (c"bytes", self.bytes as f64)]);
        if detailed || disk {
            doc.texts(&[(c"storageId", self.pin.storage)]);
            doc.numbers(&[(
                if disk { c"total" } else { c"totalBytes" },
                self.total as f64,
            )]);
        }
        if disk {
            doc.texts(&[
                (c"owner", self.owner),
                (c"last", self.last),
                (c"root", self.pin.root),
            ]);
            doc.item(c"content", unsafe {
                release_context_json(self.pin.content)
            });
            doc.identities(&[
                (c"device", self.pin.device),
                (c"inode", self.pin.inode),
                (c"folderDevice", self.identity.device),
                (c"folderInode", self.identity.inode),
            ]);
        }
        doc
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_receive_save_file(work: *const c_void) -> c_int {
    let view = FileView::from_native(work);
    save(
        unsafe { orbit_state_dir() },
        Journal::File,
        view.json(true).0,
    )
}

#[unsafe(no_mangle)]
extern "C" fn orbit_receive_save_bundle_locked() -> c_int {
    let view = BundleView::from_native();
    save(
        unsafe { orbit_state_dir() },
        Journal::Bundle,
        view.json(false, true).0,
    )
}

pub(super) fn reservation_path(root: &CStr, folder: &CStr, name: &CStr) -> CString {
    let slash = if folder.is_empty() { &[][..] } else { b"/" };
    CString::new(
        [
            root.to_bytes(),
            b"/homebrew/",
            folder.to_bytes(),
            slash,
            name.to_bytes(),
        ]
        .concat(),
    )
    .expect("receiver reservation from C strings")
}

fn reserve_file_locked(file: &FileView, bundle: &BundleView, wake: bool) {
    if bundle.open {
        let writing = if file.active && file.in_bundle(bundle) {
            file.offset
        } else {
            0
        };
        let left = bundle.total - bundle.bytes - writing;
        let path = reservation_path(cstr(bundle.pin.root), c"", cstr(bundle.name));
        unsafe {
            orbit_receive_set_reservation_locked(
                true,
                bundle.pin.device,
                left.max(0) as u64,
                path.as_ptr(),
                wake,
            )
        };
    } else if file.active {
        let left = file.size - file.offset;
        let path = reservation_path(cstr(file.pin.root), cstr(file.folder), cstr(file.filename));
        unsafe {
            orbit_receive_set_reservation_locked(
                true,
                file.pin.device,
                left.max(0) as u64,
                path.as_ptr(),
                wake,
            )
        };
    } else {
        unsafe { orbit_receive_set_reservation_locked(false, 0, 0, c"".as_ptr(), wake) };
    }
}

fn publish_reservation() {
    let file = FileView::from_native(ptr::null());
    let bundle = BundleView::from_native();
    let _queue = OrbitLock::acquire();
    reserve_file_locked(&file, &bundle, true);
}

const SAVE_FOLDER_PROGRESS: &CStr = /* i18n */
    c"Could not save folder progress. Stop and check console storage.";

pub(super) unsafe fn commit_work_locked(work: *const c_void, queued: bool) -> bool {
    unsafe { orbit_receive_publish_work_locked(work) };
    let file = FileView::from_native(ptr::null());
    let bundle = BundleView::from_native();
    let mut failed = cstr(file.state) == c"error";
    if cstr(file.state) == c"complete" {
        if cstr(file.folder).is_empty() {
            unsafe { orbit_receive_file_finished_locked() };
        } else if bundle.open && file.in_bundle(&bundle) && cstr(bundle.last) != cstr(file.id) {
            // A repeated finish must not count a staged file twice.
            unsafe { orbit_receive_record_bundle_file_locked(file.id, file.size) };
            if orbit_receive_save_bundle_locked() != 0 {
                unsafe { orbit_receive_work_fail(ptr::null_mut(), SAVE_FOLDER_PROGRESS.as_ptr()) };
                failed = true;
            }
        }
    }
    if queued && !failed {
        unsafe { orbit_receive_update_file_locked(c"writing".as_ptr(), ptr::null()) };
    }
    publish_reservation();
    failed
}

fn include_file(file: &FileView, bundle: &BundleView) -> bool {
    file.active || bundle.open && file.in_bundle(bundle)
}

fn save_handoff(owner: &CStr, file: &FileView, bundle: &BundleView) -> c_int {
    let include = include_file(file, bundle);
    let if_present = |present, field| if present { field } else { c"".as_ptr() };
    let doc = Object::new();
    doc.texts(&[
        (c"file", if_present(include, file.id)),
        (c"fileOwner", if_present(include, file.owner)),
        (c"bundle", if_present(bundle.open, bundle.id)),
        (c"bundleOwner", if_present(bundle.open, bundle.owner)),
        (c"owner", owner.as_ptr()),
    ]);
    save(unsafe { orbit_state_dir() }, Journal::Handoff, doc.0)
}

fn review(file: &FileView, bundle: &BundleView) -> *mut Json {
    let doc = if include_file(file, bundle) {
        let doc = file.json(false);
        doc.texts(&[(c"directory", file.folder)]);
        doc
    } else {
        Object::new()
    };
    if bundle.open {
        doc.item(c"bundle", bundle.json(true, false).0);
    }
    doc.0
}

pub(super) fn status(owner: &CStr) -> *mut Json {
    let _lock = NativeLock::acquire();
    let pipeline = receive_worker::view();
    let file = FileView::from_native(ptr::null());
    let bundle = BundleView::from_native();
    let own_file = cstr(file.owner) == owner;
    let own_bundle = cstr(bundle.owner) == owner;
    let has_file = !cstr(file.id).is_empty();
    if (file.active && own_file) || (bundle.open && own_bundle) {
        orbit_receive_touch();
    }
    let doc = if has_file && !own_file {
        let doc = Object::new();
        let state = if file.active || pipeline.working {
            c"other-client"
        } else {
            c"idle"
        };
        doc.text(c"state", state);
        doc
    } else {
        file.json(false)
    };
    if !has_file || own_file || (!file.active && !pipeline.working) {
        doc.numbers(&[
            (c"pipelineChunks", WINDOW as f64),
            (
                c"acceptedOffset",
                if own_file {
                    pipeline.accepted as f64
                } else {
                    0.0
                },
            ),
            (c"bufferedChunks", pipeline.buffered as f64),
            (c"partialVerification", 1.0),
            (c"stopTransfer", 1.0),
            (c"folders", 1.0),
            (c"checkProgress", 1.0),
        ]);
    }
    let checking = orbit_receive_check_bytes();
    if checking > 0 && has_file && own_file && pipeline.working {
        doc.numbers(&[
            (c"checkedBytes", orbit_receive_checked_bytes() as f64),
            (c"checkBytes", checking as f64),
        ]);
    }
    if has_file && own_file {
        receive_worker::add_stats(doc.0, cstr(file.id));
    }
    if !cstr(bundle.id).is_empty() && own_bundle {
        doc.item(c"bundle", bundle.json(false, false).0);
    } else if bundle.open {
        doc.text(c"bundleState", c"other-client");
    }
    if (file.active && !own_file) || (bundle.open && !own_bundle) {
        let wait = recovery_wait();
        let permitted = pipeline.started
            && !pipeline.stopping
            && !pipeline.working
            && pipeline.buffered == 0
            && wait == 0;
        doc.numbers(&[
            (c"pairingRecovery", 1.0),
            (c"recoveryWaitSeconds", f64::from(wait)),
        ]);
        doc.bools(&[(c"canRecoverPairing", permitted)]);
        if permitted {
            let ticket = recovery_ticket(owner);
            doc.text(
                c"recoveryTicket",
                CStr::from_bytes_with_nul(&ticket).expect("hex ticket"),
            );
        }
    }
    if unsafe { orbit_backend_test_mode() } {
        doc.numbers(&[
            (
                c"checkpointCount",
                f64::from(receive_worker::checkpoint_count()),
            ),
            (c"prefixHashReads", f64::from(io::prefix_reads())),
        ]);
    }
    doc.bools(&[(c"available", pipeline.started)]);
    doc.0
}

fn release(doc: &Request) -> Result<Release, ()> {
    let mut release = Release::empty();
    (unsafe { release_context_parse(doc.field(c"content"), &mut release) } == 0)
        .then_some(release)
        .ok_or(())
}

fn count(doc: &Request, key: &CStr) -> Result<i64, ()> {
    integer(doc.field(key), 0, MAX_BYTES).ok_or(())
}

fn identifier(doc: &Request, key: &CStr) -> u64 {
    unsafe { libc::strtoull(doc.text(key).as_ptr(), ptr::null_mut(), 10) as u64 }
}

impl Pin {
    fn saved(doc: &Request, content: &Release) -> Self {
        Self {
            storage: doc.text(c"storageId").as_ptr(),
            root: doc.text(c"root").as_ptr(),
            content,
            device: identifier(doc, c"device"),
            inode: identifier(doc, c"inode"),
        }
    }
}

impl FileView {
    fn saved(doc: &Request, content: &Release) -> Result<Self, ()> {
        let field = |key| doc.text(key).as_ptr();
        let phase = match doc.text(c"state").to_bytes() {
            b"complete" => c"complete",
            b"cancelled" => c"cancelled",
            _ => c"ready",
        };
        let flag = |key| unsafe { json::cJSON_IsTrue(doc.field(key)) != 0 };
        Ok(Self {
            pin: Pin::saved(doc, content),
            id: field(c"id"),
            owner: field(c"owner"),
            state: phase.as_ptr(),
            error: c"".as_ptr(),
            hash: field(c"sha256"),
            folder: field(c"folder"),
            filename: field(c"filename"),
            offset: count(doc, c"offset")?,
            size: count(doc, c"size")?,
            identity: Identity {
                device: identifier(doc, c"fileDevice"),
                inode: identifier(doc, c"fileInode"),
            },
            active: phase == c"ready",
            partials_retained: flag(c"partialsRetained"),
            recovery_proof: flag(c"recoveryProofRequired"),
        })
    }
}

impl BundleView {
    fn saved(doc: &Request, content: &Release) -> Result<Self, ()> {
        let field = |key| doc.text(key).as_ptr();
        Ok(Self {
            pin: Pin::saved(doc, content),
            id: field(c"id"),
            owner: field(c"owner"),
            state: field(c"state"),
            name: field(c"name"),
            last: field(c"last"),
            files: count(doc, c"files")?,
            bytes: count(doc, c"bytes")?,
            total: count(doc, c"total")?,
            identity: Identity {
                device: identifier(doc, c"folderDevice"),
                inode: identifier(doc, c"folderInode"),
            },
            open: doc.text(c"state") == c"open",
        })
    }
}

fn apply_handoff(doc: &Request, file: &FileView, bundle: &BundleView) {
    let matches = |id: &CStr, previous: &CStr, expected_id, expected_owner| {
        let saved = doc.text(id);
        !saved.is_empty()
            && saved == cstr(expected_id)
            && doc.text(previous) == cstr(expected_owner)
    };
    let file = matches(c"file", c"fileOwner", file.id, file.owner);
    let bundle = matches(c"bundle", c"bundleOwner", bundle.id, bundle.owner);
    unsafe { orbit_receive_change_owners_locked(doc.text(c"owner").as_ptr(), file, bundle) };
}

fn restore() -> Result<(), ()> {
    let _lock = NativeLock::acquire();
    let dir = unsafe { orbit_state_dir() };
    if let Some(doc) = Journal::File.load(dir).map_err(|_| ())? {
        let release = release(&doc)?;
        unsafe { orbit_receive_install_file(&FileView::saved(&doc, &release)?) };
    }
    if let Some(doc) = Journal::Bundle.load(dir).map_err(|_| ())? {
        let release = release(&doc)?;
        unsafe { orbit_receive_install_bundle(&BundleView::saved(&doc, &release)?) };
    }
    let mut file = FileView::from_native(ptr::null());
    let mut bundle = BundleView::from_native();
    if let Some(doc) = Journal::Handoff.load(dir).map_err(|_| ())? {
        apply_handoff(&doc, &file, &bundle);
        file = FileView::from_native(ptr::null());
        bundle = BundleView::from_native();
    }
    // If power failed between the file checkpoint and bundle journal, count the
    // already-published file before another sender can advance the bundle.
    if bundle.open
        && cstr(file.state) == c"complete"
        && cstr(file.owner) == cstr(bundle.owner)
        && cstr(file.id) != cstr(bundle.last)
        && file.in_bundle(&bundle)
    {
        if file.size > bundle.total - bundle.bytes {
            return Err(());
        }
        unsafe { orbit_receive_record_bundle_file_locked(file.id, file.size) };
        if orbit_receive_save_bundle_locked() != 0 {
            return Err(());
        }
    }
    receive_worker::set_accepted(file.offset);
    orbit_receive_touch();
    publish_reservation();
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn receive_start() -> c_int {
    if restore().is_err() {
        return -1;
    }
    receive_worker::orbit_receive_start_worker()
}

pub(super) fn try_abandon(idle_limit: u64) {
    let pipeline = receive_worker::view();
    if pipeline.working || pipeline.buffered != 0 || pipeline.stopping {
        return;
    }
    let mut file = FileView::from_native(ptr::null());
    if file.active
        && cstr(file.state) == c"error"
        && file.offset == 0
        && !BundleView::from_native().open
        && idle_ms() >= idle_limit
        && file.abandon()
    {
        publish_reservation();
    }
}

type RecoveryError = (c_int, &'static CStr);

const UNAVAILABLE: &CStr = /* i18n */ c"Receiver unavailable.";
const CONFIRM: &CStr = /* i18n */ c"Confirm stopping the old transfer and keeping its files.";
const TRY_AGAIN: &CStr = /* i18n */ c"The PS5 transfer changed or its sender is still active. Close the app that started it, wait two minutes, then review again.";
const TOO_MANY: &CStr = /* i18n */ c"Too many attempts. Wait one minute.";
const NEED_CODE: &CStr = /* i18n */ c"Enter the six-digit code currently shown on your PS5.";
const UNKNOWN_ACTION: &CStr = /* i18n */ c"Unknown recovery action.";
const REVIEW_AGAIN: &CStr = /* i18n */ c"The PS5 transfer changed. Review it again.";
const SAVE_FILE: &CStr = /* i18n */
    c"Could not save transfer recovery. Your files were kept. Review the PS5 transfer again.";
const SAVE_BUNDLE: &CStr = /* i18n */
    c"Could not save folder recovery. Your files were kept. Review the PS5 transfer again.";

fn claim(
    request: &Request,
    owner: &CStr,
    file: &FileView,
    bundle: &BundleView,
) -> Result<(), RecoveryError> {
    let include = include_file(file, bundle);
    let file_id = if include { cstr(file.id) } else { c"" };
    let bundle_id = if bundle.open { cstr(bundle.id) } else { c"" };
    if request.text(c"id") != file_id || request.text(c"bundle") != bundle_id {
        return Err((409, REVIEW_AGAIN));
    }
    // The handoff is installed only after both original journals are durable.
    if (!cstr(file.id).is_empty() && file.save() != 0)
        || (!cstr(bundle.id).is_empty() && bundle.save() != 0)
        || save_handoff(owner, file, bundle) != 0
    {
        return Err((503, SAVE_FILE));
    }
    unsafe { orbit_receive_change_owners_locked(owner.as_ptr(), include, bundle.open) };
    Ok(())
}

fn stop(file: &mut FileView, bundle: &mut BundleView) -> Result<(), RecoveryError> {
    if file.active && !file.abandon() {
        return Err((503, SAVE_FILE));
    }
    if bundle.open && !bundle.abandon() {
        return Err((503, SAVE_BUNDLE));
    }
    Ok(())
}

pub(super) fn recover(request: &Request, owner: &CStr) -> Result<Option<*mut Json>, RecoveryError> {
    let _lock = NativeLock::acquire();
    let pipeline = receive_worker::view();
    if !pipeline.started || pipeline.stopping {
        return Err((503, UNAVAILABLE));
    }
    if unsafe { json::cJSON_IsTrue(request.field(c"confirmed")) } == 0 {
        return Err((400, CONFIRM));
    }
    let mut file = FileView::from_native(ptr::null());
    let mut bundle = BundleView::from_native();
    let foreign =
        (file.active && cstr(file.owner) != owner) || (bundle.open && cstr(bundle.owner) != owner);
    if !foreign
        || pipeline.working
        || pipeline.buffered != 0
        || recovery_wait() != 0
        || !ticket_matches(owner, request.text(c"ticket"))
    {
        return Err((409, TRY_AGAIN));
    }
    // Pairing and recovery consume the same console-code attempt budget.
    http_pairing::confirm_code(request.text(c"code"))
        .map_err(|status| (status, if status == 429 { TOO_MANY } else { NEED_CODE }))?;
    let action = request.text(c"action");
    if action == c"inspect" {
        return Ok(Some(review(&file, &bundle)));
    }
    let result = match action.to_bytes() {
        b"claim" => claim(request, owner, &file, &bundle),
        b"" | b"stop" => stop(&mut file, &mut bundle),
        _ => Err((400, UNKNOWN_ACTION)),
    };
    orbit_receive_touch();
    if action != c"claim" {
        publish_reservation();
    }
    result.map(|()| None)
}
