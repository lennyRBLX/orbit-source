//! Scoped provider exchanges for Rootz metadata and PSPKG verification.
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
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
    }
    Some(())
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

unsafe fn verified(handoff: &Handoff<'_>) -> Option<&'static CStr> {
    if handoff.session.is_null() || handoff.user < 0 || !same_user(handoff.user) {
        return None;
    }
    let page = unsafe { CStr::from_ptr(handoff.page) };
    let url = unsafe { CStr::from_ptr(handoff.url) };
    let edition = unsafe { CStr::from_ptr(handoff.edition) };
    let address = endpoint(page, url, edition)?;
    let options = |referer, post, sensitive| FetchOptions {
        cancel: handoff.cancel,
        page_token: None,
        session: handoff.session,
        post,
        referer: Some(referer),
        sensitive,
    };
    let mut form = Secret::<160>::EMPTY;
    let mut delay = {
        let reply = unsafe { OwnedResponse::fetch(&address, options(page, None, true)) };
        if !reply.ok || reply.truncated() || reply.challenge() {
            return None;
        }
        let (mut value, delay) = resolve_form(reply.body()?.to_bytes())?;
        form.replace(value.as_bytes());
        unsafe { OPENSSL_cleanse(value.as_mut_ptr().cast(), value.len()) };
        delay
    };
    while delay != 0 && !cancelled(handoff.cancel) {
        let step = delay.min(100);
        thread::sleep(Duration::from_millis(u64::from(step)));
        delay -= step;
    }
    if cancelled(handoff.cancel) || !same_user(handoff.user) {
        return None;
    }
    let reply =
        unsafe { OwnedResponse::fetch(&address, options(&address, Some(form.text()), false)) };
    drop(form);
    if !reply.ok || !reply.json() || reply.truncated() || reply.challenge() {
        return None;
    }
    let body = reply.body()?;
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
        return None;
    }
    Some(unsafe { classify_target(target, handoff.output, handoff.capacity) })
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
