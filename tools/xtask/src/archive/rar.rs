use aes::cipher::KeyInit;
use aes::{Aes128, Aes256};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::ops::Range;

use super::bytes::{Bytes, cbc_decrypt};
use super::classify::Entry;
use super::range::Archive;

pub const RAR4: &[u8] = b"Rar!\x1a\x07\x00";
pub const RAR5: &[u8] = b"Rar!\x1a\x07\x01\x00";
const MAX_RECORDS: usize = 100_005;
const MAX_HEADER: u64 = 2 * 1024 * 1024;
const MAX_KDF_POWER: u8 = 20;

pub struct Manifest {
    pub entries: Vec<Entry>,
    pub password: Option<String>,
    pub quick_open: Option<Value>,
}

struct Header {
    kind: u64,
    flags: u64,
    body: Vec<u8>,
    extra: Vec<u8>,
    data: Range<u64>,
}

pub(super) enum Key<'a> {
    Plain,
    Rar4(&'a str),
    Rar5(&'a [u8; 32]),
}

impl Key<'_> {
    fn encrypted(&self) -> bool {
        !matches!(self, Self::Plain)
    }
}

fn crypt3(password: &str, salt: &[u8], archive: &Archive<'_>) -> Result<(Aes128, [u8; 16])> {
    let mut data: Vec<_> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
    // RAR3's legacy SHA-1 implementation mutates input in long-password cases.
    ensure!(
        data.len() + salt.len() <= 64,
        "unsupported_rar4_password_length"
    );
    data.extend_from_slice(salt);
    let mut sha = Sha1::new();
    let mut iv = [0; 16];
    for i in 0_u32..0x40000 {
        sha.update(&data);
        sha.update(&i.to_le_bytes()[..3]);
        if i % 0x4000 == 0 {
            archive.time_left()?;
            iv[(i / 0x4000) as usize] = sha.clone().finalize()[19];
        }
    }
    let mut key = sha.finalize();
    for word in key[..16].chunks_exact_mut(4) {
        word.reverse();
    }
    Ok((Aes128::new_from_slice(&key[..16])?, iv))
}

