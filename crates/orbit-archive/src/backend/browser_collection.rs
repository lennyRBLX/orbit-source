//! Collect and enrich PSPKG choices for the selected browser session.
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int},
    ptr, slice,
    sync::atomic::AtomicBool,
};

use crate::pspkg::{
    LINK_LIMIT, LinkIds, Page, PspkgLink, link_ids, page_identity, pspkg_scan_links,
};

use super::super::super::{
    browser_capture::{pspkg_language, scan_pspkg},
    browser_pspkg::{
        cache_status, identify_option, orbit_browser_pspkg_cached_locked,
        orbit_browser_pspkg_finish_choices_locked, update_metadata, update_provider,
    },
    http_response::Message,
    json::{self, Json},
    private_state::scrub,
    pspkg_mirrors,
    release::{Release, set, text},
    remote_handoff::{Route, Unresolved, verified_batch},
    remote_metadata::{FileMetadata, Status},
    remote_pspkg_listing::remote_pspkg_session_links,
    remote_public::{
        remote_pspkg_provider_metadata, remote_pspkg_public_fields, remote_pspkg_route,
        remote_pspkg_verified_fields,
    },
    remote_url::browser_provider,
    state_lock::OrbitLock,
    transfer_curl::Easy,
    viking_cookies::pspkg_apply_browser_cookies,
};
use super::{
    Resolved, Work, active, browser_return_url, lifecycle, orbit_backend_test_mode,
    orbit_browser_worker_port, probe_browser_open, selected, state,
};

const CHOICES: usize = 256;
const NO_LINKS: &CStr =
    /* i18n */
    c"PSPKG did not reveal download links. Complete the check on that game's page and try again.";

unsafe extern "C" {
    fn probe_browser_user() -> c_int;
    fn cJSON_HasObjectItem(object: *const Json, key: *const c_char) -> c_int;
    fn remote_pspkg_patch_metadata(
        links: *mut PspkgLink,
        count: usize,
        ps5: bool,
        cancel: *const AtomicBool,
    );
}

#[derive(Default)]
struct Document(*mut Json);

impl Document {
    fn has_items(&self) -> bool {
        unsafe { json::cJSON_GetArraySize(self.0) > 0 }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

pub(in crate::backend) struct Collection<'a> {
    page: &'a CStr,
    identity: Page<'a>,
    fields: Document,
    public_links: Document,
    revealed: Vec<CString>,
    links: Vec<PspkgLink>,
}

impl Drop for Collection<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

fn row_ids<'a>(
    url: &'a CStr,
    page: &str,
    identity: Page<'_>,
    intermediate: bool,
    field: Option<&CStr>,
    trusted_field: bool,
) -> Option<Option<LinkIds<'a>>> {
    let ids = intermediate
        .then(|| {
            link_ids(
                url.to_str().ok()?,
                page,
                identity.platform,
                identity.game_id,
            )
        })
        .flatten();
    if let Some(field) = field
        && ((!intermediate && !trusted_field)
            || (intermediate && ids.is_none_or(|ids| ids.edition.as_bytes() != field.to_bytes())))
    {
        return None;
    }
    if intermediate && ids.is_none() && url.to_bytes().windows(8).any(|key| key == b"game_id=") {
        return None;
    }
    Some(ids)
}

impl<'a> Collection<'a> {
    fn clear(&mut self) {
        // These rows can hold browser-session routes and archive passwords.
        for link in &mut self.links {
            for field in [
                &mut link.archive_password[..],
                &mut link.url,
                &mut link.provider,
            ] {
                scrub(unsafe { slice::from_raw_parts_mut(field.as_mut_ptr().cast(), field.len()) });
            }
        }
        self.links.clear();
    }

    fn new(page: &'a CStr, error: &mut Message) -> Option<Self> {
        let Some(identity) = page.to_str().ok().and_then(page_identity) else {
            set(
                &mut error.0,
                /* i18n */ c"This PSPKG game has no valid download page.".to_bytes(),
            );
            return None;
        };
        let mut links = Vec::new();
        if links.try_reserve_exact(CHOICES).is_err() {
            set(
                &mut error.0,
                /* i18n */ c"Orbit is short of memory. Try again shortly.".to_bytes(),
            );
            return None;
        }
        Some(Self {
            page,
            identity,
            fields: Document::default(),
            public_links: Document::default(),
            revealed: Vec::new(),
            links,
        })
    }

