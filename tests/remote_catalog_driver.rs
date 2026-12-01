use std::ffi::{CStr, c_char, c_void};
use std::io;
use std::mem::{MaybeUninit, zeroed};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::ptr::{self, addr_of_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use orbit_native_tests::{Json, copy, ffi::*, field, flag, item, run, state_directory, text};
use serde_json::{Value, json};

// The fixture exercises the real catalogue, URL policies and queue store.
// Browser, install and debrid services are covered through separate fixtures.
#[unsafe(no_mangle)]
extern "C" fn orbit_is_stopping() -> bool {
    stop().load(Ordering::SeqCst)
}
#[unsafe(no_mangle)]
extern "C" fn library_icon_url(_: *const c_char, _: *mut c_char, _: usize) -> bool {
    false
}
#[unsafe(no_mangle)]
extern "C" fn packages_for_download(_: *const c_char) -> *mut cJSON {
    ptr::null_mut()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn job_active(job: *const Job) -> bool {
    unsafe { field(&(*job).status) == c"downloading" }
}
#[unsafe(no_mangle)]
extern "C" fn debrid_size_allowed(size: i64) -> bool {
    size <= 0 || size >= 500_000_000
}
#[unsafe(no_mangle)]
extern "C" fn debrid_link_covered_locked(_: *const Release) -> bool {
    false
}
#[unsafe(no_mangle)]
extern "C" fn debrid_cache_revision_locked(_: *const Release) -> u32 {
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_web_metadata(
    _: *const Release,
    _: u32,
    _: bool,
    size: *mut i64,
    retry_at: *mut libc::time_t,
) -> bool {
    unsafe {
        *size = 0;
        if !retry_at.is_null() {
            *retry_at = 0;
        }
    }
    false
}

unsafe extern "C" {
    fn curl_easy_init() -> *mut c_void;
    fn curl_easy_cleanup(handle: *mut c_void);
}

fn stop() -> &'static AtomicBool {
    // Orbit's C11 atomic_bool and Rust AtomicBool both have one-byte layout.
    unsafe { &*addr_of_mut!(orbit.stop).cast::<AtomicBool>() }
}

struct StateLock;
impl StateLock {
    fn acquire() -> Self {
        assert_eq!(
            unsafe { libc::pthread_mutex_lock(addr_of_mut!(orbit.mutex).cast()) },
            0
        );
        Self
    }
}
impl Drop for StateLock {
    fn drop(&mut self) {
        unsafe { libc::pthread_mutex_unlock(addr_of_mut!(orbit.mutex).cast()) };
    }
}

unsafe fn native_value(value: *mut cJSON) -> io::Result<Value> {
    unsafe { Json::owned(value)?.value() }
}

unsafe fn release_by_id(id: &CStr, saved: &mut MaybeUninit<Release>) -> *mut Release {
    unsafe { release_find_into_locked(id.as_ptr(), saved.as_mut_ptr()) }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid native catalogue request",
    )
}

fn string(value: *const c_char) -> String {
    if value.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned()
    }
}

fn art(request: &Json) -> Value {
    let value = |key| unsafe { text(request.as_ptr(), key) };
    let mut data = ptr::null_mut();
    let mut size = 0;
    let mut mime = [0; 32];
    let kind = value(c"kind").as_ptr();
    let id = value(c"request").as_ptr();
    let game = value(c"gameId");
    let code = unsafe {
        if game.is_empty() {
            art_get_urls(
                value(c"url").as_ptr(),
                value(c"fallback").as_ptr(),
                kind,
                id,
                &mut data,
                &mut size,
                mime.as_mut_ptr(),
                mime.len(),
            )
        } else {
            art_get(
                game.as_ptr(),
                kind,
                flag(request, c"catalogueOnly"),
                id,
                &mut data,
                &mut size,
                mime.as_mut_ptr(),
                mime.len(),
            )
        }
    };
    let result = if flag(request, c"inspect") {
        let mut result = json!({"code": code});
        if !data.is_null() && size != 0 {
            result["mime"] = json!(field(&mime).to_string_lossy());
            result["lastByte"] = json!(unsafe { *data.add(size - 1) });
        }
        result
    } else {
        json!(code)
    };
    unsafe { art_response_free(data.cast()) };
    result
}