// The first CBC block carries the header length. The following read is aligned;
// advancing by the plaintext length would misidentify the next block.
fn read_header(fp: &mut Archive<'_>, pos: u64, version5: bool, key: &Key<'_>) -> Result<Header> {
    ensure!(pos < fp.size, "end_marker_missing");
    let (salt, start) = match key {
        Key::Plain => (vec![], pos),
        Key::Rar4(_) => (fp.read(pos, 8, true)?, pos + 8),
        Key::Rar5(_) => (fp.read(pos, 16, true)?, pos + 16),
    };
    let decrypt = match key {
        Key::Plain => None,
        Key::Rar4(password) => {
            let (aes, iv) = crypt3(password, &salt, fp)?;
            Some((Some(aes), None, iv))
        }
        Key::Rar5(key) => Some((
            None,
            Some(Aes256::new_from_slice(*key)?),
            salt.try_into().unwrap(),
        )),
    };
    let decode = |data: &mut [u8]| {
        if let Some((aes128, aes256, iv)) = &decrypt {
            if let Some(aes) = aes128 {
                cbc_decrypt(aes, *iv, data);
            }
            if let Some(aes) = aes256 {
                cbc_decrypt(aes, *iv, data);
            }
        }
    };
    let length = |data: &[u8]| -> Result<u64> {
        let mut cursor = Bytes::new(data);
        if version5 {
            cursor.u32()?;
            let size = cursor.rar_int()?;
            let prefix = (data.len() - cursor.rest.len()) as u64;
            ensure!(
                size >= 2 && size <= MAX_HEADER - prefix,
                "invalid_rar_headers"
            );
            Ok(prefix + size)
        } else {
            cursor.take(5)?;
            let size = u64::from(cursor.u16()?);
            ensure!(size >= 7, "invalid_rar_headers");
            Ok(size)
        }
    };
    let mut initial = fp.read(
        start,
        (if key.encrypted() { 16 } else { 7_u64 }).min(fp.size.saturating_sub(start)),
        true,
    )?;
    ensure!(
        !key.encrypted() || initial.len() == 16,
        "invalid_rar_headers"
    );
    decode(&mut initial);
    let plain_length = length(&initial)?;
    let disk_length = if key.encrypted() {
        plain_length.next_multiple_of(16)
    } else {
        plain_length
    };
    ensure!(
        start <= fp.size && disk_length <= fp.size - start,
        "invalid_rar_headers"
    );
    let mut data = fp.read(start, disk_length, true)?;
    decode(&mut data);
    data.truncate(plain_length as usize);
    let mut cursor = Bytes::new(&data);
    let (kind, flags, extra, body, data_size) = if version5 {
        let crc = cursor.u32()?;
        ensure!(crc32fast::hash(cursor.rest) == crc, "invalid_rar_headers");
        cursor.rar_int()?;
        let kind = cursor.rar_int()?;
        let flags = cursor.rar_int()?;
        let extra_size = if flags & 1 != 0 {
            cursor.rar_int()? as usize
        } else {
            0
        };
        let data_size = if flags & 2 != 0 { cursor.rar_int()? } else { 0 };
        let end = cursor
            .rest
            .len()
            .checked_sub(extra_size)
            .ok_or_else(|| anyhow!("invalid_rar_headers"))?;
        let (body, extra) = cursor.rest.split_at(end);
        (kind, flags, extra, body, data_size)
    } else {
        let crc = cursor.u16()?;
        let crc_len = if cursor.rest.starts_with(&[0x73]) && data[3] & 2 != 0 {
            11
        } else {
            cursor.rest.len()
        };
        ensure!(
            crc32fast::hash(
                cursor
                    .rest
                    .get(..crc_len)
                    .ok_or_else(|| anyhow!("invalid_rar_headers"))?
            ) as u16
                == crc,
            "invalid_rar_headers"
        );
        let kind = u64::from(cursor.u8()?);
        let flags = u64::from(cursor.u16()?);
        cursor.u16()?;
        let body = cursor.rest;
        let mut data_size = if flags & 0x8000 != 0 || matches!(kind, 0x74 | 0x7a) {
            u64::from(cursor.u32()?)
        } else {
            0
        };
        if matches!(kind, 0x74 | 0x7a) && flags & 0x100 != 0 {
            let mut fields = Bytes::new(body);
            fields.take(25)?;
            data_size |= u64::from(fields.u32()?) << 32;
        }
        (kind, flags, &[][..], body, data_size)
    };
    let data_start = start + disk_length;
    ensure!(data_size <= fp.size - data_start, "invalid_rar_data_bounds");
    Ok(Header {
        kind,
        flags,
        body: body.to_vec(),
        extra: extra.to_vec(),
        data: data_start..data_start + data_size,
    })
}

fn extras(data: &[u8]) -> impl Iterator<Item = Result<(u64, Bytes<'_>)>> {
    let mut extra = Bytes::new(data);
    std::iter::from_fn(move || {
        if extra.rest.is_empty() {
            return None;
        }
        let field = (|| {
            let size = extra.rar_int()?;
            ensure!(
                size > 0 && size <= extra.rest.len() as u64,
                "invalid_rar_extra"
            );
            let mut field = Bytes::new(extra.take(size as usize)?);
            Ok((field.rar_int()?, field))
        })();
        if field.is_err() {
            extra.rest = &[];
        }
        Some(field)
    })
}

struct File5 {
    entry: Entry,
    method: u64,
    crypt: Option<IndexEncryption>,
}

