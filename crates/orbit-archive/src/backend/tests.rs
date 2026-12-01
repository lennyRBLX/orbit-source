use std::io::{Cursor, Write};

use sevenz_rust2::{
    ArchiveEntry, ArchiveWriter, EncoderMethod, Password, encoder_options::AesEncoderOptions,
};

use super::*;
use crate::{RAR5_SIGNATURE, is_clutter, normalize_path};

const PAYLOAD: &[u8] = b"archive payload";
const MEMBER: &str = "Orbit/日本語.bin";

#[derive(Default)]
struct Capture {
    checked: Vec<String>,
    size: i64,
    data: Vec<u8>,
    ended: usize,
    stopped: bool,
    cancel_on_write: bool,
}

impl Output for Capture {
    fn stopped(&self) -> bool {
        self.stopped
    }

    fn check(&mut self, entry: &Entry) -> Result<bool> {
        let name = normalize_path(&entry.path).ok_or(Failure::Decoder(DAMAGED))?;
        if is_clutter(&name) {
            return Ok(false);
        }
        if entry.special {
            return Err(Failure::Decoder(DAMAGED));
        }
        self.checked.push(name);
        Ok(true)
    }

    fn begin(&mut self, entry: &Entry) -> Result<()> {
        assert!(!self.checked.is_empty());
        self.size = entry.size_bytes as i64;
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        if self.cancel_on_write {
            return Err(Failure::Callback(1));
        }
        self.data.extend_from_slice(data);
        if self.data.len() as i64 > self.size {
            return Err(Failure::Decoder(DAMAGED));
        }
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        self.ended += 1;
        Ok(())
    }
}

fn run(
    kind: &CStr,
    archive: &[u8],
    password: &CStr,
    inspect: bool,
    mut output: Capture,
) -> (i32, Capture, String) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(archive).unwrap();
    let result = decode_archive(
        &file,
        kind.to_bytes(),
        password.to_str().unwrap(),
        &mut output,
        inspect,
    );
    let (status, error) = match result {
        Ok(()) => (0, String::new()),
        Err(Failure::Callback(code)) => (code, String::new()),
        Err(Failure::Password) => (-2, PASSWORD.into()),
        Err(Failure::Decoder(message)) => (-1, message.into()),
        Err(Failure::Output(message)) => (-1, message),
    };
    (status, output, error)
}

fn seven(password: Option<&str>, extra: Option<&str>) -> Vec<u8> {
    let mut archive = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    if let Some(password) = password {
        archive.set_content_methods(vec![
            AesEncoderOptions::new(Password::from(password)).into(),
            EncoderMethod::LZMA2.into(),
        ]);
        archive.set_encrypt_header(true);
    }
    archive
        .push_archive_entry(ArchiveEntry::new_file(MEMBER), Some(PAYLOAD))
        .unwrap();
    if let Some(extra) = extra {
        archive
            .push_archive_entry(ArchiveEntry::new_file(extra), Some(PAYLOAD))
            .unwrap();
    }
    archive.finish().unwrap().into_inner()
}

fn zip(password: Option<&str>) -> Vec<u8> {
    zip_entries(password, &[(MEMBER, PAYLOAD)])
}

