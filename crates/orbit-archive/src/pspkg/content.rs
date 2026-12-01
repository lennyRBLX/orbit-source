use std::ffi::{CStr, c_char};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
    Unknown,
    Game,
    AddOn,
}

impl ContentKind {
    pub(crate) fn name(self) -> &'static CStr {
        match self {
            Self::Unknown => c"",
            Self::Game => c"game",
            Self::AddOn => c"addon",
        }
    }
}

fn contains(text: &[u8], term: &[u8]) -> bool {
    text.windows(term.len())
        .any(|part| part.eq_ignore_ascii_case(term))
}

fn named_term(text: &[u8], term: &[u8], addon: bool) -> bool {
    text.windows(term.len()).enumerate().any(|(index, part)| {
        if !part.eq_ignore_ascii_case(term)
            || (index != 0 && text[index - 1].is_ascii_alphanumeric())
        {
            return false;
        }
        let next = text.get(index + term.len()).copied().unwrap_or(0);
        if addon {
            // A numbered update marker still classifies the file as an add-on.
            !next.is_ascii_alphabetic()
        } else {
            !next.is_ascii_alphanumeric() && next != b'.'
        }
    })
}

pub(crate) fn named_kind(text: &[u8]) -> ContentKind {
    // A bundle that explicitly includes the game can also include updates or DLC.
    if [b"game +".as_slice(), b"game+", b"game with "]
        .iter()
        .any(|term| contains(text, term))
    {
        return ContentKind::Game;
    }
    let extras: &[&[u8]] = &[
        b"dlc",
        b"dlcs",
        b"add-on",
        b"add-ons",
        b"addon",
        b"addons",
        b"backport",
        b"backports",
        b"update",
        b"updates",
        b"patch",
        b"patches",
        b"expansion",
        b"expansions",
        b"unlocker",
    ];
    if extras.iter().any(|term| named_term(text, term, true))
        || ["تحديث", "إضافات", "الاضافات"]
            .iter()
            .any(|term| contains(text, term.as_bytes()))
    {
        return ContentKind::AddOn;
    }
    if named_term(text, b"game", false)
        || named_term(text, b"base", false)
        || ["اللعبة", "العبة"]
            .iter()
            .any(|term| contains(text, term.as_bytes()))
    {
        return ContentKind::Game;
    }
    ContentKind::Unknown
}

/// Classify a PSPKG choice using the file labels before the enclosing group and edition.
pub fn content_kind(label: &[u8], filename: &[u8], group: &[u8], edition: &[u8]) -> ContentKind {
    let label = named_kind(label);
    let file = named_kind(filename);
    if label == ContentKind::AddOn || file == ContentKind::AddOn {
        return ContentKind::AddOn;
    }
    for context in [group, edition] {
        let kind = named_kind(context);
        if kind != ContentKind::Unknown {
            return kind;
        }
    }
    if label == ContentKind::Unknown {
        file
    } else {
        label
    }
}

unsafe fn optional_text<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        b""
    } else {
        unsafe { CStr::from_ptr(text) }.to_bytes()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_named_kind(text: *const c_char) -> *const c_char {
    named_kind(unsafe { optional_text(text) }).name().as_ptr()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_content_kind(
    label: *const c_char,
    filename: *const c_char,
    group: *const c_char,
    edition: *const c_char,
) -> *const c_char {
    unsafe {
        content_kind(
            optional_text(label),
            optional_text(filename),
            optional_text(group),
            optional_text(edition),
        )
    }
    .name()
    .as_ptr()
}