    pub(in crate::backend) fn progress(&self) -> (usize, bool) {
        let expected = unsafe { json::cJSON_GetArraySize(self.fields.0) } as usize;
        let complete =
            self.links.len() == CHOICES || (expected != 0 && self.revealed.len() == expected);
        (self.links.len(), complete)
    }

    /// Once the console browser passes PSPKG's verification, read the page
    /// with the browser's cookies and User-Agent instead of waiting for the
    /// person to reveal every link by hand.
    pub(in crate::backend) fn try_verified(
        &mut self,
        native: bool,
        cancel: Option<&AtomicBool>,
    ) -> bool {
        if self.public_links.has_items() {
            return true;
        }
        let user = unsafe { probe_browser_user() };
        let Some(session) = Easy::unconfigured() else {
            return false;
        };
        if !pspkg_apply_browser_cookies(session.ptr(), user, native) {
            return false;
        }
        let mut status = Status::None;
        let mut public = Document::default();
        let fields = Document(unsafe {
            remote_pspkg_verified_fields(
                self.page.as_ptr(),
                session.ptr(),
                &mut status,
                cancel,
                &mut public.0,
            )
        });
        if !public.has_items() {
            return false;
        }
        self.fields = fields;
        self.public_links = public;
        true
    }

    pub(in crate::backend) fn marker(&self) -> &'static CStr {
        if self.fields.has_items() {
            c"\"success\":true"
        } else {
            c"download.php?"
        }
    }

    fn rows(&mut self, rows: *const Json, field: Option<&CStr>, public: bool) {
        let page = self.page.to_str().expect("validated listing page");
        for row in unsafe { json::children(rows) } {
            let get = |key: &CStr| unsafe { json::text(row, key) };
            let item =
                |key: &CStr| unsafe { json::cJSON_GetObjectItemCaseSensitive(row, key.as_ptr()) };
            let url = get(c"url");
            if url.is_empty() || url.to_bytes().len() >= 2048 {
                continue;
            }
            let intermediate = unsafe { json::cJSON_IsTrue(item(c"intermediate")) != 0 };
            let Some(ids) = row_ids(
                url,
                page,
                self.identity,
                intermediate,
                field,
                self.fields.has_items(),
            ) else {
                continue;
            };
            let kind = get(c"contentKind");
            let edition = get(c"edition");
            let existing = self.links.iter().position(|link| {
                let old_edition = text(&link.edition);
                let old_kind = text(&link.content_kind);
                text(&link.url) == url
                    && (old_edition.is_empty() || edition.is_empty() || old_edition == edition)
                    && (old_kind.is_empty()
                        || old_kind == c"unknown"
                        || kind == c"unknown"
                        || old_kind == kind)
            });
            let link = if let Some(i) = existing {
                let link = &mut self.links[i];
                if public {
                    if matches!(text(&link.content_kind).to_bytes(), b"" | b"unknown") {
                        set(&mut link.content_kind, kind.to_bytes());
                    }
                    continue;
                }
                link
            } else {
                if self.links.len() == CHOICES {
                    break;
                }
                let mut link: PspkgLink = unsafe { std::mem::zeroed() };
                set(&mut link.url, url.to_bytes());
                self.links.push(link);
                self.links.last_mut().expect("just inserted a choice")
            };
            for (slot, value) in [
                (link.label.as_mut_slice(), get(c"label")),
                (&mut link.content_kind, kind),
                (&mut link.edition, edition),
                (&mut link.group, get(c"group")),
                (&mut link.filename, get(c"filename")),
                (&mut link.archive_password, get(c"archivePassword")),
                (&mut link.title_id, get(c"titleId")),
                (&mut link.version, get(c"version")),
                (&mut link.region, get(c"region")),
                (&mut link.format, get(c"format")),
                (&mut link.compression, get(c"compression")),
                (&mut link.reason, get(c"filterReason")),
            ] {
                set(slot, value.to_bytes());
            }
            let size = item(c"sizeEstimateBytes");
            link.size = if unsafe { json::cJSON_IsNumber(size) != 0 } {
                unsafe { (*size).number as i64 }
            } else {
                0
            };
            link.intermediate = intermediate;
            link.external_page = unsafe { json::cJSON_IsTrue(item(c"externalPage")) != 0 };
            if let Some(ids) = ids {
                set(&mut link.edition_id, ids.edition.as_bytes());
                set(&mut link.link_id, ids.link.as_bytes());
            }
        }
    }

    fn html(&mut self, html: &CStr, edition: Option<&CStr>, field: Option<&CStr>) {
        let rows = Document(unsafe {
            remote_pspkg_session_links(
                html.as_ptr(),
                self.page.as_ptr(),
                edition.map_or(ptr::null(), CStr::as_ptr),
            )
        });
        self.rows(rows.0, field, false);
    }

    pub(in crate::backend) fn reveal(&mut self, bytes: &[u8]) -> bool {
        let reply =
            Document(unsafe { json::cJSON_ParseWithLength(bytes.as_ptr().cast(), bytes.len()) });
        let (success, fields) = unsafe {
            (
                json::cJSON_GetObjectItemCaseSensitive(reply.0, c"success".as_ptr()),
                json::cJSON_GetObjectItemCaseSensitive(reply.0, c"fields".as_ptr()),
            )
        };
        if unsafe { json::cJSON_IsTrue(success) != 0 && json::cJSON_IsObject(fields) != 0 } {
            let has_labels = self.fields.has_items();
            for field in unsafe { json::children(fields) } {
                let html = unsafe { json::cJSON_GetStringValue(field) };
                if html.is_null() {
                    continue;
                }
                let key = unsafe { CStr::from_ptr((*field).key) };
                if has_labels && unsafe { cJSON_HasObjectItem(self.fields.0, key.as_ptr()) == 0 } {
                    continue;
                }
                // Without a public field map, accept only resolver links that
                // identify this game and the exact edition in the browser response.
                let before = self.links.len();
                let edition = unsafe { json::text(self.fields.0, key) };
                self.html(unsafe { CStr::from_ptr(html) }, Some(edition), Some(key));
                if (has_labels || self.links.len() > before)
                    && !self.revealed.iter().any(|value| value.as_c_str() == key)
                {
                    self.revealed.push(key.to_owned());
                }
            }
        }
        self.progress().1
    }

    pub(in crate::backend) fn fallback(&mut self, bytes: &[u8]) {
        if self.fields.has_items() || self.links.len() >= LINK_LIMIT {
            return;
        }
        let mut count = self.links.len();
        let platform = if self.identity.platform == "ps5" {
            c"ps5"
        } else {
            c"ps4"
        };
        let mut game = [0; 13];
        set(&mut game, self.identity.game_id.as_bytes());
        unsafe {
            pspkg_scan_links(
                bytes.as_ptr(),
                bytes.len(),
                platform.as_ptr(),
                game.as_ptr(),
                self.links.as_mut_ptr(),
                &mut count,
                LINK_LIMIT,
            );
            self.links.set_len(count);
        }
    }

    fn discover(&mut self, cancel: Option<&AtomicBool>, error: &mut Message) -> bool {
        let mut status = Status::None;
        self.fields = Document(unsafe {
            remote_pspkg_public_fields(
                self.page.as_ptr(),
                &mut status,
                cancel,
                &mut self.public_links.0,
            )
        });
        if status == Status::Missing {
            set(&mut error.0, b"missing-page");
            return false;
        }
        if self.public_links.has_items()
            && !self.fields.has_items()
            && status != Status::Interactive
        {
            return true;
        }
        if unsafe { orbit_backend_test_mode() } {
            if !self.fixture(error) {
                return false;
            }
        } else {
            let mut language = [0; 265];
            if !scan_pspkg(pspkg_language(self.page, &mut language), self, error) {
                return false;
            }
        }
        if !self.links.is_empty() || self.public_links.has_items() {
            return true;
        }
        if error.0[0] == 0 {
            set(
                &mut error.0,
                if !self.revealed.is_empty() {
                    b"no-anchors"
                } else {
                    NO_LINKS.to_bytes()
                },
            );
        }
        false
    }

    fn fixture(&mut self, error: &mut Message) -> bool {
        let steps = std::env::var_os("ORBIT_TEST_PSPKG_DELAY_MS")
            .and_then(|value| CString::new(value.as_encoded_bytes()).ok())
            .map_or(1, |value| unsafe {
                libc::strtoul(value.as_ptr(), ptr::null_mut(), 10) as u32 / 100
            });
        for _ in 0..steps.min(300) {
            if !active() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !active() {
            return false;
        }
        if let Some(html) = std::env::var_os("ORBIT_TEST_PSPKG_HTML")
            .and_then(|value| CString::new(value.as_encoded_bytes()).ok())
        {
            let bytes = html.to_bytes();
            if bytes.starts_with(b"{") {
                self.reveal(bytes);
            } else {
                self.html(&html, None, None);
            }
            if self.links.is_empty()
                && !bytes
                    .windows(21)
                    .any(|window| window == b"Awaiting verification")
            {
                set(&mut error.0, b"no-anchors");
            }
        }
        true
    }
}

