//! Status classification for bounded provider responses and HTML.
use std::ffi::{CStr, c_char, c_long};

use crate::pspkg::fixture_origin_allowed;

use super::{
    http_response::Request,
    release::text,
    remote_capture::cancelled,
    remote_fetch::Response,
    remote_html::{Html, find, page_size, word},
    remote_markup as markup,
    remote_metadata::FileMetadata,
    remote_url::{browser_provider, remote_archive_url},
};

fn visible(source: &[u8], capacity: usize) -> Vec<u8> {
    let mut output = vec![0; capacity];
    markup::visible_bytes(source, &mut output);
    output.truncate(
        output
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(output.len()),
    );
    output
}

fn status_phrase(text: &[u8], phrase: &[u8]) -> bool {
    text.windows(phrase.len()).enumerate().any(|(at, value)| {
        (at == 0 || !text[at - 1].is_ascii_alphanumeric())
            && value.iter().zip(phrase).all(|(&a, &b)| {
                if b == b' ' {
                    matches!(a, b'\t'..=b'\r' | b' ')
                } else {
                    a.to_ascii_lowercase() == b
                }
            })
            && {
                let end = at + phrase.len();
                text.get(end).is_none_or(|byte| {
                    !byte.is_ascii_alphanumeric()
                        && (*byte != b'.'
                            || text
                                .get(end + 1)
                                .is_none_or(|next| !next.is_ascii_alphanumeric()))
                })
            }
    })
}

pub(super) fn missing_text(text: &[u8]) -> bool {
    text.split(|&byte| byte == b'\n').any(|line| {
        [b"deleted".as_slice(), b"deleted.", b"deleted!"]
            .iter()
            .any(|word| line.eq_ignore_ascii_case(word))
    }) || [
        b"file not found".as_slice(),
        b"file missing",
        b"file is missing",
        b"file removed",
        b"file was removed",
        b"file has been removed",
        b"file deleted",
        b"file was deleted",
        b"file has been deleted",
        b"file does not exist",
        b"file doesn't exist",
        b"file is no longer available",
        b"this item is no longer available",
        b"status: deleted",
        b"no such key",
    ]
    .iter()
    .any(|phrase| status_phrase(text, phrase))
}

fn page_challenge(body: &[u8]) -> bool {
    [
        b"_cf_chl_opt".as_slice(),
        b"<title>just a moment",
        b"<title>attention required",
    ]
    .iter()
    .any(|pattern| find(body, pattern).is_some())
}

pub(super) fn challenge(response: &Response<'_>) -> bool {
    response.capture.challenge
        || response
            .body()
            .is_some_and(|body| page_challenge(body.to_bytes()))
}

fn download_controls(html: &Html<'_>) -> bool {
    let mut cursor = 0;
    while let Some(tag) = html.next(&mut cursor) {
        let anchor = tag.is(b"a");
        let input = tag.is(b"input");
        if !anchor && !input && !tag.is(b"button") {
            continue;
        }
        if tag.present_attribute::<160>(c"hidden").0
            || tag.present_attribute::<160>(c"disabled").0
            || text(&tag.attribute::<160>(c"aria-disabled"))
                .to_bytes()
                .eq_ignore_ascii_case(b"true")
        {
            continue;
        }
        if anchor {
            let href = tag.attribute::<2048>(c"href");
            if href[0] == 0 || (text(&href) == c"#" && tag.attribute::<160>(c"onclick")[0] == 0) {
                continue;
            }
            if tag.present_attribute::<160>(c"download").0 {
                return true;
            }
        }
        let label = if input {
            let input_type = tag.attribute::<160>(c"type");
            let input_type = text(&input_type).to_bytes();
            if !(input_type.eq_ignore_ascii_case(b"submit")
                || input_type.eq_ignore_ascii_case(b"button"))
            {
                continue;
            }
            tag.attribute::<160>(c"value")
        } else {
            tag.body::<160>()
        };
        if word(text(&label).to_bytes(), b"download")
            || [c"aria-label", c"title"]
                .iter()
                .any(|key| word(text(&tag.attribute::<160>(key)).to_bytes(), b"download"))
        {
            return true;
        }
    }
    false
}

