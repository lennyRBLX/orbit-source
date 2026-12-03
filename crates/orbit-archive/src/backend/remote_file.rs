use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use crate::image_format::ImageFormat;

use super::{
    release::{Release, set, text},
    text::valid_text,
};

pub(super) fn valid_filename(name: &CStr) -> bool {
    let bytes = name.to_bytes();
    !bytes.is_empty()
        && !bytes.starts_with(b".")
        && !bytes.iter().any(|byte| b"/\\:".contains(byte))
        && !bytes.windows(2).any(|pair| pair == b"..")
        && valid_text(bytes)
}

fn token_boundary(previous: Option<u8>) -> bool {
    previous.is_none_or(|byte| !byte.is_ascii_alphanumeric())
}

pub(super) fn token(label: &[u8], word: &[u8]) -> bool {
    label
        .windows(word.len())
        .enumerate()
        .any(|(index, candidate)| {
            token_boundary(index.checked_sub(1).map(|previous| label[previous]))
                && candidate.eq_ignore_ascii_case(word)
                && token_boundary(label.get(index + word.len()).copied())
        })
}

pub(super) fn multipart_number(label: &[u8]) -> Option<usize> {
    for (index, _) in label.iter().enumerate() {
        if !token_boundary(index.checked_sub(1).map(|previous| label[previous])) {
            continue;
        }
        for prefix in [b"part".as_slice(), b"volume"] {
            if label[index..]
                .get(..prefix.len())
                .is_some_and(|short| short.eq_ignore_ascii_case(prefix))
            {
                let start = index + prefix.len();
                let offset = label[start..]
                    .iter()
                    .position(|byte| !b" #._-".contains(byte));
                if let Some(number) = offset.map(|offset| start + offset)
                    && label[number].is_ascii_digit()
                {
                    return Some(number);
                }
            }
        }
    }
    None
}

pub(super) fn unsupported_label(label: &[u8]) -> bool {
    [b"lz4".as_slice(), b"zstd", b"zst", b"zstandard"]
        .iter()
        .any(|word| token(label, word))
}

pub(super) fn label_format(label: &[u8]) -> &'static CStr {
    [
        (b"fpkg".as_slice(), c"FPKG"),
        (b"pkg", c"PKG"),
        (b"exfat", ImageFormat::ExFat.name()),
        (b"ffpfsc", ImageFormat::Ffpfsc.name()),
        (b"ffpkg", ImageFormat::Ffpkg.name()),
        (b"ufs2", ImageFormat::Ffpkg.name()),
        (b"ufs", ImageFormat::Ffpkg.name()),
        (b"ffpfs", ImageFormat::Ffpfs.name()),
        (b"pfs", ImageFormat::Ffpfs.name()),
        (b"folder", c"Game folder"),
        (b"rar", c"Game folder"),
        (b"zip", c"Game folder"),
        (b"7z", c"Game folder"),
    ]
    .into_iter()
    .find_map(|(word, format)| token(label, word).then_some(format))
    .unwrap_or(c"")
}

pub(super) fn compression(suffix: &[u8]) -> &'static CStr {
    [
        (b".zip".as_slice(), c"zip"),
        (b".7z", c"7z"),
        (b".rar", c"rar"),
    ]
    .into_iter()
    .find_map(|(ext, name)| suffix.eq_ignore_ascii_case(ext).then_some(name))
    .unwrap_or(c"")
}

pub(super) fn extension(name: &[u8]) -> Option<&[u8]> {
    name.iter()
        .rposition(|&byte| byte == b'.')
        .map(|dot| &name[dot..])
}

pub(super) fn known_suffix(suffix: &[u8]) -> bool {
    !compression(suffix).is_empty()
        || suffix.eq_ignore_ascii_case(b".pkg")
        || suffix.eq_ignore_ascii_case(b".fpkg")
        || ImageFormat::from_suffix(suffix).is_some()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FileError {
    Invalid = -1,
    Excluded = 1,
    Multipart = 2,
}

pub(super) struct FileFormat<'a> {
    pub(super) format: &'static CStr,
    pub(super) archive: &'static CStr,
    pub(super) appended: Option<&'a [u8]>,
}

