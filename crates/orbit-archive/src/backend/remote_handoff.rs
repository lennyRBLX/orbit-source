//! Scoped provider exchanges for Rootz metadata and PSPKG verification.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_void},
    ptr,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

use crate::pspkg::{PspkgLink, link_ids, page_identity, resolve_form};

use super::{
    http_response::Request,
    json::{self, Json},
    private_state::Secret,
    provider_network::public_url,
    release::{Release, set, text},
    remote_capture::{cancelled, resolved_url},
    remote_fetch::{FetchOptions, OwnedResponse},
    remote_file::{set_file_format, write_bytes},
    remote_html::{find, safe_name, size_value},
    remote_markup as markup,
    remote_metadata::{FileMetadata, Status},
    remote_probe::file_metadata,
    remote_status::missing_text,
    remote_url::{browser_provider, external_page, filename, fixture_path, normalize},
};

const ID_KEYS: &[&CStr] = &[c"shortId", c"short-id", c"short_id"];
const TOKEN_KEYS: &[&CStr] = &[
    c"pageToken",
    c"page-token",
    c"page_token",
    c"__page_token__",
    c"X-Page-Token",
];

unsafe extern "C" {
    fn probe_browser_user() -> c_int;
    fn orbit_backend_test_mode() -> bool;
    fn provider_capture_url(release: *const Release, url: *const c_char) -> bool;
    fn OPENSSL_cleanse(data: *mut c_void, length: usize);
}

fn trim(value: &[u8]) -> &[u8] {
    &value[value
        .iter()
        .take_while(|byte| b" \t\r\n".contains(byte))
        .count()..]
}

fn assignment(value: &[u8]) -> Option<&[u8]> {
    let rest = if matches!(value.first(), Some(b'\'' | b'"')) {
        &value[1..]
    } else {
        value
    };
    let (separator, tail) = trim(rest).split_first()?;
    if !matches!(separator, b':' | b'=') {
        return None;
    }
    let (quote, tail) = trim(tail).split_first()?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    let end = tail.iter().position(|byte| byte == quote)?;
    (end != 0).then_some(&tail[..end])
}

fn page_value<const N: usize>(html: &CStr, key: &CStr) -> Option<[c_char; N]> {
    let html = html.to_bytes();
    let mut suffix = html;
    while let Some(start) = find(suffix, key.to_bytes()) {
        suffix = &suffix[start + key.count_bytes()..];
        if let Some(value) = assignment(suffix).filter(|value| value.len() < N) {
            let mut output = [0; N];
            return markup::decode(value, &mut output).then_some(output);
        }
    }
    let mut position = 0;
    while let Some(start) = html[position..].iter().position(|&byte| byte == b'<') {
        let start = position + start;
        let end = start + html[start..].iter().position(|&byte| byte == b'>')?;
        position = end + 1;
        let tag = &html[start + 1..end];
        let name = tag
            .split(|byte| !byte.is_ascii_alphanumeric() && *byte != b'-')
            .next()?;
        if end - start > 2048
            || !(name.eq_ignore_ascii_case(b"meta") || name.eq_ignore_ascii_case(b"input"))
        {
            continue;
        }
        let read = |label: &CStr, output: &mut [c_char]| {
            markup::attribute(&html[start..end], label.to_bytes(), output) && output[0] != 0
        };
        let mut name = [0; 32];
        let mut output = [0; N];
        if read(c"name", &mut name)
            && text(&name).to_bytes().eq_ignore_ascii_case(key.to_bytes())
            && (read(c"content", &mut output) || read(c"value", &mut output))
        {
            return Some(output);
        }
    }
    None
}

fn parse_fields<const N: usize>(body: &CStr, keys: &[&CStr]) -> Option<[c_char; N]> {
    keys.iter().find_map(|key| page_value(body, key))
}

fn flight_token<const N: usize>(body: &CStr) -> Option<[c_char; N]> {
    let marker = b"self.__next_f.push(";
    let mut rest = body.to_bytes_with_nul();
    while let Some(start) = rest
        .windows(marker.len())
        .position(|candidate| candidate == marker)
    {
        rest = &rest[start + marker.len()..];
        let mut end = ptr::null();
        let push = Request(unsafe {
            json::cJSON_ParseWithLengthOpts(rest.as_ptr().cast(), rest.len(), &mut end, 0)
        });
        if push.0.is_null()
            || end.is_null()
            || unsafe { *end } != b')' as c_char
            || unsafe { json::cJSON_IsArray(push.0) } == 0
        {
            continue;
        }
        let mut items = unsafe { json::children(push.0) };
        let Some(kind) = items.next() else { continue };
        if json::integer(kind, 1, 1).is_none() {
            continue;
        }
        let Some(item) = items.next() else { continue };
        let value = unsafe { json::cJSON_GetStringValue(item) };
        if !value.is_null()
            && let Some(token) = page_value(unsafe { CStr::from_ptr(value) }, c"pageToken")
        {
            return Some(token);
        }
    }
    None
}

