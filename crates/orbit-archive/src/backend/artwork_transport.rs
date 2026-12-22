use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    mem::{ManuallyDrop, size_of},
    ptr, slice,
};

use super::super::{
    release::text,
    transfer_curl::{ArtworkRequest, ArtworkTransport},
};
use super::{Key, Mode, should_stop};

const MAX_BYTES: usize = 12 * 1024 * 1024;
const LOCATED_URL: usize = 2300;
const HEADER: usize = size_of::<RawBody>();

unsafe extern "C" {
    fn orbit_art_fixture_origin() -> *const c_char;
    fn orbit_art_user_agent() -> *const c_char;
    fn orbit_art_fallback_icon(size: *mut usize) -> *const u8;
    fn remote_patch_icon(term: *const c_char, ps5: bool, out: *mut c_char, cap: usize) -> bool;
    fn remote_patch_latest_version(id: *const c_char, ps5: bool, out: *mut c_char) -> bool;
}

#[repr(C)]
struct RawBody {
    length: usize,
    capacity: usize,
}

#[derive(Default)]
pub(super) struct Body(Vec<u8>);

impl Body {
    fn append(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let offset = self.0.len();
        let Some(required) = offset.max(HEADER).checked_add(bytes.len()) else {
            return false;
        };
        if required > HEADER + MAX_BYTES {
            return false;
        }
        let capacity = self.capacity();
        if required > capacity {
            let target = capacity
                .saturating_add(capacity / 2)
                .clamp(required, HEADER + MAX_BYTES);
            if self.0.try_reserve_exact(target - offset).is_err()
                && (target == required || self.0.try_reserve_exact(required - offset).is_err())
            {
                return false;
            }
        }
        if offset == 0 {
            self.0.resize(HEADER, 0);
        }
        self.0.extend_from_slice(bytes);
        true
    }

    pub(super) fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.0.get(HEADER..).unwrap_or_default()
    }

    pub(super) fn into_raw(self) -> *mut u8 {
        let mut bytes = ManuallyDrop::new(self.0);
        let base = bytes.as_mut_ptr();
        let header = RawBody {
            length: bytes.len(),
            capacity: bytes.capacity(),
        };
        // The native response owns the data pointer and releases this allocation by its header.
        unsafe {
            base.cast::<RawBody>().write_unaligned(header);
            base.add(HEADER)
        }
    }

    /// Recover the allocation handed to the native HTTP response exactly once.
    pub(super) unsafe fn recover(data: *mut u8) -> Self {
        let base = unsafe { data.sub(HEADER) };
        let raw = unsafe { base.cast::<RawBody>().read_unaligned() };
        Self(unsafe { Vec::from_raw_parts(base, raw.length, raw.capacity) })
    }
}

pub(super) struct Image {
    pub(super) body: Body,
    pub(super) mime: &'static CStr,
}

impl Image {
    pub(super) fn from_bytes(bytes: &[u8], mime: &'static CStr) -> Option<Self> {
        let mut body = Body::default();
        (body.append(bytes) && !bytes.is_empty()).then_some(Self { body, mime })
    }
}

struct Download<'a> {
    key: &'a Key,
    body: Body,
}

unsafe extern "C" fn collect(
    data: *mut c_char,
    unit: usize,
    count: usize,
    context: *mut c_void,
) -> usize {
    let Some(size) = unit.checked_mul(count) else {
        return 0;
    };
    if size == 0 || size > MAX_BYTES {
        return 0;
    }
    let bytes = unsafe { slice::from_raw_parts(data.cast::<u8>(), size) };
    let download = unsafe { &mut *context.cast::<Download<'_>>() };
    if download.body.append(bytes) { size } else { 0 }
}

unsafe extern "C" fn progress(context: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    let download = unsafe { &*context.cast::<Download<'_>>() };
    c_int::from(should_stop(download.key))
}

fn sniff(data: &[u8], browser: bool) -> Option<&'static CStr> {
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return Some(c"image/webp");
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(c"image/png");
    }
    if data.starts_with(b"\xff\xd8\xff") {
        return Some(c"image/jpeg");
    }
    if !browser {
        return None;
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some(c"image/gif");
    }
    if data.get(4..8) == Some(b"ftyp") {
        let end =
            u32::from_be_bytes(data[..4].try_into().expect("ftyp header has a size")) as usize;
        if (16..=data.len()).contains(&end)
            && (matches!(&data[8..12], b"avif" | b"avis")
                || data[16..end.min(128)]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|brand| matches!(brand, b"avif" | b"avis")))
        {
            return Some(c"image/avif");
        }
    }
    None
}