pub(super) fn classify_file<'a>(
    name: &CStr,
    capacity: usize,
    community: bool,
    detected: Option<&'a [u8]>,
    hinted: &CStr,
) -> Result<FileFormat<'a>, FileError> {
    if !valid_filename(name) || name.count_bytes() >= capacity {
        return Err(FileError::Invalid);
    }
    let name = name.to_bytes();
    if community && unsupported_label(name) {
        return Err(FileError::Excluded);
    }
    let suffix = extension(name);
    if let Some(suffix) = suffix {
        if community
            && suffix.len() == 4
            && (suffix[1..].iter().all(u8::is_ascii_digit)
                || (b"rRzZ".contains(&suffix[1]) && suffix[2..].iter().all(u8::is_ascii_digit)))
        {
            return Err(FileError::Multipart);
        }
        if [
            b".iso".as_slice(),
            b".img",
            b".tar",
            b".gz",
            b".bz2",
            b".xz",
            b".rename",
        ]
        .into_iter()
        .any(|excluded| suffix.eq_ignore_ascii_case(excluded))
        {
            return Err(FileError::Excluded);
        }
        if suffix.eq_ignore_ascii_case(b".rar") {
            let stem = &name[..name.len() - suffix.len()];
            let volume = stem
                .iter()
                .rposition(|byte| !byte.is_ascii_digit())
                .map_or(&stem[..0], |last| &stem[..=last]);
            if stem.len() > volume.len()
                && volume
                    .last_chunk::<5>()
                    .is_some_and(|part| part.eq_ignore_ascii_case(b".part"))
            {
                return Err(FileError::Multipart);
            }
        }
    }
    let known = suffix.filter(|suffix| known_suffix(suffix));
    let suffix = known.or(detected).ok_or(FileError::Invalid)?;
    let image = ImageFormat::from_suffix(suffix);
    if !community && image.is_some() {
        return Err(FileError::Invalid);
    }
    let archive = compression(suffix);
    let hinted_image = ImageFormat::from_name(hinted.to_bytes());
    if let Some(hinted_image) = hinted_image
        && archive.is_empty()
        && !suffix.eq_ignore_ascii_case(hinted_image.suffix().to_bytes())
    {
        return Err(FileError::Excluded);
    }
    let appended = detected.filter(|_| image.is_some() && known.is_none());
    if appended.is_some_and(|ext| name.len().saturating_add(ext.len()) >= capacity) {
        return Err(FileError::Invalid);
    }
    let format = if let Some(image) = image.or(hinted_image.filter(|_| !archive.is_empty())) {
        image.name()
    } else if suffix.eq_ignore_ascii_case(b".fpkg") || hinted == c"FPKG" {
        c"FPKG"
    } else if suffix.eq_ignore_ascii_case(b".pkg") || hinted == c"PKG" {
        c"PKG"
    } else {
        c"Game folder"
    };
    Ok(FileFormat {
        format,
        archive,
        appended,
    })
}

pub(super) unsafe fn write_bytes(out: *mut c_char, cap: usize, value: &[u8]) -> bool {
    if value.len() >= cap {
        return false;
    }
    unsafe {
        ptr::copy(value.as_ptr(), out.cast(), value.len());
        out.add(value.len()).write(0);
    }
    true
}

pub(super) fn set_file_format(
    r: &mut Release,
    name: &CStr,
    community: bool,
    detected: Option<&[u8]>,
    provider: bool,
) -> Result<(), FileError> {
    let mut hinted = text(&r.format);
    if provider
        && r.remote_page
        && ImageFormat::from_name(hinted.to_bytes()).is_some()
        && [extension(name.to_bytes()), detected]
            .into_iter()
            .flatten()
            .any(|suffix| !compression(suffix).is_empty())
    {
        hinted = c"Unknown";
    }
    let file = classify_file(name, r.filename.len(), community, detected, hinted)?;
    r.format.fill(0);
    set(&mut r.format, file.format.to_bytes());
    r.compression.fill(0);
    set(&mut r.compression, file.archive.to_bytes());
    if file.archive.is_empty() {
        r.archive_password.fill(0);
    }
    if let Some(suffix) = file.appended {
        let name = [name.to_bytes(), suffix].concat();
        set(&mut r.filename, &name);
    } else {
        set(&mut r.filename, name.to_bytes());
    }
    r.remote_image_suffix_added = file.appended.is_some();
    Ok(())
}

