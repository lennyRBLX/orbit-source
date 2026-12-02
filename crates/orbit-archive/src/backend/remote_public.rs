//! Public PSPKG discovery and provider route selection.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    ptr,
    sync::atomic::AtomicBool,
};

use crate::pspkg::{fixture_origin_allowed, page_redirect};

use super::{
    json::Json,
    provider_network::public_url,
    release::{Release, text},
    remote_fetch::{FetchOptions, OwnedResponse, PageOptions, Response},
    remote_file::write_bytes,
    remote_handoff::orbit_remote_rootz_metadata,
    remote_html::{Html, page_metadata},
    remote_metadata::{FileMetadata, Status},
    remote_probe::{archive_metadata, file_metadata, prove_response},
    remote_pspkg_listing::{orbit_remote_pspkg_field_labels, remote_pspkg_links},
    remote_status::{archive_login, challenge, interactive, missing},
    remote_url::{browser_provider, external_page, remote_archive_url, same_provider_page},
};

unsafe extern "C" {
    fn archive_account_signed_in() -> bool;
}

fn fixture(url: &CStr) -> Option<CString> {
    if !fixture_origin_allowed() {
        return None;
    }
    let path = url.to_bytes().strip_prefix(b"https://pspkg.com")?;
    if !path.starts_with(b"/") {
        return None;
    }
    let environment = std::env::var_os("ORBIT_TEST_PSPKG_PAGE_ORIGIN")?;
    let origin = environment.as_encoded_bytes();
    if !origin.starts_with(b"http://127.0.0.1:") || origin.len() + path.len() >= 2048 {
        return None;
    }
    CString::new([origin, path].concat()).ok()
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_pspkg_public_fields(
    url: *const c_char,
    status: *mut Status,
    cancel: Option<&AtomicBool>,
    public_links: *mut *mut Json,
) -> *mut Json {
    unsafe { public_fields(url, status, cancel, public_links, ptr::null_mut()) }
}

/// Reads the PSPKG page with the cookies the console browser earned by
/// passing the provider's verification. `session` is an exclusive curl
/// handle that already holds those cookies.
pub(super) unsafe fn remote_pspkg_verified_fields(
    url: *const c_char,
    session: *mut c_void,
    status: *mut Status,
    cancel: Option<&AtomicBool>,
    public_links: *mut *mut Json,
) -> *mut Json {
    unsafe { public_fields(url, status, cancel, public_links, session) }
}

unsafe fn public_fields(
    url: *const c_char,
    status: *mut Status,
    cancel: Option<&AtomicBool>,
    public_links: *mut *mut Json,
    session: *mut c_void,
) -> *mut Json {
    let url = unsafe { CStr::from_ptr(url) };
    let fixture = fixture(url);
    let url = fixture.as_deref().unwrap_or(url);
    let result = if session.is_null() {
        OwnedResponse::public(
            url,
            cancel,
            PageOptions {
                metadata_only: true,
                ..PageOptions::default()
            },
        )
    } else {
        unsafe {
            OwnedResponse::fetch(
                url,
                FetchOptions {
                    cancel,
                    page_token: None,
                    session,
                    post: None,
                    referer: None,
                    sensitive: true,
                },
            )
        }
    };
    let response = result.response();
    let challenged = challenge(response);
    let status_value = if challenged {
        Status::Challenge
    } else if matches!(response.status, 404 | 410) || missing(response) {
        Status::Missing
    } else if interactive(response) {
        Status::Interactive
    } else if result.ok {
        Status::NoSize
    } else {
        Status::Network
    };
    unsafe {
        status.write(status_value);
        public_links.write(ptr::null_mut());
    }
    let effective = text(&response.url);
    let path = effective
        .to_bytes()
        .windows(3)
        .position(|term| term == b"://")
        .and_then(|pos| {
            let rest = &effective.to_bytes()[pos + 3..];
            rest.iter()
                .position(|&byte| byte == b'/')
                .map(|slash| &rest[slash..])
        });
    let Some(body) = result.body().filter(|_| {
        result.ok && !result.truncated() && path.is_some_and(|path| !path.starts_with(b"/ar/"))
    }) else {
        return ptr::null_mut();
    };
    let fields = unsafe { orbit_remote_pspkg_field_labels(body.as_ptr()) };
    if !fields.is_null()
        && !challenged
        && url
            .to_str()
            .ok()
            .zip(effective.to_str().ok())
            .is_some_and(|(url, end)| page_redirect(url, end))
    {
        unsafe { public_links.write(remote_pspkg_links(body.as_ptr(), url.as_ptr())) };
    }
    fields
}

fn probe<'a>(
    url: &CStr,
    cancel: Option<&'a AtomicBool>,
    options: PageOptions,
) -> (OwnedResponse<'a>, bool) {
    let page = OwnedResponse::public(url, cancel, options);
    let requires_login = archive_login(page.response());
    let page = if requires_login && unsafe { archive_account_signed_in() } {
        drop(page);
        OwnedResponse::public(
            url,
            cancel,
            PageOptions {
                archive_session: true,
                ..options
            },
        )
    } else {
        page
    };
    (page, requires_login)
}