fn resolve_url(source: &CStr, patch: bool, local: bool) -> Option<(CString, &'static CStr)> {
    let mut located = [0; LOCATED_URL];
    let source = if patch {
        if source.count_bytes() <= 10 {
            return None;
        }
        let term = unsafe { source.as_ptr().add(10) };
        if !unsafe {
            remote_patch_icon(
                term,
                source.to_bytes()[6..].starts_with(b"ps5:"),
                located.as_mut_ptr(),
                located.len(),
            )
        } {
            return None;
        }
        text(&located)
    } else {
        source
    };
    if local {
        return Some((source.to_owned(), c"http"));
    }

    let fixture = unsafe { orbit_art_fixture_origin() };
    if !fixture.is_null() {
        let fixture = unsafe { CStr::from_ptr(fixture) };
        if !fixture.is_empty() {
            let original = source.to_bytes();
            let path = original
                .get(8..)
                .and_then(|rest| rest.iter().position(|&byte| byte == b'/'))
                .map_or(b"/".as_slice(), |index| &original[index + 8..]);
            let mut rewritten = fixture.to_bytes().to_vec();
            rewritten.extend_from_slice(path);
            rewritten.truncate(LOCATED_URL - 1);
            return CString::new(rewritten).ok().map(|url| (url, c"http"));
        }
    }
    Some((source.to_owned(), c"https"))
}

fn fetch(transport: &mut ArtworkTransport, source: &CStr, mode: Mode, key: &Key) -> Option<Image> {
    let patch = source.to_bytes().starts_with(b"patch:");
    let local = source.to_bytes().starts_with(b"http://127.0.0.1:");
    let (url, protocols) = resolve_url(source, patch, local)?;
    let agent = unsafe { CStr::from_ptr(orbit_art_user_agent()) };
    let options = ArtworkRequest {
        url: &url,
        protocols,
        agent,
        local,
        redirects: !patch && !local && mode != Mode::TextLogo,
        limit: MAX_BYTES as i64,
    };
    let mut download = Download {
        key,
        body: Body::default(),
    };
    if !unsafe {
        transport.fetch(
            options,
            collect,
            progress,
            ptr::from_mut(&mut download).cast(),
        )
    } {
        return None;
    }
    let mime = sniff(
        download.body.bytes(),
        matches!(mode, Mode::Browser | Mode::TextLogo),
    )?;
    if mode == Mode::TextLogo && mime != c"image/png" && mime != c"image/webp" {
        return None;
    }
    Some(Image {
        body: download.body,
        mime,
    })
}

fn version(source: &CStr) -> Option<Image> {
    let mut version = [0; 32];
    if !unsafe {
        remote_patch_latest_version(
            source.as_ptr(),
            source.to_bytes().starts_with(b"PPSA"),
            version.as_mut_ptr(),
        )
    } {
        return None;
    }
    Image::from_bytes(text(&version).to_bytes_with_nul(), c"text/plain")
}

fn fallback() -> Option<Image> {
    let mut size = 0;
    let bytes = unsafe { orbit_art_fallback_icon(&mut size) };
    if bytes.is_null() || size == 0 || size > MAX_BYTES {
        return None;
    }
    Image::from_bytes(unsafe { slice::from_raw_parts(bytes, size) }, c"image/png")
}

pub(super) fn execute(
    transport: &mut ArtworkTransport,
    candidates: &[CString],
    mode: Mode,
    key: &Key,
) -> Option<Image> {
    if mode == Mode::Version {
        return version(candidates.first()?);
    }
    for source in candidates {
        if should_stop(key) {
            return None;
        }
        if let Some(image) = fetch(transport, source, mode, key) {
            return Some(image);
        }
    }
    if mode == Mode::NativeFallback && !should_stop(key) {
        fallback()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_browser_only_formats_by_signature() {
        assert_eq!(sniff(b"GIF89a", true), Some(c"image/gif"));
        assert_eq!(sniff(b"GIF89a", false), None);
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n", false), Some(c"image/png"));
        assert_eq!(sniff(b"RIFFxxxxWEBP", false), Some(c"image/webp"));
        assert_eq!(
            sniff(b"\x00\x00\x00\x14ftypmif1xxxxavis", true),
            Some(c"image/avif")
        );
        assert_eq!(sniff(b"\x00\x00\x00\x15ftypmif1xxxxavis", true), None);
        assert_eq!(sniff(b"<svg onload=alert(1)>", true), None);

        // Fragmented input grows in bounded steps. An oversized tail must
        // leave the exact-limit payload and the handoff header intact.
        let mut body = Body::default();
        let chunk = [42u8; 4096];
        let mut grows = 0;
        for _ in 0..MAX_BYTES / chunk.len() {
            let old = body.capacity();
            assert!(body.append(&chunk));
            grows += usize::from(old != body.capacity());
        }
        assert!(grows < 32);
        assert!(!body.append(&[1]));
        let body = unsafe { Body::recover(body.into_raw()) };
        assert!(body.capacity() <= HEADER + MAX_BYTES);
        assert_eq!(body.bytes().len(), MAX_BYTES);
        assert!(body.bytes().iter().all(|&byte| byte == 42));
    }
}