pub(super) fn zip_entries(password: Option<&str>, entries: &[(&str, &[u8])]) -> Vec<u8> {
    use ::zip::{AesMode, ZipWriter, write::SimpleFileOptions};
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let mut options = SimpleFileOptions::default();
    if let Some(password) = password {
        options = options.with_aes_encryption(AesMode::Aes256, password);
    }
    for (path, contents) in entries {
        archive.start_file(*path, options).unwrap();
        archive.write_all(contents).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

fn rar_header(archive: &mut Vec<u8>, body: &[u8]) {
    let mut header = vec![u8::try_from(body.len()).unwrap()];
    header.extend(body);
    archive.extend(crc32fast::hash(&header).to_le_bytes());
    archive.extend(header);
}

fn rar(volume: bool, mode: u16) -> Vec<u8> {
    let mut archive = RAR5_SIGNATURE.to_vec();
    rar_header(&mut archive, &[1, 0, u8::from(volume)]);
    let length = u8::try_from(PAYLOAD.len()).unwrap();
    let mut entry = vec![2, 2, length, 4, length];
    entry.push(mode as u8 & 127 | 128);
    entry.push((mode >> 7) as u8 & 127 | 128);
    entry.push((mode >> 14) as u8);
    entry.extend(crc32fast::hash(PAYLOAD).to_le_bytes());
    entry.extend([0, 1, u8::try_from(MEMBER.len()).unwrap()]);
    entry.extend(MEMBER.as_bytes());
    rar_header(&mut archive, &entry);
    archive.extend(PAYLOAD);
    rar_header(&mut archive, &[5, 0, 0]);
    archive
}

#[test]
fn inspects_and_streams_all_formats_from_open_descriptors() {
    for (kind, archive) in [
        (c"7z", seven(None, Some("./._metadata"))),
        (c"rar", rar(false, 0o100644)),
        (c"zip", zip(None)),
    ] {
        let (status, output, error) = run(kind, &archive, c"", true, Capture::default());
        assert_eq!(status, 0, "{kind:?}: {error}");
        assert_eq!(output.checked, [MEMBER]);
        assert!(output.data.is_empty());

        let (status, output, error) = run(kind, &archive, c"", false, Capture::default());
        assert_eq!(status, 0, "{kind:?}: {error}");
        assert_eq!(output.checked, [MEMBER]);
        assert_eq!(output.data, PAYLOAD);
        assert_eq!(output.ended, 1);

        let output = Capture {
            cancel_on_write: true,
            ..Default::default()
        };
        let (status, output, error) = run(kind, &archive, c"", false, output);
        assert_eq!(status, 1, "{kind:?}: {error}");
        assert_eq!(output.ended, 0);
    }
}

#[test]
fn distinguishes_missing_wrong_and_correct_passwords() {
    // Upstream unrar 0.5.8 test fixture data/crypted.rar.
    let rar = include_bytes!("../../tests/fixtures/rar4-encrypted.rar");
    let seven = seven(Some("test-password"), None);
    let zip = zip(Some("test-password"));
    for (kind, archive, correct, member, payload) in [
        (c"7z", seven.as_slice(), c"test-password", MEMBER, PAYLOAD),
        (c"zip", zip.as_slice(), c"test-password", MEMBER, PAYLOAD),
        (
            c"rar",
            rar.as_slice(),
            c"unrar",
            ".gitignore",
            b"target\nCargo.lock\n",
        ),
    ] {
        for password in [c"", c"wrong"] {
            let (status, output, error) = run(kind, archive, password, false, Capture::default());
            assert_eq!(status, -2, "{kind:?}, {password:?}: {error}");
            if kind != c"rar" {
                assert!(output.data.is_empty(), "{kind:?}, {password:?}");
            }
            assert_eq!(output.ended, 0, "{kind:?}, {password:?}");
        }
        let (status, output, error) = run(kind, archive, correct, false, Capture::default());
        assert_eq!(status, 0, "{kind:?}: {error}");
        assert_eq!(output.checked, [member], "{kind:?}");
        assert_eq!(output.data, payload, "{kind:?}");
    }
}

#[test]
fn seven_preserves_recovery_and_trailing_bytes() {
    let archive = seven(None, None);
    let mut missing_start = archive.clone();
    missing_start[8..32].fill(0);
    let mut trailing_bytes = archive.clone();
    trailing_bytes.extend_from_slice(b"trailing bytes");
    for archive in [&missing_start, &trailing_bytes] {
        let (status, output, error) = run(c"7z", archive, c"", false, Capture::default());
        assert_eq!(status, 0, "{error}");
        assert_eq!(output.data, PAYLOAD);
    }

    let mut bad_crc = archive.clone();
    bad_crc[8] ^= 1;
    let mut truncated_next = archive;
    truncated_next.pop();
    for (archive, expected) in [(&bad_crc, CHECKSUM), (&truncated_next, DAMAGED)] {
        let (status, output, error) = run(c"7z", archive, c"", true, Capture::default());
        assert_eq!(status, -1);
        assert_eq!(error, expected);
        assert!(output.checked.is_empty());
    }
}

#[test]
fn rejects_unsafe_metadata_before_writing() {
    for (kind, archive) in [
        (c"7z", seven(None, Some("../outside"))),
        (c"7z", seven(None, Some("orbit/日本語.bin"))),
        (c"7z", seven(None, Some("Orbit"))),
        (c"rar", rar(true, 0o100644)),
        (c"rar", rar(false, 0o120777)),
    ] {
        let (status, output, error) = run(kind, &archive, c"", false, Capture::default());
        assert_eq!(status, -1, "{kind:?}: {error}");
        assert!(output.data.is_empty());
        assert_eq!(output.ended, 0);
    }
}
