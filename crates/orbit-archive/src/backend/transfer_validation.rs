use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_void};
use std::io;
use std::os::fd::RawFd;

use sha2::{Digest, Sha256};

use crate::{RAR4_SIGNATURE, RAR5_SIGNATURE, SEVEN_SIGNATURE, image_format::ImageFormat};

use super::{
    extract::copy_text,
    fs::{self, PublishFileError},
    release::{Release, text},
    remote_release::hex,
};

const UFS_OFFSET: i64 = 65_536 + 1_372;
pub(super) const SAMPLE_LIMIT: usize = UFS_OFFSET as usize + 4;

#[repr(C)]
#[derive(Default)]
pub(super) struct Sample {
    prefix: [u8; 16],
    ufs_magic: [u8; 4],
}

fn prefix_suffix(prefix: &[u8; 16], length: usize) -> Option<&'static CStr> {
    if length < 8 {
        return None;
    }
    let suffix = if prefix.starts_with(b"PK\x03\x04") {
        c".zip"
    } else if prefix.starts_with(SEVEN_SIGNATURE) {
        c".7z"
    } else if prefix.starts_with(RAR4_SIGNATURE) || prefix.starts_with(RAR5_SIGNATURE) {
        c".rar"
    } else if prefix.starts_with(b"\x7fCNT") || prefix.starts_with(b"\x7fFIH") {
        c".pkg"
    } else if prefix.starts_with(b"PFSC") {
        ImageFormat::Ffpfsc.suffix()
    } else if &prefix[3..8] == b"EXFAT" {
        ImageFormat::ExFat.suffix()
    } else if length >= prefix.len()
        && matches!(prefix[0], 1 | 2)
        && &prefix[1..] == b"\0\0\0\0\0\0\0\x0b\x2a\x33\x01\0\0\0\0"
    {
        ImageFormat::Ffpfs.suffix()
    } else {
        return None;
    };
    Some(suffix)
}

pub(super) fn sample_suffix(sample: &Sample, length: usize) -> Option<&'static CStr> {
    prefix_suffix(&sample.prefix, length).or_else(|| {
        (length >= UFS_OFFSET as usize + sample.ufs_magic.len()
            && sample.ufs_magic == [0x19, 0x01, 0x54, 0x19])
        .then(|| ImageFormat::Ffpkg.suffix())
    })
}

impl Sample {
    pub(super) fn record(&mut self, offset: usize, data: &[u8]) {
        let end = offset + data.len();
        if offset < self.prefix.len() {
            let count = data.len().min(self.prefix.len() - offset);
            self.prefix[offset..offset + count].copy_from_slice(&data[..count]);
        }
        let magic = UFS_OFFSET as usize;
        let start = offset.max(magic);
        let end = end.min(SAMPLE_LIMIT);
        if start < end {
            self.ufs_magic[start - magic..end - magic]
                .copy_from_slice(&data[start - offset..end - offset]);
        }
    }

    pub(super) fn recognized_prefix(&self, length: usize) -> bool {
        prefix_suffix(&self.prefix, length).is_some()
    }
}

pub(super) fn valid_file(release: &Release, sample: &Sample, length: usize) -> bool {
    let Some(suffix) = sample_suffix(sample, length) else {
        return false;
    };
    if release.compression[0] != 0 {
        return &suffix.to_bytes()[1..] == text(&release.compression).to_bytes();
    }
    let expected = ImageFormat::from_name(text(&release.format).to_bytes())
        .map_or(c".pkg", ImageFormat::suffix);
    suffix == expected
}

