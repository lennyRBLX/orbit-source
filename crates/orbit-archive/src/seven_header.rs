//! Decode the fixed 7z signature header and locate the next header.

use std::ops::Range;

use crate::SEVEN_SIGNATURE;

pub const SIGNATURE_HEADER_SIZE: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub enum StartHeaderError {
    Incomplete,
    Signature,
    Version,
    Checksum,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartHeader {
    /// A writer may leave these fields zero before it finishes the archive.
    Missing,
    Present(NextHeader),
}

#[derive(Debug, PartialEq, Eq)]
pub struct NextHeader {
    offset: u64,
    size: u64,
    crc: u32,
}

impl StartHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, StartHeaderError> {
        let bytes = bytes
            .first_chunk::<SIGNATURE_HEADER_SIZE>()
            .ok_or(StartHeaderError::Incomplete)?;
        if !bytes.starts_with(SEVEN_SIGNATURE) {
            return Err(StartHeaderError::Signature);
        }
        if bytes[6] != 0 {
            return Err(StartHeaderError::Version);
        }
        let start_crc = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let fields = &bytes[12..];
        if start_crc == 0 && fields.iter().all(|&byte| byte == 0) {
            return Ok(Self::Missing);
        }
        if crc32(fields) != start_crc {
            return Err(StartHeaderError::Checksum);
        }
        Ok(Self::Present(NextHeader {
            offset: u64::from_le_bytes(bytes[12..20].try_into().unwrap()),
            size: u64::from_le_bytes(bytes[20..28].try_into().unwrap()),
            crc: u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
        }))
    }
}

impl NextHeader {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn range(&self, archive_size: u64) -> Option<Range<u64>> {
        let start = (SIGNATURE_HEADER_SIZE as u64).checked_add(self.offset)?;
        let end = start.checked_add(self.size)?;
        (end <= archive_size).then_some(start..end)
    }

    pub fn verifies(&self, bytes: &[u8]) -> bool {
        bytes.len() as u64 == self.size && crc32(bytes) == self.crc
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature_header(offset: u64, size: u64, crc: u32) -> [u8; SIGNATURE_HEADER_SIZE] {
        let mut bytes = [0; SIGNATURE_HEADER_SIZE];
        bytes[..6].copy_from_slice(SEVEN_SIGNATURE);
        bytes[7] = 4;
        bytes[12..20].copy_from_slice(&offset.to_le_bytes());
        bytes[20..28].copy_from_slice(&size.to_le_bytes());
        bytes[28..32].copy_from_slice(&crc.to_le_bytes());
        let start_crc = crc32fast::hash(&bytes[12..]);
        bytes[8..12].copy_from_slice(&start_crc.to_le_bytes());
        bytes
    }

    #[test]
    fn checks_next_header_span_and_crc() {
        let body = b"header";
        let size = body.len() as u64;
        let bytes = signature_header(10, size, crc32fast::hash(body));
        let Ok(StartHeader::Present(next)) = StartHeader::parse(&bytes) else {
            panic!("expected a valid 7z start header");
        };
        assert_eq!(next.size(), size);
        assert_eq!(next.range(100), Some(42..48));
        assert_eq!(next.range(47), None);
        assert!(next.verifies(body));
        assert!(!next.verifies(b"HEADER"));

        for offset in [u64::MAX, u64::MAX - SIGNATURE_HEADER_SIZE as u64] {
            let bytes = signature_header(offset, size, 0);
            let Ok(StartHeader::Present(next)) = StartHeader::parse(&bytes) else {
                panic!("expected a valid 7z start header");
            };
            assert_eq!(next.range(u64::MAX), None);
        }
    }
}
