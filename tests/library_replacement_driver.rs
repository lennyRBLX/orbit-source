use std::ffi::{CStr, CString, c_char, c_int};
use std::io;
use std::mem::{MaybeUninit, zeroed};
use std::os::fd::{AsRawFd, RawFd};
use std::ptr::{self, addr_of_mut};

use orbit_native_tests::{Json, copy, ffi::*, field, flag, item, run, state_directory, text};
use serde_json::{Value, json};

#[unsafe(no_mangle)]
static mut orbit: Orbit = unsafe { zeroed() };
static mut SAVED: MaybeUninit<Job> = MaybeUninit::zeroed();
static mut SELECTED: MaybeUninit<Release> = MaybeUninit::zeroed();
static mut ARCHIVED: MaybeUninit<Release> = MaybeUninit::zeroed();
static mut ARCHIVE_GAME: *mut cJSON = ptr::null_mut();
static mut PINNED: MaybeUninit<stat> = MaybeUninit::zeroed();
static mut REJECT: bool = false;
static mut REQUESTS: u32 = 0;
static mut WRITES: u32 = 0;
static mut CACHED: [c_char; 160] = [0; 160];
static mut RECEIPT: *mut cJSON = ptr::null_mut();

#[unsafe(no_mangle)]
unsafe extern "C" fn copy_text(out: *mut c_char, capacity: usize, input: *const c_char) {
    if capacity > 0 {
        unsafe {
            copy(
                std::slice::from_raw_parts_mut(out, capacity),
                CStr::from_ptr(input),
            )
        };
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn json_text(object: *const cJSON, key: *const c_char) -> *const c_char {
    unsafe { text(object, CStr::from_ptr(key)).as_ptr() }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn state_save_locked() -> c_int {
    unsafe {
        if REJECT {
            return -1;
        }
        ptr::copy_nonoverlapping(addr_of_mut!(orbit.jobs[0]), addr_of_mut!(SAVED).cast(), 1);
        WRITES += 1;
    }
    0
}
#[unsafe(no_mangle)]
extern "C" fn orbit_fixture_link_missing_locked(_: *const Release) -> bool {
    false
}
#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_fixture_library_filename_locked(
    _: *const Release,
    request: bool,
) -> *const c_char {
    unsafe { REQUESTS += u32::from(request) };
    addr_of_mut!(CACHED).cast()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_fixture_catalog_game_for_title_locked(
    title_id: *const c_char,
) -> *const cJSON {
    unsafe {
        if CStr::from_ptr(title_id) == text(ARCHIVE_GAME, c"title_id") {
            ARCHIVE_GAME
        } else {
            ptr::null()
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_fixture_catalog_detail_locked(
    detail: *mut cJSON,
    title: *const Release,
) -> bool {
    unsafe {
        if field(&(*title).game_id) != text(ARCHIVE_GAME, c"id") {
            return false;
        }
        let rows = cJSON_GetObjectItemCaseSensitive(detail, c"releases".as_ptr());
        let row = cJSON_Duplicate(ARCHIVE_GAME, 1);
        cJSON_AddItemToArray(rows, row) != 0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn release_find_into_locked(
    id: *const c_char,
    storage: *mut Release,
) -> *mut Release {
    unsafe {
        if ARCHIVE_GAME.is_null() || CStr::from_ptr(id) != text(ARCHIVE_GAME, c"id") {
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(addr_of_mut!(ARCHIVED).cast(), storage, 1);
        storage
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn job_find(id: *const c_char) -> *mut Job {
    let job = unsafe { addr_of_mut!(orbit.jobs[0]) };
    if unsafe { field(&(*job).id) == CStr::from_ptr(id) } {
        job
    } else {
        ptr::null_mut()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn packages_registered_source(_: *const c_char, path: *const c_char) -> bool {
    unsafe { *path != 0 && CStr::from_ptr(path) == text(RECEIPT, c"path") }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn packages_for_download(_: *const c_char) -> *mut cJSON {
    unsafe { cJSON_Duplicate(RECEIPT, 1) }
}
#[unsafe(no_mangle)]
extern "C" fn orbit_is_stopping() -> bool {
    false
}
#[unsafe(no_mangle)]
extern "C" fn storage_hold_left(_: c_int, _: u64) {}

fn release(input: *const cJSON) -> Release {
    let mut release: Release = unsafe { zeroed() };
    macro_rules! fill {
        ($($field:ident),*) => { $(
            copy(&mut release.$field, unsafe { text(input, CStr::from_bytes_with_nul(concat!(stringify!($field), "\0").as_bytes()).unwrap()) });
        )* };
    }
    fill!(
        id,
        title,
        title_id,
        platform,
        format,
        filename,
        remote_edition,
        remote_version,
        remote_label,
        remote_catalog_id,
        source
    );
    release
}

unsafe fn set_job(request: &Json, root: &CStr, parent: RawFd) -> bool {
    unsafe {
        let mut job: Job = zeroed();
        job.release = release(item(request, c"release"));
        let value = |name| text(request.as_ptr(), name);
        copy(&mut job.id, value(c"id"));
        copy(&mut job.status, value(c"status"));
        copy(&mut job.storage_id, c"desktop");
        copy(&mut job.root, root);
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        assert_eq!(libc::fstat(parent, stat.as_mut_ptr()), 0);
        let stat = stat.assume_init();
        job.device = stat.st_dev;
        job.inode = stat.st_ino;
        job.auto_install = flag(request, c"autoInstall");
        let plan = &mut job.replacement;
        copy(&mut plan.phase, value(c"phase"));
        copy(&mut plan.path, value(c"path"));
        copy(&mut plan.from, value(c"from"));
        copy(&mut plan.target, value(c"target"));
        copy(&mut plan.edition, value(c"edition"));
        plan.native = flag(request, c"native");
        let pinned = library_pin_parent(plan);
        orbit.jobs[0] = job;
        orbit.job_count = 1;
        pinned
    }
}

unsafe fn configure(request: &Json, root: &CStr) {
    unsafe {
        let catalog = item(request, c"catalog");
        if !catalog.is_null() {
            addr_of_mut!(SELECTED)
                .cast::<Release>()
                .write(release(catalog));
            orbit.releases = addr_of_mut!(SELECTED).cast();
            orbit.release_count = 1;
        }
        let archived = item(request, c"archivedRelease");
        if !archived.is_null() {
            cJSON_Delete(ARCHIVE_GAME);
            ARCHIVE_GAME = cJSON_Duplicate(archived, 1);
            addr_of_mut!(ARCHIVED)
                .cast::<Release>()
                .write(release(archived));
        }
        let filename = item(request, c"cachedFilename");
        if cJSON_IsString(filename) != 0 {
            copy(
                &mut *addr_of_mut!(CACHED),
                CStr::from_ptr(cJSON_GetStringValue(filename)),
            );
        }
        if !item(request, c"connected").is_null() {
            let connected = flag(request, c"connected");
            copy(
                &mut *addr_of_mut!(orbit.desktop_storage),
                if connected { root } else { c"" },
            );
        }
        if !item(request, c"rejectSave").is_null() {
            REJECT = flag(request, c"rejectSave");
        }
        let receipt = item(request, c"receipt");
        if !receipt.is_null() {
            cJSON_Delete(RECEIPT);
            RECEIPT = cJSON_Duplicate(receipt, 1);
        }
    }
}

fn request(request: &Json, parent: RawFd, root: &CStr) -> io::Result<Value> {
    // Native callbacks are invoked only by this fixture's main thread.
    unsafe {
        let value = |name| text(request.as_ptr(), name);
        let games = item(request, c"games");
        let mut error = [0; 256];
        match value(c"op").to_bytes() {
            b"match" => {
                let mut version = [0; 32];
                let release = release(item(request, c"release"));
                return Ok(
                    if library_build_version(
                        cJSON_GetArrayItem(games, 0),
                        &release,
                        version.as_mut_ptr(),
                    ) {
                        json!(field(&version).to_string_lossy())
                    } else {
                        Value::Null
                    },
                );
            }
            b"compare" => {
                return Ok(json!(orbit_archive::pspkg::compare_versions(
                    value(c"a").to_bytes(),
                    value(c"b").to_bytes()
                ) as c_int));
            }
            b"choices" => {
                library_version_choices(games, flag(request, c"requestMetadata"));
                return Json::owned(cJSON_DetachItemViaPointer(request.as_ptr(), games))?.value();
            }
            b"configure" => configure(request, root),
            b"set-job" => return Ok(json!(set_job(request, root, parent))),
            b"status" => copy(&mut orbit.jobs[0].status, value(c"status")),
            b"save" => return Ok(json!(state_save_locked())),
            b"reload" => {
                ptr::copy_nonoverlapping(addr_of_mut!(SAVED).cast(), addr_of_mut!(orbit.jobs[0]), 1)
            }
            b"cancel" => {
                return Ok(json!(library_cancel_replacement(
                    value(c"id").as_ptr(),
                    error.as_mut_ptr(),
                    error.len()
                )));
            }
            b"pin-source" => {
                return Ok(json!(libc::fstatat(
                    parent,
                    value(c"name").as_ptr(),
                    addr_of_mut!(PINNED).cast(),
                    libc::AT_SYMLINK_NOFOLLOW
                )));
            }
            b"source-shared" => {
                return Ok(json!(library_source_shared(
                    cJSON_GetArrayItem(games, 0),
                    games,
                    flag(request, c"uniqueTitle"),
                    addr_of_mut!(PINNED).cast()
                )));
            }
            b"remove" => {
                return Ok(json!(files_remove_game_at(
                    parent,
                    value(c"name").as_ptr(),
                    addr_of_mut!(PINNED).cast(),
                    error.as_mut_ptr(),
                    error.len()
                )));
            }
            b"reconcile" => library_reconcile_replacement(games),
            b"replacement" => {
                let replacement = library_replacement_snapshot();
                return if replacement.is_null() {
                    Ok(Value::Null)
                } else {
                    Json::owned(replacement)?.value()
                };
            }
            b"snapshot" => {}
            _ => return Err(io::Error::other("unknown library fixture command")),
        }
        let job = &*addr_of_mut!(orbit.jobs[0]);
        let (count, requests, writes) = (orbit.job_count, REQUESTS, WRITES);
        Ok(json!({
            "phase": field(&job.replacement.phase).to_string_lossy(),
            "status": field(&job.status).to_string_lossy(),
            "autoInstall": job.auto_install,
            "jobCount": count,
            "metadataRequests": requests,
            "writes": writes,
        }))
    }
}

fn main() -> io::Result<()> {
    let home = state_directory()?;
    let root = std::env::args_os()
        .nth(1)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let root = CString::new(root.as_encoded_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    unsafe {
        orbit.desktop = true;
        copy(&mut *addr_of_mut!(orbit.desktop_storage), &root);
    }
    // Bindgen uses the host headers to preserve the C aggregate layout. The
    // platform initializes pthread fields in place before native calls.
    unsafe {
        assert_eq!(
            libc::pthread_mutex_init(addr_of_mut!(orbit.mutex).cast(), ptr::null()),
            0
        );
        assert_eq!(
            libc::pthread_cond_init(addr_of_mut!(orbit.changed).cast(), ptr::null()),
            0
        );
    }
    let result = run(false, |input| request(input, home.as_raw_fd(), &root));
    unsafe {
        cJSON_Delete(RECEIPT);
        cJSON_Delete(ARCHIVE_GAME);
    }
    result
}