fn file5(header: &Header) -> Result<File5> {
    ensure!(header.flags & 0x18 == 0, "split_entry");
    let mut body = Bytes::new(&header.body);
    let flags = body.rar_int()?;
    ensure!(flags & 8 == 0, "unknown_extracted_size");
    let size = body.rar_int()?;
    let mode = body.rar_int()?;
    if flags & 2 != 0 {
        body.u32()?;
    }
    let crc = if flags & 4 != 0 {
        Some(body.u32()?)
    } else {
        None
    };
    let method = (body.rar_int()? >> 7) & 7;
    let os = body.rar_int()?;
    let name_size = body.rar_int()?;
    ensure!(name_size <= body.rest.len() as u64, "invalid_rar_headers");
    let path = std::str::from_utf8(body.take(name_size as usize)?)
        .map_err(|_| anyhow!("invalid_rar_filename"))?
        .to_owned();
    let directory = flags & 1 != 0;
    let mut encrypted = false;
    let mut crypt = None;
    let mut special =
        os == 1 && !matches!(mode & 0xf000, 0 | 0x4000 | 0x8000) || os == 0 && mode & 0x400 != 0;
    for extra in extras(&header.extra) {
        let (kind, mut field) = extra?;
        match kind {
            1 => {
                encrypted = true;
                if field.rar_int()? == 0 {
                    field.rar_int()?;
                    crypt = Some(IndexEncryption {
                        power: field.u8()?,
                        salt: field.take(16)?.try_into()?,
                        iv: field.take(16)?.try_into()?,
                    });
                }
            }
            5 => special = true,
            _ => {}
        }
    }
    Ok(File5 {
        entry: Entry {
            path,
            size_bytes: size,
            directory,
            special,
            encrypted,
            crc32: crc,
        },
        method,
        crypt,
    })
}

fn file4(header: &Header) -> Result<Entry> {
    ensure!(header.flags & 3 == 0, "split_entry");
    let mut body = Bytes::new(&header.body);
    body.u32()?;
    let mut size = u64::from(body.u32()?);
    let os = body.u8()?;
    let crc = body.u32()?;
    body.take(6)?;
    let name_size = body.u16()? as usize;
    let mode = body.u32()?;
    if header.flags & 0x100 != 0 {
        body.u32()?;
        size |= u64::from(body.u32()?) << 32;
        ensure!(size != u64::MAX, "unknown_extracted_size");
    } else {
        ensure!(size != u64::from(u32::MAX), "unknown_extracted_size");
    }
    let name = body.take(name_size)?;
    let path = if header.flags & 0x200 != 0 {
        if let Some(separator) = name.iter().position(|b| *b == 0) {
            rar4_unicode(&name[..separator], &name[separator + 1..])?
        } else {
            legacy_name(name)
        }
    } else {
        legacy_name(name)
    };
    let directory = header.flags & 0xe0 == 0xe0;
    let special = if matches!(os, 3 | 5) {
        !matches!(mode & 0xf000, 0 | 0x4000 | 0x8000)
    } else {
        mode & 0x400 != 0
    };
    Ok(Entry {
        path,
        size_bytes: size,
        directory,
        special,
        encrypted: header.flags & 4 != 0,
        crc32: Some(crc),
    })
}

fn legacy_name(name: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(name) {
        return text.to_owned();
    }
    // RAR4's ordinary legacy names use the OEM codepage.
    const OEM: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■ ";
    let table: Vec<_> = OEM.chars().collect();
    name.iter()
        .map(|&b| {
            if b < 128 {
                char::from(b)
            } else {
                table[usize::from(b - 128)]
            }
        })
        .collect()
}

