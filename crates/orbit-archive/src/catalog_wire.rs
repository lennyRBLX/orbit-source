//! Bounded decoding for the orbit.catalog.v1 package envelope.

use std::fmt;
use std::io::Read;

use flate2::bufread::GzDecoder;
use sha2::{Digest, Sha256};

pub const MANIFEST_LIMIT: usize = 256 * 1024;
pub const COMPRESSED_LIMIT: usize = 8 * 1024 * 1024;
pub const PART_NAMES: [&str; 4] = [
    "games.pb.gz",
    "release_locations.pb.gz",
    "addons.pb.gz",
    "franchises.pb.gz",
];
pub const ROW_NAMES: [&str; 4] = ["games", "releaseLocationGroups", "addons", "franchises"];
pub const PART_LIMITS: [usize; 4] = [12 << 20, 24 << 20, 12 << 20, 2 << 20];
pub const ROW_LIMITS: [usize; 4] = [16_000, 20_000, 20_000, 2_000];
pub const LINK_LIMIT: usize = 150_000;
pub const INDEX_LIMIT: usize = 32_000;

#[derive(Clone, Copy, Debug)]
pub enum Error {
    Wire,
    Header,
    Rows,
    Compression,
}
impl fmt::Display for Error {
    fn fmt(&self, format: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Wire => "invalid catalogue protobuf field",
            Self::Header => "catalogue header does not match its manifest",
            Self::Rows => "unexpected catalogue rows",
            Self::Compression => "invalid or oversized catalogue gzip member",
        };
        format.write_str(message)
    }
}
impl std::error::Error for Error {}

pub fn varint(cursor: &mut &[u8]) -> Result<u64, Error> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = cursor.split_first().ok_or(Error::Wire)?;
        *cursor = rest;
        if shift == 63 && byte > 1 {
            return Err(Error::Wire);
        }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(Error::Wire)
}

#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(&'a [u8]),
    Bytes(&'a [u8]),
    Fixed32(&'a [u8]),
}

pub fn field<'a>(cursor: &mut &'a [u8]) -> Result<(u32, Value<'a>), Error> {
    let tag = varint(cursor)?;
    let number = tag >> 3;
    if !(1..=536_870_911).contains(&number) {
        return Err(Error::Wire);
    }
    let take = |cursor: &mut &'a [u8], size| {
        let (value, rest) = cursor.split_at_checked(size).ok_or(Error::Wire)?;
        *cursor = rest;
        Ok(value)
    };
    let value = match tag & 7 {
        0 => Value::Varint(varint(cursor)?),
        1 => Value::Fixed64(take(cursor, 8)?),
        2 => {
            let size = usize::try_from(varint(cursor)?).map_err(|_| Error::Wire)?;
            Value::Bytes(take(cursor, size)?)
        }
        5 => Value::Fixed32(take(cursor, 4)?),
        _ => return Err(Error::Wire),
    };
    Ok((number as u32, value))
}

pub fn text(bytes: &[u8]) -> Result<&str, Error> {
    if bytes.iter().any(|&byte| byte < 32 || byte == 127) {
        return Err(Error::Wire);
    }
    std::str::from_utf8(bytes).map_err(|_| Error::Wire)
}

#[derive(Debug, Eq, PartialEq)]
pub struct Header<'a> {
    pub revision: u32,
    pub probes: u32,
    pub source_hash: &'a str,
}

fn header(mut wire: &[u8], expected: &Header<'_>) -> Result<(), Error> {
    let mut schema = 0;
    let mut decoded = Header {
        revision: 0,
        probes: 0,
        source_hash: "",
    };
    while !wire.is_empty() {
        match field(&mut wire)? {
            (1, Value::Varint(value)) => schema = value,
            (2, Value::Bytes(value)) if value.len() <= 64 => decoded.source_hash = text(value)?,
            (3, Value::Varint(value)) => {
                decoded.revision = u32::try_from(value).map_err(|_| Error::Header)?
            }
            (4, Value::Varint(value)) => {
                decoded.probes = u32::try_from(value).map_err(|_| Error::Header)?
            }
            (1..=4, _) => return Err(Error::Header),
            _ => (),
        }
    }
    if schema != 1 || decoded != *expected {
        return Err(Error::Header);
    }
    Ok(())
}

pub fn visit_package(
    mut wire: &[u8],
    expected: &Header<'_>,
    expected_rows: usize,
    mut row: impl FnMut(&[u8]) -> bool,
) -> Result<(), Error> {
    let mut had_header = false;
    let mut rows = 0;
    while !wire.is_empty() {
        match field(&mut wire)? {
            (1, Value::Bytes(value)) if !had_header => {
                header(value, expected)?;
                had_header = true;
            }
            (1, _) => return Err(Error::Header),
            (2, Value::Bytes(value)) if rows < expected_rows && row(value) => rows += 1,
            (2, _) => return Err(Error::Rows),
            _ => (),
        }
    }
    if !had_header || rows != expected_rows {
        return Err(if had_header {
            Error::Rows
        } else {
            Error::Header
        });
    }
    Ok(())
}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn inflated_size(compressed: &[u8], limit: usize) -> Result<usize, Error> {
    if compressed.len() < 18 || !compressed.starts_with(&[31, 139]) {
        return Err(Error::Compression);
    }
    let trailer = compressed.last_chunk().ok_or(Error::Compression)?;
    let size = u32::from_le_bytes(*trailer) as usize;
    if size == 0 || size > limit {
        return Err(Error::Compression);
    }
    Ok(size)
}

pub fn inflate(compressed: &[u8], output: &mut [u8]) -> Result<(), Error> {
    if inflated_size(compressed, output.len())? != output.len() {
        return Err(Error::Compression);
    }
    let mut reader = GzDecoder::new(compressed);
    reader.read_exact(output).map_err(|_| Error::Compression)?;
    // Finish verifying CRC and reject a second member or trailing bytes.
    let end = reader.read(&mut [0]).map_err(|_| Error::Compression)?;
    if end != 0 || !reader.into_inner().is_empty() {
        return Err(Error::Compression);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_rejects_bad_gzip_members_and_unbounded_fields() {
        // gzip member must match its crc and consume the whole file
        {
            use std::io::Write;

            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(b"valid").unwrap();
            let compressed = encoder.finish().unwrap();
            let mut output = [0; 5];
            assert!(inflate(&compressed, &mut output).is_ok());
            assert_eq!(&output, b"valid");

            let mut twice = compressed.clone();
            twice.extend_from_slice(&compressed);
            assert!(inflate(&twice, &mut output).is_err());

            let mut bad_crc = compressed;
            let position = bad_crc.len() - 8;
            bad_crc[position] ^= 1;
            assert!(inflate(&bad_crc, &mut output).is_err());
        }
        // field rejects unbounded lengths and varints
        {
            assert!(field(&mut [0x12, 8, 0].as_slice()).is_err());
            assert!(field(&mut [0x80; 10].as_slice()).is_err());
            assert!(field(&mut [0x13].as_slice()).is_err());
            assert!(field(&mut [0].as_slice()).is_err());
            assert!(text(&[0xED, 0xA0, 0x80]).is_err());
        }
    }
}
