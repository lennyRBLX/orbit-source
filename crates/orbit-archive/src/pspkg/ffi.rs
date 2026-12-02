use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use super::*;

// Plain native data: arrays and scalars only, safe to copy.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct PspkgLink {
    pub(crate) edition_id: [c_char; 13],
    pub(crate) link_id: [c_char; 13],
    pub(crate) url: [c_char; 2048],
    pub(crate) provider: [c_char; 256],
    pub(crate) label: [c_char; 128],
    pub(crate) edition: [c_char; 128],
    pub(crate) title_id: [c_char; 16],
    pub(crate) version: [c_char; 32],
    pub(crate) region: [c_char; 32],
    pub(crate) format: [c_char; 24],
    pub(crate) compression: [c_char; 16],
    pub(crate) game_name: [c_char; 128],
    pub(crate) patch_version: [c_char; 32],
    pub(crate) patch_title_id: [c_char; 10],
    pub(crate) patch_region: [c_char; 5],
    pub(crate) group: [c_char; 128],
    pub(crate) filename: [c_char; 160],
    pub(crate) archive_password: [c_char; 129],
    pub(crate) content_kind: [c_char; 8],
    pub(crate) reason: [c_char; 32],
    pub(crate) option_id: [c_char; 24],
    pub(crate) size: i64,
    pub(crate) torbox_size: i64,
    pub(crate) torbox_cached_revision: u32,
    pub(crate) mirror_of: u16,
    pub(crate) intermediate: bool,
    pub(crate) external_page: bool,
    pub(crate) size_exact: bool,
    pub(crate) archive_requires_login: bool,
}

unsafe fn input<'a>(value: *const c_char) -> Option<&'a CStr> {
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
}

unsafe fn text<'a>(value: *const c_char) -> Option<&'a str> {
    unsafe { input(value) }?.to_str().ok()
}

unsafe fn bytes<'a>(value: *const c_char) -> &'a [u8] {
    unsafe { input(value) }.map_or(&[], CStr::to_bytes)
}

unsafe fn write(output: *mut c_char, cap: usize, bytes: &[u8]) -> bool {
    if output.is_null() || cap == 0 {
        return false;
    }
    let length = bytes.len().min(cap - 1);
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), output.cast(), length);
        *output.add(length) = 0;
    }
    bytes.len() < cap
}

fn field<const N: usize>(output: &mut [c_char; N], bytes: &[u8]) {
    unsafe { write(output.as_mut_ptr(), N, bytes) };
}