fn rar4_unicode(original: &[u8], encoded: &[u8]) -> Result<String> {
    let mut bytes = Bytes::new(encoded);
    let high = u16::from(bytes.u8()?) << 8;
    let mut name = Vec::new();
    while !bytes.rest.is_empty() {
        let flags = bytes.u8()?;
        for shift in [6, 4, 2, 0] {
            if bytes.rest.is_empty() {
                break;
            }
            match (flags >> shift) & 3 {
                0 => name.push(u16::from(bytes.u8()?)),
                1 => name.push(high | u16::from(bytes.u8()?)),
                2 => name.push(bytes.u16()?),
                _ => {
                    let length = bytes.u8()?;
                    let correction = if length & 0x80 != 0 {
                        Some(bytes.u8()?)
                    } else {
                        None
                    };
                    let end = name.len() + usize::from(length & 0x7f) + 2;
                    let run = original
                        .get(name.len()..end)
                        .ok_or_else(|| anyhow!("invalid_rar_filename"))?;
                    name.extend(run.iter().map(|&b| match correction {
                        Some(correction) => high | u16::from(b.wrapping_add(correction)),
                        None => u16::from(b),
                    }));
                }
            }
        }
    }
    ensure!(!name.is_empty(), "invalid_rar_filename");
    String::from_utf16(&name).map_err(|_| anyhow!("invalid_rar_filename"))
}

fn encryption(header: &Header) -> Result<(u8, &[u8], Option<&[u8]>)> {
    let mut fields = Bytes::new(&header.body);
    ensure!(fields.rar_int()? == 0, "unsupported_rar_encryption");
    let flags = fields.rar_int()?;
    let power = fields.u8()?;
    ensure!(power <= MAX_KDF_POWER, "rar_header_password_cost_limit");
    let salt = fields.take(16)?;
    let check = if flags & 1 != 0 {
        let value = fields.take(8)?;
        let crc = fields.take(4)?;
        ensure!(
            Sha256::digest(value)[..4] == *crc,
            "invalid_rar_encryption_header"
        );
        Some(value)
    } else {
        None
    };
    Ok((power, salt, check))
}

fn wrong_password(error: &anyhow::Error) -> bool {
    matches!(
        error.to_string().as_str(),
        "invalid_rar_headers"
            | "oversized_rar_integer"
            | "truncated_archive_header"
            | "invalid_rar_data_bounds"
            | "unsupported_rar4_password_length"
    )
}