fn page_missing(body: &CStr, visible_bytes: &[u8], json: bool, buzzheavier: bool) -> bool {
    let capacity = visible_bytes.len() + 1;
    let html = Html(body);
    let missing = if json {
        let json = Request::parse(body);
        [c"status", c"message", c"error", c"detail"]
            .iter()
            .any(|key| missing_text(&visible(json.text(key).to_bytes(), capacity)))
    } else {
        let body = visible(visible_bytes, capacity);
        if buzzheavier && status_phrase(&body, b"try recovering this file") {
            return true;
        }
        let mut cursor = 0;
        let mut standalone = missing_text(&body);
        while let Some(tag) = html.next(&mut cursor) {
            if (tag.is(b"h1") || tag.is(b"title"))
                && text(&tag.body::<128>())
                    .to_bytes()
                    .eq_ignore_ascii_case(b"deleted")
            {
                return !download_controls(&html);
            }
            if !standalone
                && let Some(segment) = tag.next_text().filter(|segment| segment.len() < 127)
            {
                standalone = visible(segment, 16).eq_ignore_ascii_case(b"deleted");
            }
        }
        standalone
    };
    if !missing || download_controls(&html) {
        return false;
    }
    let mut file = FileMetadata::EMPTY;
    page_size(&html, None, b"", buzzheavier, &mut file);
    file.confidence == 0
}

pub(super) fn missing(response: &Response<'_>) -> bool {
    if cancelled(response.cancel) || challenge(response) {
        return false;
    }
    if matches!(response.status, 404 | 410) {
        return true;
    }
    let Some(body) = response.body() else {
        return false;
    };
    let bytes = response.captured_bytes();
    if bytes.is_empty() || response.capture.truncated || response.code != 0 {
        return false;
    }
    let buzzheavier = text(&response.effective_host)
        .to_bytes()
        .eq_ignore_ascii_case(b"buzzheavier.com")
        || (fixture_origin_allowed()
            && browser_provider(text(&response.url).to_bytes()) == c"buzzheavier");
    if response.status == 200 || (buzzheavier && response.status == 403) {
        return page_missing(body, bytes, response.capture.json, buzzheavier);
    }
    if !matches!(response.status, 401 | 403)
        || !unsafe { remote_archive_url(response.url.as_ptr()) }
    {
        return false;
    }
    status_phrase(
        &visible(bytes, bytes.len() + 1),
        b"the item is not available due to issues with the item's content",
    )
}

pub(super) fn archive_login(response: &Response<'_>) -> bool {
    (unsafe { remote_archive_url(response.url.as_ptr()) })
        && !challenge(response)
        && (matches!(response.status, 401 | 403)
            || (response.status == 200
                && !response.capture.truncated
                && response.body().is_some_and(|body| {
                    find(body.to_bytes(), b"you must log in to view this content").is_some()
                })))
}

pub(super) fn interactive(response: &Response<'_>) -> bool {
    if response.status == 401 {
        return true;
    }
    let body = response.captured_bytes();
    if body.is_empty() {
        return false;
    }
    let normalized = visible(body, body.len() + 1);
    [
        b"Awaiting verification".as_slice(),
        b"verify you are human",
        b"complete the captcha",
        b"verification required",
        b"login required",
        b"sign in to download",
        b"log in to download",
        b"please wait before downloading",
    ]
    .iter()
    .any(|phrase| find(&normalized, phrase).is_some())
        || (find(body, b"type=\"password\"").is_some()
            && (find(&normalized, b"log in").is_some() || find(&normalized, b"sign in").is_some()))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_download_html_missing(
    status: c_long,
    html: *const c_char,
    challenge: bool,
) -> bool {
    let html = (!html.is_null()).then(|| unsafe { CStr::from_ptr(html) });
    if challenge || html.is_some_and(|body| page_challenge(body.to_bytes())) {
        return false;
    }
    matches!(status, 404 | 410)
        || (status == 200
            && html.is_some_and(|body| {
                !body.is_empty() && page_missing(body, body.to_bytes(), false, false)
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_status_requires_a_word_or_standalone_statement() {
        assert!(missing_text(b"deleted!"));
        assert!(missing_text(b"File\nnot found."));
        assert!(!missing_text(b"deleted-backup.zip"));
        assert!(!missing_text(b"file not found.pkg"));
        assert!(!missing_text(b"undeleted backup"));
    }
}
