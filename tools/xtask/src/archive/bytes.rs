use aes::cipher::{BlockDecrypt, generic_array::GenericArray};
use anyhow::{Result, anyhow, bail};

pub struct Bytes<'a> {
    pub rest: &'a [u8],
}

impl<'a> Bytes<'a> {
    pub fn new(rest: &'a [u8]) -> Self {
        Self { rest }
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (start, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or_else(|| anyhow!("truncated_archive_header"))?;
        self.rest = rest;
        Ok(start)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    pub fn rar_int(&mut self) -> Result<u64> {
        let mut value = 0;
        for shift in (0..=63).step_by(7) {
            let byte = self.u8()?;
            if shift == 63 && byte > 1 {
                break;
            }
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(value);
            }
        }
        bail!("oversized_rar_integer")
    }

    pub fn seven_int(&mut self) -> Result<u64> {
        let mut prefix = self.u8()?;
        let mut value = 0;
        for shift in (0..64).step_by(8) {
            if prefix & 128 == 0 {
                return Ok(value | (u64::from(prefix >> (shift / 8)) << shift));
            }
            prefix <<= 1;
            value |= u64::from(self.u8()?) << shift;
        }
        Ok(value)
    }
}

pub fn cbc_decrypt(cipher: &impl BlockDecrypt, mut iv: [u8; 16], buffer: &mut [u8]) {
    debug_assert_eq!(buffer.len() % 16, 0);
    for chunk in buffer.chunks_exact_mut(16) {
        let previous: [u8; 16] = chunk.try_into().unwrap();
        cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
        chunk
            .iter_mut()
            .zip(iv)
            .for_each(|(byte, previous)| *byte ^= previous);
        iv.copy_from_slice(&previous);
    }
}