fn provider_reason(status: Status) -> &'static CStr {
    match status {
        Status::Missing => c"missing-page",
        Status::ArchiveLogin => c"archive-login-required",
        Status::Unsupported => c"unsupported-format",
        _ => c"verify-required",
    }
}

fn route(
    url: &CStr,
    intermediate: bool,
    cancel: Option<&AtomicBool>,
    resolved: &mut [c_char],
    metadata: &mut FileMetadata,
) -> &'static CStr {
    unsafe {
        CStr::from_ptr(remote_pspkg_route(
            url.as_ptr(),
            intermediate,
            cancel,
            resolved.as_mut_ptr(),
            resolved.len(),
            metadata,
        ))
    }
}

/// download.php routes opened per batch: each batch shares one countdown wait.
const RESOLVE_BATCH: usize = 12;

/// What the verified download.php exchange decided for one choice.
struct Verified {
    index: usize,
    reason: Option<&'static CStr>,
    address: Option<Box<[u8]>>,
}

impl Drop for Verified {
    fn drop(&mut self) {
        if let Some(address) = &mut self.address {
            scrub(address);
        }
    }
}

struct RouteBuffer([c_char; 2048]);

impl Drop for RouteBuffer {
    fn drop(&mut self) {
        scrub(unsafe { slice::from_raw_parts_mut(self.0.as_mut_ptr().cast(), self.0.len()) });
    }
}