unsafe fn native_file(
    release: *mut Release,
    name: *const c_char,
    detected: *const c_char,
    provider: bool,
) -> c_int {
    // A native caller can use release.filename as the input.
    let name = unsafe { CStr::from_ptr(name) }.to_owned();
    let detected = (!detected.is_null()).then(|| unsafe { CStr::from_ptr(detected).to_owned() });
    set_file_format(
        unsafe { &mut *release },
        &name,
        true,
        detected.as_deref().map(CStr::to_bytes),
        provider,
    )
    .map_or_else(|error| error as c_int, |()| 0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_file_format(release: *mut Release, name: *const c_char) -> c_int {
    unsafe { native_file(release, name, ptr::null(), false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_file_detected_format(
    release: *mut Release,
    name: *const c_char,
    detected: *const c_char,
) -> c_int {
    unsafe { native_file(release, name, detected, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_provider_file_format(
    release: *mut Release,
    name: *const c_char,
    detected: *const c_char,
) -> c_int {
    unsafe { native_file(release, name, detected, true) }
}

pub(super) fn set_direct_file(release: &mut Release, name: &CStr) -> Result<(), FileError> {
    set_file_format(release, name, false, None, false)?;
    let title = &name.to_bytes()[..name.count_bytes().min(release.title.len() - 1)];
    let end = str::from_utf8(title).map_or_else(|error| error.valid_up_to(), str::len);
    set(&mut release.title, &title[..end]);
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn direct_file_format(release: *mut Release, name: *const c_char) -> c_int {
    let name = unsafe { CStr::from_ptr(name) }.to_owned();
    set_direct_file(unsafe { &mut *release }, &name).map_or_else(|error| error as c_int, |()| 0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn image_format_for_suffix(suffix: *const c_char) -> *const c_char {
    if suffix.is_null() {
        return ptr::null();
    }
    ImageFormat::from_suffix(unsafe { CStr::from_ptr(suffix).to_bytes() })
        .map_or(ptr::null(), |format| format.name().as_ptr())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn image_suffix_for_format(format: *const c_char) -> *const c_char {
    ImageFormat::from_name(unsafe { CStr::from_ptr(format).to_bytes() })
        .map_or(ptr::null(), |format| format.suffix().as_ptr())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_label_format(label: *const c_char) -> *const c_char {
    label_format(unsafe { CStr::from_ptr(label).to_bytes() }).as_ptr()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_multipart_number(label: *const c_char) -> *const c_char {
    multipart_number(unsafe { CStr::from_ptr(label).to_bytes() })
        .map_or(ptr::null(), |offset| unsafe { label.add(offset) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_files_get_utf8_titles_image_suffixes_and_provider_labels() {
        // direct file title ends on a utf8 boundary
        {
            let mut release = Release::empty();
            let stem = "a".repeat(release.title.len() - 2);
            let name = std::ffi::CString::new(format!("{stem}é.pkg")).unwrap();

            set_direct_file(&mut release, &name).unwrap();

            assert_eq!(text(&release.filename), name.as_c_str());
            assert_eq!(text(&release.title).to_bytes(), stem.as_bytes());
        }
        // expected image suffix and provider labels
        {
            let file = classify_file(c"opaque", 160, true, Some(b".exfat"), c"exFAT").unwrap();
            assert_eq!(file.appended, Some(b".exfat".as_slice()));
            assert_eq!(file.format, c"exFAT");
            assert!(matches!(
                classify_file(c"image.7Z.001", 160, true, None, c""),
                Err(FileError::Multipart)
            ));
            assert!(matches!(
                classify_file(c"image.part12.RAR", 160, false, None, c""),
                Err(FileError::Multipart)
            ));
            assert!(matches!(
                classify_file(c"image.iso", 160, true, Some(b".exfat"), c""),
                Err(FileError::Excluded)
            ));
            assert!(matches!(
                classify_file(c"../outside.pkg", 160, true, None, c""),
                Err(FileError::Invalid)
            ));
            assert_eq!(label_format(b"UFS2 / archive"), c"FFPKG");
            assert_eq!(multipart_number(b"Game Volume # 2"), Some(14));
            assert_eq!(multipart_number(b"counterpart3"), None);
        }
    }
}