unsafe fn parse_feed(request: &Json) -> io::Result<Value> {
    unsafe {
        let feed = cJSON_PrintUnformatted(item(request, c"feed"));
        let mut releases = ptr::null_mut();
        let mut count = 0;
        let mut skipped = 0;
        let code = if feed.is_null() {
            -1
        } else {
            remote_catalog_parse(
                feed,
                CStr::from_ptr(feed).count_bytes(),
                text(request.as_ptr(), c"source").as_ptr(),
                &mut releases,
                &mut count,
                &mut skipped,
            )
        };
        let rows: io::Result<Vec<_>> = if code == 0 {
            (0..count)
                .map(|index| native_value(release_json(releases.add(index))))
                .collect()
        } else {
            Ok(Vec::new())
        };
        libc::free(releases.cast());
        cJSON_free(feed.cast());
        Ok(json!({"code": code, "skipped": skipped, "releases": rows?}))
    }
}

unsafe fn map(request: &Json, resolve: bool) -> io::Result<Value> {
    unsafe {
        let source = if flag(request, c"padrino") {
            PADRINO_SOURCE.as_ptr().cast()
        } else {
            c"evox-coreos".as_ptr()
        };
        let mut release = MaybeUninit::<Release>::zeroed();
        let code = pegasus_entry_to_release(item(request, c"entry"), source, release.as_mut_ptr());
        if code != 0 {
            return Ok(json!(code));
        }
        let release = release.as_mut_ptr();
        let pending = remote_page_pending(release);
        if resolve {
            if !pending {
                return Ok(Value::Null);
            }
            let mut locator = MaybeUninit::<Release>::zeroed();
            let mut error = [0; 256];
            let code = remote_download_resolve(
                release,
                locator.as_mut_ptr(),
                ptr::null_mut(),
                error.as_mut_ptr(),
                error.len(),
            );
            if code != 0 {
                return Ok(json!(code));
            }
        }
        let snapshot = Json::owned(release_json(release))?;
        if !remote_page_pending(release) {
            let mut saved = MaybeUninit::<Release>::zeroed();
            let agrees = remote_release_parse(snapshot.as_ptr(), saved.as_mut_ptr()) == 0
                && libc::memcmp(
                    release.cast(),
                    saved.as_ptr().cast(),
                    std::mem::size_of::<Release>(),
                ) == 0;
            cJSON_AddBoolToObject(
                snapshot.as_ptr(),
                c"fixtureRoundTrip".as_ptr(),
                agrees.into(),
            );
        }
        snapshot.value()
    }
}