fn verified_reason(result: Result<&'static CStr, Unresolved>) -> Option<&'static CStr> {
    match result {
        Ok(reason) => Some(reason),
        Err(Unresolved::Public) => None,
        Err(Unresolved::Missing) => Some(c"missing-page"),
        // Still listed by PSPKG: it stays selectable and finishes in the browser.
        Err(Unresolved::Browser | Unresolved::Retry) => Some(c"verify-required"),
    }
}

/// Resolves every download.php choice with the browser's PSPKG session before
/// any provider lookups, while the listing verification is still valid.
fn resolve_routes(
    release: &Release,
    links: &[PspkgLink],
    cookies: &Easy,
    user: c_int,
    cancel: Option<&AtomicBool>,
) -> Vec<Verified> {
    let wanted: Vec<usize> = (0..links.len())
        .filter(|&index| {
            let link = &links[index];
            link.intermediate && !link.external_page && link.reason[0] == 0
        })
        .collect();
    let Some(&first) = wanted.first() else {
        return Vec::new();
    };
    let mut verified = Vec::with_capacity(wanted.len());
    let mut scratch: Vec<_> = (0..wanted.len().min(RESOLVE_BATCH))
        .map(|_| RouteBuffer([0; 2048]))
        .collect();
    let mut routes: Vec<_> = scratch
        .iter_mut()
        .map(|buffer| Route {
            link: &links[first],
            output: &mut buffer.0,
            result: None,
        })
        .collect();
    let page = text(&release.browser_url);
    let mut expired = false;
    for batch in wanted.chunks(RESOLVE_BATCH) {
        if !active() {
            break;
        }
        if expired {
            verified.extend(batch.iter().map(|&index| Verified {
                index,
                reason: Some(c"verify-required"),
                address: None,
            }));
            continue;
        }
        let routes = &mut routes[..batch.len()];
        for (&index, route) in batch.iter().zip(routes.iter_mut()) {
            route.link = &links[index];
            route.result = None;
            route.output[0] = 0;
        }
        unsafe { verified_batch(page, routes, cookies.ptr(), user, cancel) };
        // Every route sent back to the listing: the verification has expired.
        expired = routes
            .iter()
            .all(|route| matches!(route.result, Some(Err(Unresolved::Browser))));
        for (&index, route) in batch.iter().zip(routes) {
            if let Some(result) = route.result {
                let output = text(route.output);
                verified.push(Verified {
                    index,
                    reason: verified_reason(result),
                    address: (!output.is_empty()).then(|| output.to_bytes().into()),
                });
            }
        }
    }
    verified
}

/// Per-collection only. The public probe always uses an empty release, so
/// multiple editions may share its result while retaining separate choices.
#[derive(Default)]
struct PublicPages(HashMap<Vec<u8>, FileMetadata>);

impl PublicPages {
    fn metadata(
        &mut self,
        url: &CStr,
        cancel: Option<&AtomicBool>,
        out: &mut FileMetadata,
    ) -> bool {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return false;
        }
        if let Some(file) = self.0.get(url.to_bytes()) {
            *out = *file;
            return true;
        }
        let ok = unsafe { remote_pspkg_provider_metadata(url.as_ptr(), cancel, out) };
        if ok && out.status == Status::Found && !out.archive_requires_login {
            self.0.insert(url.to_bytes().to_vec(), *out);
        }
        ok
    }
}