#[unsafe(no_mangle)]
unsafe extern "C" fn download_file_magic(
    release: *const Release,
    sample: *const Sample,
    length: usize,
) -> bool {
    unsafe { valid_file(&*release, &*sample, length) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_file_type(
    release: *const Release,
    fd: RawFd,
) -> bool {
    let mut sample = Sample::default();
    let release = unsafe { &*release };
    let size = unsafe {
        libc::pread(
            fd,
            sample.prefix.as_mut_ptr().cast(),
            sample.prefix.len(),
            0,
        )
    };
    if size <= 0 {
        return false;
    }
    let mut length = size as usize;
    if release.compression[0] == 0 && text(&release.format) == ImageFormat::Ffpkg.name() {
        let count = unsafe {
            libc::pread(
                fd,
                sample.ufs_magic.as_mut_ptr().cast(),
                sample.ufs_magic.len(),
                UFS_OFFSET,
            )
        };
        if count != sample.ufs_magic.len() as isize {
            return false;
        }
        length = UFS_OFFSET as usize + sample.ufs_magic.len();
    }
    valid_file(release, &sample, length)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_checksum(
    fd: RawFd,
    expected: *const c_char,
    stopped: extern "C" fn(*mut c_void) -> bool,
    context: *mut c_void,
) -> bool {
    let expected = unsafe { CStr::from_ptr(expected) };
    if expected.is_empty() {
        return true;
    }
    if unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } < 0 {
        return false;
    }
    let mut digest = Sha256::new();
    let mut block = [0_u8; 65_536];
    loop {
        let read = unsafe { libc::read(fd, block.as_mut_ptr().cast(), block.len()) };
        if read == 0 {
            break;
        }
        if read < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if stopped(context) {
            return false;
        }
        digest.update(&block[..read as usize]);
    }
    let mut actual = Vec::with_capacity(64);
    hex(digest.finalize(), &mut actual);
    expected.to_bytes() == actual
}

/// libcurl's stable CURLcode values distinguish HTTP retries from local I/O.
const CURL_DNS: c_uint = 6;
const CURL_CONNECT: c_uint = 7;
pub(super) const CURL_PARTIAL: c_uint = 18;
const CURL_TIMEOUT: c_uint = 28;
const CURL_TLS_CONNECT: c_uint = 35;
const CURL_NO_DATA: c_uint = 52;
const CURL_SEND: c_uint = 55;
pub(super) const CURL_RECEIVE: c_uint = 56;

fn transient_transport(code: c_uint) -> bool {
    matches!(
        code,
        CURL_DNS | CURL_CONNECT | CURL_TIMEOUT | CURL_NO_DATA | CURL_SEND | CURL_RECEIVE
    )
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_transfer_no_answer(code: c_uint) -> bool {
    transient_transport(code) || code == CURL_TLS_CONNECT
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_transfer_retryable(status: c_long, code: c_uint) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
        || transient_transport(code)
        || code == CURL_PARTIAL
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_retry_source(
    source: *const c_char,
    delivery: *const c_char,
) -> c_uint {
    if unsafe { CStr::from_ptr(delivery) } == c"torbox" {
        return 5;
    }
    match unsafe { CStr::from_ptr(source) }.to_bytes() {
        b"vikingfile" => 1,
        b"akirabox" => 2,
        b"datanodes" => 3,
        b"1fichier" => 4,
        b"remote" => 6,
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_publish(
    dir: RawFd,
    partial: *const c_char,
    filename: *const c_char,
    error: *mut c_char,
    cap: usize,
) -> c_int {
    let (partial, filename) = unsafe { (CStr::from_ptr(partial), CStr::from_ptr(filename)) };
    let error_message = match fs::publish_file_with_stage(dir, partial, dir, filename) {
        Ok(()) => {
            let _ = fs::sync(dir);
            return 0;
        }
        Err(PublishFileError::Link(_)) => {
            b"Could not finalize without overwriting an existing file.".as_slice()
        }
        Err(PublishFileError::Reserve(_)) => b"Destination filename is already in use.",
        Err(PublishFileError::Rename(_)) => b"Could not finalize the completed file.",
    };
    unsafe { copy_text(error, cap, error_message) };
    -1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_only_the_bytes_available_for_signatures() {
        let mut sample = Sample::default();
        sample.prefix[..RAR5_SIGNATURE.len()].copy_from_slice(RAR5_SIGNATURE);
        assert_eq!(sample_suffix(&sample, 7), None);
        assert_eq!(sample_suffix(&sample, 8), Some(c".rar"));
        sample.prefix.fill(0);
        sample.ufs_magic = [0x19, 0x01, 0x54, 0x19];
        assert_eq!(sample_suffix(&sample, UFS_OFFSET as usize + 3), None);
        assert_eq!(
            sample_suffix(&sample, UFS_OFFSET as usize + 4),
            Some(c".ffpkg")
        );
    }
}