fn request(request: &Json) -> io::Result<Value> {
    // All calls use the same ABI generated from the native headers. Operations
    // that inspect or update the queue keep its production mutex held.
    unsafe {
        let value = |key| text(request.as_ptr(), key);
        let op = value(c"op");
        match op.to_bytes() {
            b"catalog-status" => native_value(catalog_status()),
            b"catalog-refresh" => {
                let mut error = [0; 256];
                Ok(json!(catalog_refresh(error.as_mut_ptr(), error.len())))
            }
            b"catalog-page" => {
                let _lock = StateLock::acquire();
                native_value(catalog_archive_page_locked(value(c"ids").as_ptr()))
            }
            b"catalog-detail" | b"catalog-choice" | b"title-options" => {
                let _lock = StateLock::acquire();
                let mut storage = MaybeUninit::zeroed();
                let found = release_by_id(value(c"id"), &mut storage);
                if op == c"catalog-choice" {
                    if found.is_null() {
                        return Ok(Value::Null);
                    }
                    let row = Json::owned(release_json(found))?;
                    let mut saved = MaybeUninit::zeroed();
                    let valid = remote_release_parse(row.as_ptr(), saved.as_mut_ptr()) == 0;
                    cJSON_AddBoolToObject(row.as_ptr(), c"fixtureParsed".as_ptr(), valid.into());
                    return row.value();
                }
                if found.is_null() {
                    return Err(invalid());
                }
                let selected = found.read();
                let result = if op == c"title-options" {
                    Json::owned(remote_title_options_locked(&selected))?
                } else {
                    let result = Json::owned(cJSON_CreateObject())?;
                    cJSON_AddArrayToObject(result.as_ptr(), c"releases".as_ptr());
                    cJSON_AddArrayToObject(result.as_ptr(), c"pspkg".as_ptr());
                    result
                };
                if !catalog_archive_detail_locked(result.as_ptr(), &selected) {
                    return Err(invalid());
                }
                result.value()
            }
            b"catalogue" | b"catalog-addons" => {
                let mut gzip = false;
                let body = catalog_view_get(op == c"catalog-addons", &mut gzip);
                if body.is_null() || gzip {
                    return Err(invalid());
                }
                let data = std::slice::from_raw_parts(
                    catalog_body_data(body).cast(),
                    catalog_body_size(body),
                );
                let decoded = serde_json::from_slice(data).map_err(io::Error::other);
                catalog_body_release(body.cast());
                decoded
            }
            b"art" => Ok(art(request)),
            b"version" => {
                let mut title = [0; 16];
                let mut version = [0; 32];
                let code = game_version_get(
                    value(c"gameId").as_ptr(),
                    value(c"platform").as_ptr(),
                    value(c"releaseId").as_ptr(),
                    value(c"request").as_ptr(),
                    title.as_mut_ptr(),
                    version.as_mut_ptr(),
                );
                Ok(if code == 200 {
                    json!({"code": code, "titleId": field(&title).to_string_lossy(), "version": field(&version).to_string_lossy()})
                } else {
                    json!({"code": code})
                })
            }
            b"pspkg-live" => {
                let mut release = MaybeUninit::<Release>::zeroed();
                let allowed = {
                    let _lock = StateLock::acquire();
                    remote_pspkg_discovery_locked(
                        value(c"gameId").as_ptr(),
                        value(c"releaseId").as_ptr(),
                        release.as_mut_ptr(),
                    )
                };
                let mut result = json!({"allowed": allowed});
                if allowed {
                    let release = release.assume_init();
                    let mut status = 0;
                    let mut links = ptr::null_mut();
                    cJSON_Delete(remote_pspkg_public_fields(
                        release.browser_url.as_ptr(),
                        &mut status,
                        addr_of_mut!(orbit.stop).cast(),
                        &mut links,
                    ));
                    result["status"] = json!(string(remote_metadata_status(status)));
                    if !links.is_null() {
                        result["links"] = native_value(links)?;
                    }
                }
                Ok(result)
            }
            b"pspkg-route" => {
                let mut target = [0; 2048];
                let status = remote_pspkg_route(
                    value(c"url").as_ptr(),
                    flag(request, c"intermediate"),
                    addr_of_mut!(orbit.stop).cast(),
                    target.as_mut_ptr(),
                    target.len(),
                    ptr::null_mut(),
                );
                Ok(json!({"status": string(status), "target": field(&target).to_string_lossy()}))
            }
            b"pspkg-verified" => {
                let mut link = MaybeUninit::<PspkgLink>::zeroed().assume_init();
                link.intermediate = true;
                copy(&mut link.url, value(c"url"));
                copy(&mut link.edition_id, value(c"edition"));
                let cookies = curl_easy_init();
                let mut output = [0; 2048];
                let status = remote_pspkg_verified_provider(
                    value(c"page").as_ptr(),
                    &link,
                    cookies.cast(),
                    0,
                    addr_of_mut!(orbit.stop).cast(),
                    output.as_mut_ptr(),
                    output.len(),
                );
                curl_easy_cleanup(cookies);
                Ok(if status.is_null() {
                    Value::Null
                } else {
                    json!({"status": string(status), "target": field(&output).to_string_lossy()})
                })
            }
            b"provider-page" => Ok(json!(string(remote_browser_provider(
                value(c"url").as_ptr()
            )))),
            b"metadata-page" => {
                let mut release: Release = zeroed();
                release.remote_page = true;
                copy(&mut release.browser_url, value(c"url"));
                let mut info: RemoteFileMetadata = zeroed();
                remote_download_metadata(&release, &mut info);
                Ok(
                    json!({"status": string(remote_metadata_status(info.status)), "sizeBytes": info.size, "exact": info.exact}),
                )
            }
            b"replay" => {
                let _lock = StateLock::acquire();
                native_value(remote_catalog_diagnostics_locked(
                    item(request, c"entry"),
                    value(c"source").as_ptr(),
                ))
            }
            b"pspkg-links" => {
                let page = c"https://pspkg.com/ps5/download-game-123.html".as_ptr();
                let html = value(c"html").as_ptr();
                let heading = item(request, c"heading");
                native_value(if cJSON_IsString(heading) != 0 {
                    remote_pspkg_session_links(html, page, cJSON_GetStringValue(heading))
                } else {
                    remote_pspkg_links(html, page)
                })
            }
            b"pspkg-job-page" => {
                let mut release: Release = zeroed();
                if pegasus_entry_to_release(
                    item(request, c"entry"),
                    value(c"source").as_ptr(),
                    &mut release,
                ) != 0
                {
                    return Err(invalid());
                }
                copy(&mut release.remote_provider_page, value(c"url"));
                let snapshot = Json::owned(release_json(&release))?;
                let mut saved: Release = zeroed();
                let valid = remote_release_parse(snapshot.as_ptr(), &mut saved) == 0;
                let mut result = snapshot.value()?;
                result["valid"] = json!(valid);
                if valid {
                    let mut canonical = [0; 2048];
                    let mut host = [0; 254];
                    result["torboxUrl"] =
                        json!(string(provider_torbox_url(&saved, canonical.as_mut_ptr())));
                    if remote_link_host(&saved, host.as_mut_ptr(), host.len()) {
                        result["torboxHost"] = json!(field(&host).to_string_lossy());
                    }
                }
                Ok(result)
            }
            b"pspkg-candidate" => {
                let mut release: Release = zeroed();
                copy(&mut release.source, c"pspkg");
                copy(
                    &mut release.remote_catalog_id,
                    CStr::from_bytes_with_nul(PSPKG_PS5_SOURCE).unwrap(),
                );
                copy(&mut release.title_id, c"P5012345abcdef");
                release.remote_page = true;
                Ok(json!(provider_capture_url(
                    &release,
                    value(c"url").as_ptr()
                )))
            }
            b"parse" => parse_feed(request),
            b"map" | b"resolve" => map(request, op == c"resolve"),
            b"resave-state" => {
                let _lock = StateLock::acquire();
                Ok(json!(state_save_locked()))
            }
            b"save-job" => {
                let _lock = StateLock::acquire();
                let mut storage = MaybeUninit::zeroed();
                let release = release_by_id(value(c"id"), &mut storage);
                if release.is_null() || orbit.job_count >= (*addr_of_mut!(orbit.jobs)).len() {
                    return Err(invalid());
                }
                let job = &mut *addr_of_mut!(orbit.jobs[orbit.job_count]);
                orbit.job_count += 1;
                job.release = release.read();
                copy(&mut job.id, c"0123456789abcdef");
                copy(&mut job.release_id, field(&job.release.id));
                copy(&mut job.status, c"paused");
                copy(&mut job.delivery, c"direct");
                copy(&mut job.filename, field(&job.release.filename));
                job.inspected_size = 41;
                copy(&mut job.inspected_format, c"Game folder");
                Ok(json!(state_save_locked()))
            }
            b"jobs" | b"metadata" => {
                let _lock = StateLock::acquire();
                native_value(if op == c"jobs" {
                    jobs_json_locked()
                } else {
                    remote_metadata_json_locked(value(c"ids").as_ptr())
                })
            }
            _ => Err(invalid()),
        }
    }
}