fn rootz(url: &CStr) -> bool {
    let url = url.to_bytes();
    fixture_path(url).is_some_and(|path| path.starts_with(b"/metadata/rootz/"))
        || [b"https://rootz.so/".as_slice(), b"https://www.rootz.so/"]
            .into_iter()
            .any(|prefix| {
                url.get(..prefix.len())
                    .is_some_and(|word| word.eq_ignore_ascii_case(prefix))
            })
}

fn safe_identifier(bytes: &[u8], extra: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(byte))
}

fn member(item: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(item, key.as_ptr()) }
}

fn mime_suffix(mime: &CStr) -> Option<&'static [u8]> {
    let mime = mime.to_bytes();
    [
        (b"application/vnd.rar".as_slice(), b".rar".as_slice()),
        (b"application/x-rar-compressed", b".rar"),
        (b"application/zip", b".zip"),
        (b"application/x-7z-compressed", b".7z"),
    ]
    .into_iter()
    .find(|(kind, _)| mime.eq_ignore_ascii_case(kind))
    .map(|(_, suffix)| suffix)
}

fn merge_rootz(data: *const Json, release: &Release, metadata: &mut FileMetadata) {
    let mut exact = FileMetadata::EMPTY;
    let mut file = *release;
    let name = unsafe { json::text(data, c"fileName") };
    let mime = unsafe { json::text(data, c"mimeType") };
    if safe_name(name) && set_file_format(&mut file, name, true, mime_suffix(mime), false).is_ok() {
        file_metadata(&file, &mut exact);
    }
    let size = member(data, c"size");
    if let Some(size) = json::integer(size, 1, 9_007_199_254_740_991) {
        exact.size = size;
        exact.exact = true;
    } else {
        let value = unsafe { json::text(data, c"size") }.to_bytes();
        if !value.is_empty()
            && value.iter().all(u8::is_ascii_digit)
            && let Some(parsed) = size_value(value, true)
        {
            exact.size = parsed.bytes;
            exact.exact = parsed.exact;
        }
    }
    if exact.filename[0] != 0 || exact.size != 0 {
        if exact.size == 0 {
            exact.size = metadata.size;
            exact.exact = metadata.exact;
        }
        exact.attempted = metadata.attempted;
        exact.http_status = metadata.http_status;
        exact.effective_host = metadata.effective_host;
        exact.confidence = if exact.exact { 4 } else { metadata.confidence };
        exact.status = if exact.size == 0 {
            Status::NoSize
        } else {
            Status::Found
        };
        *metadata = exact;
    }
}