#[unsafe(no_mangle)]
extern "C" fn pspkg_enable_test_origin() {
    allow_fixture_origin();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_download_page(
    game: *const c_char,
    output: *mut c_char,
    cap: usize,
) -> bool {
    unsafe { text(game) }
        .and_then(download_page)
        .is_some_and(|page| unsafe { write(output, cap, page.as_bytes()) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_page_matches(game: *const c_char, page: *const c_char) -> bool {
    unsafe { text(game).zip(text(page)) }.is_some_and(|(game, page)| page_matches(game, page))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_page_identity(
    page: *const c_char,
    platform: *mut c_char,
    platform_cap: usize,
    game: *mut c_char,
    game_cap: usize,
) -> bool {
    let Some(page) = unsafe { text(page) }.and_then(page_identity) else {
        return false;
    };
    if platform_cap <= page.platform.len() || game_cap <= page.game_id.len() {
        return false;
    }
    unsafe {
        write(platform, platform_cap, page.platform.as_bytes())
            && write(game, game_cap, page.game_id.as_bytes())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_page_redirect(page: *const c_char, redirect: *const c_char) -> bool {
    unsafe { text(page).zip(text(redirect)) }
        .is_some_and(|(page, redirect)| page_redirect(page, redirect))
}

unsafe fn identify<'a>(
    url: *const c_char,
    page: *const c_char,
    platform: *const c_char,
    game: *const c_char,
) -> Option<LinkIds<'a>> {
    unsafe { link_ids(text(url)?, text(page)?, text(platform)?, text(game)?) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_link_ids(
    url: *const c_char,
    page: *const c_char,
    platform: *const c_char,
    game: *const c_char,
    edition: *mut c_char,
    link: *mut c_char,
) -> bool {
    unsafe { identify(url, page, platform, game) }.is_some_and(|ids| unsafe {
        write(edition, 13, ids.edition.as_bytes()) && write(link, 13, ids.link.as_bytes())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_link_matches(
    url: *const c_char,
    page: *const c_char,
    platform: *const c_char,
    game: *const c_char,
    edition: *const c_char,
) -> bool {
    unsafe { identify(url, page, platform, game).zip(text(edition)) }
        .is_some_and(|(ids, edition)| ids.edition == edition)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_resolve_form(
    html: *const c_char,
    form: *mut c_char,
    cap: usize,
    wait: *mut u32,
) -> bool {
    let Some((value, delay)) = resolve_form(unsafe { bytes(html) }) else {
        return false;
    };
    if wait.is_null() || !unsafe { write(form, cap, value.as_bytes()) } {
        return false;
    }
    unsafe { *wait = delay };
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_title_id(original: *const c_char) -> *const c_char {
    title_id_offset(unsafe { bytes(original) })
        .map_or(ptr::null(), |index| unsafe { original.add(index) })
}

unsafe fn read_version(
    edition: *const c_char,
    file: *const c_char,
    display: bool,
    out: *mut c_char,
    cap: usize,
) {
    let found = unsafe { version(bytes(edition), bytes(file), display, cap) }.unwrap_or_default();
    unsafe { write(out, cap, found.as_bytes()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_version(
    edition: *const c_char,
    file: *const c_char,
    out: *mut c_char,
    cap: usize,
) {
    unsafe { read_version(edition, file, false, out, cap) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_display_version(
    edition: *const c_char,
    file: *const c_char,
    out: *mut c_char,
    cap: usize,
) {
    unsafe { read_version(edition, file, true, out, cap) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_compare_versions(a: *const c_char, b: *const c_char) -> c_int {
    unsafe { compare_versions(bytes(a), bytes(b)) as c_int }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pspkg_patch_matches(
    version: *const c_char,
    patch: *const c_char,
    ps5: bool,
) -> bool {
    unsafe { patch_matches(bytes(version), bytes(patch), ps5) }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn pspkg_scan_links(
    data: *const u8,
    len: usize,
    platform: *const c_char,
    game: *const c_char,
    links: *mut PspkgLink,
    count: *mut usize,
    cap: usize,
) {
    if data.is_null() || count.is_null() || links.is_null() || len == 0 {
        return;
    }
    let Some((platform, game)) = (unsafe { text(platform).zip(text(game)) }) else {
        return;
    };
    let mut length = unsafe { *count };
    let capacity = cap.min(LINK_LIMIT);
    if length >= capacity {
        return;
    }
    // Only the first count elements are initialized by the caller.
    let existing = unsafe { std::slice::from_raw_parts(links, length) };
    let ctext = |slot: &[c_char; 13]| {
        slot.iter()
            .take_while(|&&byte| byte != 0)
            .map(|&byte| char::from(byte as u8))
            .collect()
    };
    let mut listing: Vec<_> = existing
        .iter()
        .map(|slot| CapturedLink {
            edition: ctext(&slot.edition_id),
            id: ctext(&slot.link_id),
            url: String::new(),
        })
        .collect();
    let data = unsafe { std::slice::from_raw_parts(data, len) };
    append_with_limit(data, platform, game, &mut listing, capacity);
    for link in listing.into_iter().skip(length) {
        let mut slot: PspkgLink = unsafe { std::mem::zeroed() };
        field(&mut slot.edition_id, link.edition.as_bytes());
        field(&mut slot.link_id, link.id.as_bytes());
        field(&mut slot.url, link.url.as_bytes());
        field(&mut slot.label, b"PSPKG");
        slot.intermediate = true;
        unsafe { links.add(length).write(slot) };
        length += 1;
    }
    unsafe { *count = length };
}