impl Drop for PublicPages {
    fn drop(&mut self) {
        for (mut url, _) in self.0.drain() {
            scrub(&mut url);
        }
    }
}

fn enrich(
    pages: &mut PublicPages,
    release: &Release,
    link: &mut PspkgLink,
    index: usize,
    verified: Option<Verified>,
    cancel: Option<&AtomicBool>,
) {
    let mut scratch = RouteBuffer([0; 2048]);
    let resolved = &mut scratch.0;
    let mut metadata = FileMetadata::EMPTY;
    let mut reason = if link.external_page {
        Some(c"external-page")
    } else if let Some(result) = &verified {
        if let Some(address) = &result.address {
            set(resolved, address);
        }
        result.reason
    } else {
        None
    };
    match reason {
        Some(value) if value.is_empty() => {
            if browser_provider(text(resolved).to_bytes()).is_empty() {
                let file = RouteBuffer(*resolved);
                resolved[0] = 0;
                reason = Some(route(text(&file.0), false, cancel, resolved, &mut metadata));
            } else if !pages.metadata(text(resolved), cancel, &mut metadata) {
                reason = Some(provider_reason(metadata.status));
            }
        }
        None => {
            reason = Some(route(
                text(&link.url),
                link.intermediate,
                cancel,
                resolved,
                &mut metadata,
            ));
        }
        _ => {}
    }
    let reason = reason.unwrap_or(c"");
    if reason == c"external-page" {
        if resolved[0] != 0 {
            set(&mut link.url, text(resolved).to_bytes());
        }
        link.external_page = true;
        link.intermediate = false;
        let url = text(&link.url);
        if url.to_bytes().len() < link.provider.len() {
            // Updating the link can also update the cached Torbox revision.
            let url = url.to_owned();
            update_provider(link, &url);
        }
        identify_option(release, link, index);
        link.reason[0] = 0;
        return;
    }

    set(&mut link.reason, reason.to_bytes());
    let url = text(resolved);
    if url.is_empty()
        && reason == c"verify-required"
        && link.intermediate
        && link.edition_id[0] != 0
        && link.link_id[0] != 0
        && text(&link.title_id).count_bytes() == 9
    {
        // Keep the scoped browser handoff selectable even when the resolver
        // did not return a provider URL.
        identify_option(release, link, index);
    }
    if !url.is_empty() && (reason.is_empty() || reason == c"verify-required") {
        update_metadata(link, &metadata);
        let provider = browser_provider(url.to_bytes());
        if provider.is_empty() {
            set(&mut link.url, url.to_bytes());
            link.intermediate = false;
        } else if url.to_bytes().len() < link.provider.len() {
            update_provider(link, url);
        } else {
            set(&mut link.reason, b"unsupported-provider");
        }
        if link.provider[0] != 0 || (provider.is_empty() && reason.is_empty()) {
            identify_option(release, link, index);
        }
    }
}