pub fn inspect(fp: &mut Archive<'_>, version5: bool, passwords: &[&str]) -> Result<Manifest> {
    let initial = if version5 { RAR5.len() } else { RAR4.len() } as u64;
    let first = read_header(fp, initial, version5, &Key::Plain)?;
    let mut password = None;
    let mut key5 = [0; 32];
    let mut pos = first.data.end;
    let (main, main_pos, key) = if version5 && first.kind == 4 {
        ensure!(first.data.is_empty(), "invalid_rar_encryption_header");
        let (power, salt, check) = encryption(&first)?;
        let mut main = None;
        for candidate in passwords {
            fp.time_left()?;
            let rounds = 1 << power;
            if let Some(expected) = check {
                let mut derived = [0; 32];
                pbkdf2::pbkdf2_hmac::<Sha256>(
                    candidate.as_bytes(),
                    salt,
                    rounds + 32,
                    &mut derived,
                );
                let mut folded = [0; 8];
                for (index, byte) in derived.iter().enumerate() {
                    folded[index % 8] ^= byte;
                }
                if folded != expected {
                    continue;
                }
            }
            pbkdf2::pbkdf2_hmac::<Sha256>(candidate.as_bytes(), salt, rounds, &mut key5);
            match read_header(fp, pos, true, &Key::Rar5(&key5)) {
                Ok(header) if header.kind == 1 => {
                    password = Some((*candidate).to_owned());
                    main = Some(header);
                    break;
                }
                Ok(_) => continue,
                Err(error) if wrong_password(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        (
            main.ok_or_else(|| anyhow!("header_password_required"))?,
            pos,
            Key::Rar5(&key5),
        )
    } else {
        (first, initial, Key::Plain)
    };
    ensure!(
        main.kind == if version5 { 1 } else { 0x73 },
        "missing_rar_main_header"
    );
    let main_flags = if version5 {
        Bytes::new(&main.body).rar_int()?
    } else {
        main.flags
    };
    ensure!(main_flags & 1 == 0, "multipart_rar");
    pos = main.data.end;
    let quick_open = if fp.limits.prefetch {
        if version5 {
            Some(super::quick_open::prefetch(
                fp,
                main_pos,
                &main.extra,
                passwords,
                &key,
            )?)
        } else {
            Some(json!({"used": false, "reason": "not_rar5"}))
        }
    } else {
        None
    };
    let entries = if !version5 && main_flags & 0x80 != 0 {
        let mut found = None;
        for candidate in passwords {
            match read_header(fp, pos, false, &Key::Rar4(candidate)) {
                Ok(_) => {
                    password = Some((*candidate).to_owned());
                    found = Some(*candidate);
                    break;
                }
                Err(error) if wrong_password(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        let candidate = found.ok_or_else(|| anyhow!("header_password_required"))?;
        walk(fp, pos, version5, &Key::Rar4(candidate))?
    } else {
        walk(fp, pos, version5, &key)?
    };
    Ok(Manifest {
        entries,
        password,
        quick_open,
    })
}

fn walk(fp: &mut Archive<'_>, mut pos: u64, version5: bool, key: &Key<'_>) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for _ in 0..MAX_RECORDS {
        let header = read_header(fp, pos, version5, key)?;
        pos = header.data.end;
        match (version5, header.kind) {
            (true, 2) => entries.push(file5(&header)?.entry),
            (false, 0x74) => entries.push(file4(&header)?),
            (true, 5) => {
                ensure!(
                    Bytes::new(&header.body).rar_int()? & 1 == 0,
                    "multipart_rar"
                );
                return Ok(entries);
            }
            (false, 0x7b) => {
                ensure!(header.flags & 1 == 0, "multipart_rar");
                return Ok(entries);
            }
            (true, 3) | (false, 0x75..=0x7a) => {}
            (true, _) if header.flags & 4 != 0 => {}
            (false, _) if header.flags & 0x4000 != 0 => {}
            _ => bail!("unsupported_rar_header"),
        }
    }
    bail!("too_many_entries")
}

pub(super) fn quick_open_data(
    fp: &mut Archive<'_>,
    main_start: u64,
    index_offset: u64,
    key: &Key<'_>,
) -> Result<(Vec<u8>, Option<IndexEncryption>)> {
    ensure!(
        index_offset > main_start && index_offset < fp.size.saturating_sub(32),
        "invalid_locator"
    );
    let header = read_header(fp, index_offset, true, key)?;
    ensure!(header.kind == 3, "unsupported_index");
    let file = file5(&header)?;
    let length = header.data.end - header.data.start;
    ensure!(
        file.entry.path == "QO"
            && file.method == 0
            && file.entry.size_bytes == length
            && (1..=1024 * 1024).contains(&length),
        "unsupported_index"
    );
    let encryption = if file.entry.encrypted {
        let encryption = file
            .crypt
            .ok_or_else(|| anyhow!("unsupported_index_encryption"))?;
        ensure!(
            encryption.power <= MAX_KDF_POWER && length % 16 == 0,
            "unsupported_index_encryption"
        );
        Some(encryption)
    } else {
        None
    };
    Ok((fp.read(header.data.start, length, false)?, encryption))
}

pub(super) struct IndexEncryption {
    power: u8,
    salt: [u8; 16],
    iv: [u8; 16],
}

impl IndexEncryption {
    pub(super) fn decrypt(&self, fp: &Archive<'_>, password: &str, data: &mut [u8]) -> Result<()> {
        fp.time_left()?;
        let mut key = [0; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &self.salt, 1 << self.power, &mut key);
        fp.time_left()?;
        cbc_decrypt(&Aes256::new_from_slice(&key)?, self.iv, data);
        Ok(())
    }
}

pub(super) fn locator(extra: &[u8]) -> Result<u64> {
    for field in extras(extra) {
        let (kind, mut field) = field?;
        if kind == 1 && field.rar_int()? & 1 != 0 {
            let offset = field.rar_int()?;
            ensure!(offset > 0, "invalid_locator");
            return Ok(offset);
        }
    }
    bail!("not_present")
}