fn metadata_for(page: &OwnedResponse<'_>, release: &Release, data: &mut FileMetadata) {
    let response = page.response();
    let url = text(&response.url);
    if let Some(body) = page.body() {
        page_metadata(&Html(body), url, release, data);
        unsafe {
            orbit_remote_rootz_metadata(body.as_ptr(), url.as_ptr(), response.cancel, release, data)
        };
        if unsafe { remote_archive_url(url.as_ptr()) } {
            archive_metadata(url, release, response.cancel, data);
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_pspkg_provider_metadata(
    url: *const c_char,
    cancel: Option<&AtomicBool>,
    metadata: *mut FileMetadata,
) -> bool {
    let url = unsafe { CStr::from_ptr(url) };
    let requested = browser_provider(url.to_bytes());
    if matches!(requested.to_bytes(), b"" | b"pspkg") {
        return false;
    }
    let (page, requires_login) = probe(
        url,
        cancel,
        PageOptions {
            metadata_only: true,
            html_only: true,
            ..PageOptions::default()
        },
    );
    let response = page.response();
    let info = unsafe { &mut *metadata };
    info.archive_requires_login = requires_login;
    if archive_login(response) {
        info.status = Status::ArchiveLogin;
    } else if missing(response) {
        info.status = Status::Missing;
    }
    if !page.ok
        || !response.capture.page
        || page.json()
        || response.capture.plain_text
        || page.body().is_none()
        || page.truncated()
        || challenge(response)
        || matches!(info.status, Status::Missing | Status::ArchiveLogin)
        || !same_provider_page(url.to_bytes(), text(&response.url).to_bytes())
    {
        return false;
    }
    let mut file = Release::empty();
    file.remote_page = true;
    metadata_for(&page, &file, info);
    !matches!(
        info.status,
        Status::Missing | Status::Unsupported | Status::ArchiveLogin
    )
}

fn route<'a>(
    page: &'a OwnedResponse<'_>,
    intermediate: bool,
    capacity: usize,
) -> (&'static CStr, Option<&'a CStr>) {
    let response = page.response();
    let url = text(&response.url);
    let provider = browser_provider(url.to_bytes());
    if response.capture.redirect_rejected
        || matches!(response.code, 1 | 3 | 47)
        || ((300..400).contains(&response.status) && !page.ok)
    {
        return (c"unsafe-url", None);
    }
    if archive_login(response) {
        return (c"archive-login-required", None);
    }
    if missing(response) {
        return (c"missing-page", None);
    }
    let challenged = challenge(response);
    let interactive = interactive(response);
    if !matches!(provider.to_bytes(), b"" | b"pspkg") && (page.ok || challenged || interactive) {
        if url.count_bytes() >= capacity {
            return (c"unsafe-url", None);
        }
        return (if challenged { c"verify-required" } else { c"" }, Some(url));
    }
    if challenged
        || interactive
        || (intermediate
            && (matches!(response.status, 401 | 403)
                || url
                    .to_bytes()
                    .windows(b"/download.php?".len())
                    .any(|value| value == b"/download.php?")))
    {
        return (c"verify-required", None);
    }
    if !page.ok || url.is_empty() || url.count_bytes() >= capacity {
        return (c"provider-unavailable", None);
    }
    if response.capture.page && provider.is_empty() {
        return if intermediate && external_page(url.to_bytes()) {
            (c"external-page", Some(url))
        } else {
            (c"unsupported-provider", None)
        };
    }
    (c"", Some(url))
}

fn route_metadata(
    page: &OwnedResponse<'_>,
    requested: &CStr,
    metadata: &mut FileMetadata,
) -> &'static CStr {
    let response: &Response<'_> = page.response();
    let mut file = Release::empty();
    file.remote_page = true;
    if response.capture.page && page.body().is_some() && !page.truncated() {
        metadata_for(page, &file, metadata);
        return match metadata.status {
            Status::Missing => c"missing-page",
            Status::ArchiveLogin => c"archive-login-required",
            Status::Unsupported => c"unsupported-format",
            _ => c"",
        };
    }
    if !response.capture.page
        && let Ok(file) = prove_response(&file, response, requested)
    {
        file_metadata(&file, metadata);
        metadata.size = file.size;
        metadata.exact = true;
        metadata.status = Status::Found;
    }
    c""
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_pspkg_route(
    url: *const c_char,
    intermediate: bool,
    cancel: Option<&AtomicBool>,
    output: *mut c_char,
    capacity: usize,
    metadata: *mut FileMetadata,
) -> *const c_char {
    let url = unsafe { CStr::from_ptr(url) };
    if !public_url(Some(url), false) {
        return c"unsafe-url".as_ptr();
    }
    let range = !intermediate && browser_provider(url.to_bytes()).is_empty();
    let (page, requires_login) = probe(
        url,
        cancel,
        PageOptions {
            range,
            http1: intermediate,
            ..PageOptions::default()
        },
    );
    let (mut status, target) = route(&page, intermediate, capacity);
    if let Some(target) = target {
        unsafe { write_bytes(output, capacity, target.to_bytes()) };
    }
    if let Some(metadata) = unsafe { metadata.as_mut() } {
        if page.ok && status.is_empty() && !challenge(page.response()) {
            status = route_metadata(&page, url, metadata);
        }
        metadata.archive_requires_login |= requires_login;
    }
    status.as_ptr()
}