fn preview(links: &[PspkgLink]) -> bool {
    let lock = OrbitLock::acquire();
    let work = Work::locked();
    if work.cancelled || !selected(&work) {
        return false;
    }
    lifecycle::store_pspkg_choices_locked(links, None);
    let mut count = 0;
    let cache = unsafe { orbit_browser_pspkg_cached_locked(&mut count) };
    for link in unsafe { slice::from_raw_parts_mut(cache, count) } {
        if link.reason[0] == 0 {
            set(&mut link.reason, b"resolving");
        }
    }
    cache_status(c"resolving");
    state(
        c"validating",
        /* i18n */ c"Checking the PSPKG provider links.",
    );

    if cfg!(all(feature = "ps5", target_os = "freebsd")) && work.to_browser && !work.stopped {
        let port = unsafe { orbit_browser_worker_port() };
        let game = unsafe { CStr::from_ptr(work.game) };
        let home = browser_return_url(port, game, true);
        drop(lock);
        unsafe { probe_browser_open(home.as_ptr()) };
    }
    true
}

pub(super) fn fetch(work: Work, lock: OrbitLock) {
    let release = Resolved(*work.release());
    drop(lock);
    let mut error = Message::new();
    let cancel = unsafe { work.cancel.cast::<AtomicBool>().as_ref() };
    let test = unsafe { orbit_backend_test_mode() };
    let user = if test {
        1
    } else {
        unsafe { probe_browser_user() }
    };
    let mut found = Collection::new(text(&release.0.browser_url), &mut error);
    let mut ok = false;
    if let Some(found) = &mut found {
        ok = active() && found.discover(cancel, &mut error);
        if found.public_links.has_items() && active() {
            if !ok {
                found.clear();
            }
            found.rows(found.public_links.0, None, true);
            ok = !found.links.is_empty();
        }
        let cookies = if ok && active() && found.links.iter().any(|link| link.intermediate) {
            Easy::unconfigured().filter(|cookies| {
                pspkg_apply_browser_cookies(cookies.ptr(), user, work.native)
                    // A public resolver form can issue its own session on GET.
                    || found.public_links.has_items()
            })
        } else {
            None
        };
        ok = ok && preview(&found.links);
        let verified = match cookies.as_ref().filter(|_| ok && active()) {
            Some(cookies) => resolve_routes(&release.0, &found.links, cookies, user, cancel),
            None => Vec::new(),
        };
        let mut verified = verified.into_iter().peekable();
        let mut pages = PublicPages::default();
        for (index, link) in found.links.iter_mut().enumerate() {
            if !ok || !active() {
                break;
            }
            if link.reason[0] != 0 {
                continue;
            }
            let result = verified.next_if(|result| result.index == index);
            enrich(&mut pages, &release.0, link, index, result, cancel);
            let _lock = OrbitLock::acquire();
            if !Work::locked().cancelled {
                let mut count = 0;
                let cache = unsafe { orbit_browser_pspkg_cached_locked(&mut count) };
                if index < count {
                    unsafe { ptr::copy_nonoverlapping(link, cache.add(index), 1) };
                }
            }
        }
        drop(pages);
        drop(verified);
        drop(cookies);
        if ok && active() {
            unsafe {
                remote_pspkg_patch_metadata(
                    found.links.as_mut_ptr(),
                    found.links.len(),
                    found.identity.platform == "ps5",
                    work.cancel.cast(),
                )
            };
            pspkg_mirrors::merge(&mut found.links);
        }
    }
    let lock = OrbitLock::acquire();
    let final_work = Work::locked();
    let links = found
        .as_ref()
        .map_or(&[][..], |collection| collection.links.as_slice());
    unsafe {
        orbit_browser_pspkg_finish_choices_locked(
            &release.0,
            links.as_ptr(),
            links.len(),
            ok,
            final_work.cancelled,
            error.text().as_ptr(),
            final_work.failure().as_ptr(),
        );
    }
    // A successful preview already sent the browser home. Otherwise return it
    // to this game in Orbit too, so the person sees the result or the error
    // instead of staying on the provider page.
    let home = (cfg!(all(feature = "ps5", target_os = "freebsd"))
        && !ok
        && final_work.to_browser
        && !final_work.stopped
        && !final_work.cancelled)
        .then(|| {
            let port = unsafe { orbit_browser_worker_port() };
            browser_return_url(port, unsafe { CStr::from_ptr(final_work.game) }, true)
        });
    lifecycle::finish_pspkg_locked(false);
    drop(lock);
    if let Some(home) = home {
        unsafe { probe_browser_open(home.as_ptr()) };
    }
}