fn main() -> io::Result<()> {
    let path = std::env::args_os().nth(1).ok_or_else(invalid)?;
    let home = state_directory()?;
    let artwork = std::env::var_os("ORBIT_TEST_ART_ORIGIN").is_some();
    // Linking the shared parser keeps the native dependency graph in this
    // binary rooted in the same Rust target as the service.
    orbit_archive::pspkg::allow_fixture_origin();
    unsafe {
        orbit.state_fd = home.as_raw_fd();
        assert_eq!(curl_global_init(CURL_GLOBAL_DEFAULT.into()), 0);
        assert_eq!(catalog_init(), 0);
        catalog_load_cache();
        if state_load() != 0 {
            curl_global_cleanup();
            return Err(io::Error::other("invalid saved queue"));
        }
        assert_eq!(catalog_start(), 0);
        assert_eq!(remote_sources_start(), 0);
        if artwork {
            let path = std::ffi::CString::new(path.as_bytes()).map_err(io::Error::other)?;
            copy(&mut *addr_of_mut!(orbit.state_dir), &path);
            assert_eq!(art_start(), 0);
        }
    }
    let result = run(true, request);
    stop().store(true, Ordering::SeqCst);
    unsafe {
        if artwork {
            art_stop();
        }
        remote_sources_stop();
        catalog_view_clear();
        cJSON_Delete(orbit.catalog);
        cJSON_Delete(orbit.addons);
        catalog_stop();
        curl_global_cleanup();
    }
    result
}