fn rootz_metadata(
    body: &CStr,
    page: &CStr,
    cancel: Option<&AtomicBool>,
    release: &Release,
    metadata: &mut FileMetadata,
    download: Option<&mut Option<CString>>,
) -> Option<()> {
    let id = parse_fields::<128>(body, ID_KEYS)
        .map(|id| text(&id).to_owned())
        .or_else(|| filename(page, 128).and_then(|id| CString::new(id).ok()))?;
    let mut token = parse_fields::<512>(body, TOKEN_KEYS).or_else(|| flight_token::<512>(body))?;
    let token_bytes = text(&token).to_bytes();
    let header = if safe_identifier(token_bytes, b"-_.+/=") {
        let mut header = Secret::<528>::EMPTY;
        let prefix = b"X-Page-Token: ";
        header.0[..prefix.len()].copy_from_slice(prefix);
        header.0[prefix.len()..prefix.len() + token_bytes.len()].copy_from_slice(token_bytes);
        Some(header)
    } else {
        None
    };
    unsafe { OPENSSL_cleanse(token.as_mut_ptr().cast(), token.len()) };
    let header = header?;
    if !safe_identifier(id.to_bytes(), b"-_") {
        return None;
    }
    let path = CString::new(
        [
            b"/api/files/download-by-short?shortId=".as_slice(),
            id.to_bytes(),
        ]
        .concat(),
    )
    .ok()?;
    let address = resolved_url(page, &path, 2048)?;
    let reply = unsafe {
        OwnedResponse::fetch(
            &address,
            FetchOptions {
                cancel,
                page_token: Some(header.text()),
                session: ptr::null_mut(),
                post: None,
                referer: None,
                sensitive: false,
            },
        )
    };
    let document = if (reply.ok || matches!(reply.status(), 404 | 410))
        && !reply.truncated()
        && !reply.challenge()
    {
        reply.body().map(Request::parse)
    } else {
        None
    };
    let data = document.as_ref().map_or(ptr::null(), |reply| {
        let data = reply.field(c"data");
        if data.is_null() {
            reply.0
        } else if unsafe { json::cJSON_IsTrue(reply.field(c"success")) } != 0 {
            data
        } else {
            ptr::null()
        }
    });
    let status = unsafe { json::text(data, c"status") };
    let removed = [b"removed".as_slice(), b"not_found", b"file_not_found"]
        .into_iter()
        .any(|value| status.to_bytes().eq_ignore_ascii_case(value));
    if removed || missing_text(status.to_bytes()) || reply.missing() {
        metadata.status = Status::Missing;
        metadata.size = 0;
        metadata.filename[0] = 0;
    } else if reply.ok && unsafe { json::cJSON_IsTrue(member(data, c"downloadAllowed")) } != 0 {
        merge_rootz(data, release, metadata);
        // The page's Download button opens the proxy route for the stored file.
        // Password-protected files need a token from the provider page instead.
        if let Some(download) = download
            && unsafe { json::cJSON_IsTrue(member(data, c"passwordProtected")) } == 0
        {
            let file = unsafe { json::text(data, c"fileId") };
            let file = if safe_identifier(file.to_bytes(), b"-_") {
                file
            } else {
                id.as_c_str()
            };
            let route = [b"/api/files/proxy-download/".as_slice(), file.to_bytes()].concat();
            *download = CString::new(route)
                .ok()
                .and_then(|route| resolved_url(page, &route, 2048));
        }
    }
    Some(())
}

/// Reads Rootz metadata and the file route its Download button opens.
pub(super) fn rootz_download(
    body: &CStr,
    page: &CStr,
    cancel: Option<&AtomicBool>,
    release: &Release,
    metadata: &mut FileMetadata,
) -> Option<CString> {
    if !rootz(page) {
        return None;
    }
    let mut download = None;
    rootz_metadata(body, page, cancel, release, metadata, Some(&mut download));
    download
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_remote_rootz_metadata(
    body: *const c_char,
    url: *const c_char,
    cancel: Option<&AtomicBool>,
    release: *const Release,
    metadata: *mut FileMetadata,
) {
    let url = unsafe { CStr::from_ptr(url) };
    if rootz(url) && !body.is_null() {
        let _ = rootz_metadata(
            unsafe { CStr::from_ptr(body) },
            url,
            cancel,
            unsafe { &*release },
            unsafe { &mut *metadata },
            None,
        );
    }
}

fn same_user(user: c_int) -> bool {
    unsafe { orbit_backend_test_mode() || user == probe_browser_user() }
}

fn endpoint(page: &CStr, link: &CStr, edition: &CStr) -> Option<CString> {
    if !public_url(Some(link), false) {
        return None;
    }
    let page = page.to_str().ok()?;
    let identity = page_identity(page)?;
    let url = link.to_str().ok()?;
    let ids = link_ids(url, page, identity.platform, identity.game_id)?;
    if ids.edition.as_bytes() != edition.to_bytes() {
        return None;
    }
    let suffix = if url.contains("&browser_type=") || url.contains("?browser_type=") {
        ""
    } else {
        "&browser_type=other"
    };
    let address = [url, suffix].concat();
    (address.len() < 2048).then(|| CString::new(address).expect("validated PSPKG URL"))
}

unsafe fn classify_target(target: &CStr, output: *mut c_char, cap: usize) -> &'static CStr {
    if let Some(route) = normalize(target, cap) {
        unsafe { write_bytes(output, cap, &route) };
        if !matches!(browser_provider(&route).to_bytes(), b"" | b"pspkg") {
            return c"";
        }
    }
    let address = target.to_bytes();
    if address.len() >= cap {
        return c"unsupported-provider";
    }
    let mut locator = Release::empty();
    set(&mut locator.source, b"pspkg");
    if browser_provider(address).is_empty()
        && unsafe { provider_capture_url(&locator, target.as_ptr()) }
    {
        unsafe { write_bytes(output, cap, address) };
        c""
    } else if external_page(address) {
        unsafe { write_bytes(output, cap, address) };
        c"external-page"
    } else {
        c"unsupported-provider"
    }
}

