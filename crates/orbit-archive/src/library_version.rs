use std::cmp::Ordering;

use crate::pspkg::{compare_versions, title_id_offset};

pub fn numeric(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() < 32
        && value
            .split(|&byte| byte == b'.')
            .all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
}

#[derive(Debug)]
pub struct Evidence<'a> {
    pub installed_edition: &'a [u8],
    pub installed_title: &'a [u8],
    pub title_id: &'a [u8],
    pub title: &'a [u8],
    pub edition: &'a [u8],
    pub label: &'a [u8],
    pub filename: &'a [u8],
    pub reported: &'a [u8],
}

fn title_ids_agree(mut text: &[u8], id: &[u8]) -> bool {
    while let Some(index) = title_id_offset(text) {
        if !id
            .get(..9)
            .is_some_and(|id| text[index..index + 9].eq_ignore_ascii_case(id))
        {
            return false;
        }
        text = &text[index + 9..];
    }
    true
}

fn contains_term(value: &[u8], term: &[u8]) -> bool {
    value.windows(term.len()).enumerate().any(|(index, part)| {
        part.eq_ignore_ascii_case(term)
            && (index == 0 || !value[index - 1].is_ascii_alphanumeric())
            && !value
                .get(index + term.len())
                .is_some_and(u8::is_ascii_alphanumeric)
    })
}

fn editions_agree(evidence: &Evidence<'_>) -> bool {
    if !evidence
        .installed_edition
        .eq_ignore_ascii_case(evidence.edition)
        || (evidence.installed_edition.is_empty()
            && !evidence
                .installed_title
                .eq_ignore_ascii_case(evidence.title))
    {
        return false;
    }
    let editions: &[&[u8]] = &[
        b"deluxe",
        b"ultimate",
        b"standard",
        b"premium",
        b"definitive",
        b"complete edition",
        b"goty",
        b"game of the year",
        b"collector",
        b"anniversary",
        b"gold edition",
    ];
    editions.iter().all(|term| {
        ![evidence.label, evidence.filename, evidence.title]
            .into_iter()
            .any(|value| contains_term(value, term))
            || [evidence.installed_edition, evidence.installed_title]
                .into_iter()
                .any(|value| contains_term(value, term))
    })
}

fn marked_version<'a>(text: &'a [u8], found: &mut Option<&'a [u8]>) -> Option<()> {
    for (index, &byte) in text.iter().enumerate() {
        if !matches!(byte, b'v' | b'V')
            || (index > 0 && text[index - 1].is_ascii_alphanumeric())
            || !text.get(index + 1).is_some_and(u8::is_ascii_digit)
        {
            continue;
        }
        let start = index + 1;
        let mut end = start;
        loop {
            end += text[end..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if text.get(end) != Some(&b'.')
                || !text.get(end + 1).is_some_and(u8::is_ascii_digit)
                || text[end..].eq_ignore_ascii_case(b".7z")
            {
                break;
            }
            end += 1;
        }
        let version = &text[start..end];
        if version.len() >= 32
            || text.get(end).is_some_and(u8::is_ascii_alphanumeric)
            || found.is_some_and(|previous| compare_versions(previous, version) != Ordering::Equal)
        {
            return None;
        }
        *found = Some(version);
    }
    Some(())
}

/// A release's title and edition must agree with the installed game, and its
/// explicit versions must agree with one another.
pub fn matched_version<'a>(evidence: &Evidence<'a>) -> Option<&'a str> {
    if !editions_agree(evidence)
        || ![evidence.filename, evidence.label, evidence.edition]
            .into_iter()
            .all(|value| title_ids_agree(value, evidence.title_id))
    {
        return None;
    }
    let mut version = None;
    if !evidence.reported.is_empty() {
        let reported = if evidence.reported.starts_with(b"v") || evidence.reported.starts_with(b"V")
        {
            &evidence.reported[1..]
        } else {
            evidence.reported
        };
        if !numeric(reported) {
            return None;
        }
        version = Some(reported);
    }
    for source in [evidence.filename, evidence.label, evidence.edition] {
        marked_version(source, &mut version)?;
    }
    std::str::from_utf8(version?).ok()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn library_numeric_version(version: *const std::ffi::c_char) -> bool {
    !version.is_null() && numeric(unsafe { std::ffi::CStr::from_ptr(version) }.to_bytes())
}