#[repr(C)]
struct Handoff<'a> {
    page: *const c_char,
    url: *const c_char,
    edition: *const c_char,
    session: *mut c_void,
    user: c_int,
    cancel: Option<&'a AtomicBool>,
    output: *mut c_char,
    capacity: usize,
}

/// Why a verified download.php exchange produced no provider URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unresolved {
    /// Not a verified exchange (no session or not this listing): use the public route.
    Public,
    /// PSPKG asked to slow down or the exchange failed in transit: try again.
    Retry,
    /// The link no longer exists on PSPKG.
    Missing,
    /// PSPKG answered but did not resolve it; the browser can still finish it.
    Browser,
}

fn busy(status: c_long) -> bool {
    matches!(status, 0 | 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

/// A download.php page opened with the verified session: its resolve form and
/// the moment PSPKG accepts the resolve call (it enforces the page countdown).
pub(super) struct Pending {
    address: CString,
    form: Secret<160>,
    ready: Instant,
}

fn session_options<'a>(
    handoff: &Handoff<'a>,
    referer: &'a CStr,
    post: Option<&'a CStr>,
    sensitive: bool,
) -> FetchOptions<'a, 'a> {
    FetchOptions {
        cancel: handoff.cancel,
        page_token: None,
        session: handoff.session,
        post,
        referer: Some(referer),
        sensitive,
    }
}

/// Opens download.php as the browser does: a navigation from the listing page.
unsafe fn open(handoff: &Handoff<'_>) -> Result<Pending, Unresolved> {
    if handoff.session.is_null() || handoff.user < 0 || !same_user(handoff.user) {
        return Err(Unresolved::Public);
    }
    let page = unsafe { CStr::from_ptr(handoff.page) };
    let url = unsafe { CStr::from_ptr(handoff.url) };
    let edition = unsafe { CStr::from_ptr(handoff.edition) };
    let address = endpoint(page, url, edition).ok_or(Unresolved::Public)?;
    let reply = unsafe { OwnedResponse::fetch(&address, session_options(handoff, page, None, true)) };
    if reply.challenge() {
        return Err(Unresolved::Browser);
    }
    // download.php sends a session it no longer considers verified back to the
    // listing page with a redirect; that needs the browser, not a retry.
    if (300..400).contains(&reply.status()) {
        return Err(Unresolved::Browser);
    }
    if !reply.ok || reply.truncated() {
        return Err(if matches!(reply.status(), 404 | 410) {
            Unresolved::Missing
        } else if busy(reply.status()) {
            Unresolved::Retry
        } else {
            Unresolved::Browser
        });
    }
    let body = reply.body().ok_or(Unresolved::Retry)?;
    let (mut value, delay) = resolve_form(body.to_bytes()).ok_or(Unresolved::Browser)?;
    let mut form = Secret::<160>::EMPTY;
    form.replace(value.as_bytes());
    unsafe { OPENSSL_cleanse(value.as_mut_ptr().cast(), value.len()) };
    Ok(Pending {
        address,
        form,
        ready: Instant::now() + Duration::from_millis(u64::from(delay)),
    })
}

/// Sends the page's resolve call once its countdown has elapsed.
unsafe fn finish(handoff: &Handoff<'_>, pending: Pending) -> Result<&'static CStr, Unresolved> {
    while Instant::now() < pending.ready {
        if cancelled(handoff.cancel) {
            return Err(Unresolved::Public);
        }
        thread::sleep(Duration::from_millis(100));
    }
    if cancelled(handoff.cancel) || !same_user(handoff.user) {
        return Err(Unresolved::Public);
    }
    let Pending { address, form, .. } = pending;
    let reply = unsafe {
        OwnedResponse::fetch(&address, session_options(handoff, &address, Some(form.text()), false))
    };
    if reply.challenge() {
        return Err(Unresolved::Browser);
    }
    if !reply.ok || !reply.json() || reply.truncated() {
        return Err(if busy(reply.status()) {
            Unresolved::Retry
        } else {
            // A 403 after the countdown: the listing verification has expired.
            Unresolved::Browser
        });
    }
    let body = reply.body().ok_or(Unresolved::Retry)?;
    let result = Request(unsafe {
        json::cJSON_ParseWithLengthOpts(
            body.as_ptr(),
            body.to_bytes_with_nul().len(),
            ptr::null_mut(),
            1,
        )
    });
    let target = result.text(c"url");
    if target.is_empty() || unsafe { json::cJSON_IsTrue(result.field(c"success")) } == 0 {
        // The page treats `not_verified` as an expired Turnstile gate (verify the
        // listing again) and any other failure as an elapsed wait: restart the
        // exchange with a fresh page and token.
        let error = result.text(c"error").to_bytes();
        return Err(match error {
            b"not_verified" => Unresolved::Browser,
            b"not_found" | b"missing" | b"deleted" | b"removed" => Unresolved::Missing,
            _ => Unresolved::Retry,
        });
    }
    Ok(unsafe { classify_target(target, handoff.output, handoff.capacity) })
}

unsafe fn verified(handoff: &Handoff<'_>) -> Result<&'static CStr, Unresolved> {
    let pending = unsafe { open(handoff) }?;
    unsafe { finish(handoff, pending) }
}

/// One download.php route to resolve with the verified PSPKG session.
pub(super) struct Route<'a> {
    pub(super) link: &'a PspkgLink,
    pub(super) output: &'a mut [c_char],
    pub(super) result: Option<Result<&'static CStr, Unresolved>>,
}

/// Resolves several download.php routes within one listing verification.
/// PSPKG's gate lasts about two minutes and each route has its own countdown,
/// so the pages are opened back to back, the countdown is awaited once, and
/// then every resolve call is sent. Routes PSPKG asked to retry are repeated.
pub(super) unsafe fn verified_batch(
    page: &CStr,
    routes: &mut [Route<'_>],
    session: *mut c_void,
    user: c_int,
    cancel: Option<&AtomicBool>,
) {
    const ATTEMPTS: usize = 3;
    for attempt in 0..ATTEMPTS {
        let mut pending = Vec::new();
        for (index, route) in routes.iter_mut().enumerate() {
            if !matches!(route.result, None | Some(Err(Unresolved::Retry))) {
                continue;
            }
            if cancelled(cancel) {
                return;
            }
            if !route.link.intermediate {
                route.result = Some(Err(Unresolved::Public));
                continue;
            }
            route.output[0] = 0;
            let handoff = Handoff {
                page: page.as_ptr(),
                url: route.link.url.as_ptr(),
                edition: route.link.edition_id.as_ptr(),
                session,
                user,
                cancel,
                output: route.output.as_mut_ptr(),
                capacity: route.output.len(),
            };
            match unsafe { open(&handoff) } {
                Ok(opened) => pending.push((index, opened)),
                Err(reason) => route.result = Some(Err(reason)),
            }
        }
        for (index, opened) in pending {
            let route = &mut routes[index];
            let handoff = Handoff {
                page: page.as_ptr(),
                url: route.link.url.as_ptr(),
                edition: route.link.edition_id.as_ptr(),
                session,
                user,
                cancel,
                output: route.output.as_mut_ptr(),
                capacity: route.output.len(),
            };
            route.result = Some(unsafe { finish(&handoff, opened) });
        }
        if !routes.iter().any(|route| matches!(route.result, Some(Err(Unresolved::Retry))))
            || attempt + 1 == ATTEMPTS
        {
            break;
        }
        let pause = Instant::now() + Duration::from_secs(3);
        while Instant::now() < pause {
            if cancelled(cancel) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_verified_provider(
    page: *const c_char,
    link: *const PspkgLink,
    session: *mut c_void,
    user: c_int,
    cancel: Option<&AtomicBool>,
    output: *mut c_char,
    capacity: usize,
) -> *const c_char {
    let Some(link) = (unsafe { link.as_ref() }).filter(|link| link.intermediate) else {
        return ptr::null();
    };
    let handoff = Handoff {
        page,
        url: link.url.as_ptr(),
        edition: link.edition_id.as_ptr(),
        session,
        user,
        cancel,
        output,
        capacity,
    };
    unsafe { verified(&handoff) }.map_or(ptr::null(), CStr::as_ptr)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignments_keep_quotes_and_the_exact_value_boundary() {
        assert_eq!(
            assignment(b"\" : \"token-123\""),
            Some(b"token-123".as_slice())
        );
        assert_eq!(assignment(b" = 'file_id';"), Some(b"file_id".as_slice()));
        assert_eq!(assignment(b" = unsupported"), None);
        assert_eq!(assignment(b" = ''"), None);
        assert!(!safe_identifier(b"key\r\nX-Injected", b"-_.+/="));
    }
}
