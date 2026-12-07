use std::io::{Read, Write};

use crate::error::{PageVmError, Result};

/// Fixed bit-width packed array of `u32` integers for minimal sampled SA/ISA footprint.
#[derive(Debug, Clone)]
pub struct PackedInts {
    len: u32,
    width: u8,
    data: Vec<u64>,
}

impl PackedInts {
    pub fn from_slice(values: &[u32]) -> Self {
        let len = values.len() as u32;
        if values.is_empty() {
            return Self {
                len: 0,
                width: 0,
                data: Vec::new(),
            };
        }
        let max_val = values.iter().copied().max().unwrap_or(0);
        let width = if max_val == 0 {
            0
        } else {
            (32 - max_val.leading_zeros()) as u8
        };
        if width == 0 {
            return Self {
                len,
                width: 0,
                data: Vec::new(),
            };
        }

        let total_bits = values.len() * (width as usize);
        let num_words = total_bits.div_ceil(64) + 1; // +1 sentinel word avoids branch on read
        let mut data = vec![0u64; num_words];
        let w = width as usize;

        for (i, &val) in values.iter().enumerate() {
            let bit_pos = i * w;
            let word_idx = bit_pos >> 6;
            let bit_off = bit_pos & 63;
            let v = val as u64;
            data[word_idx] |= v << bit_off;
            if bit_off + w > 64 {
                data[word_idx + 1] |= v >> (64 - bit_off);
            }
        }

        Self { len, width, data }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, idx: usize) -> u32 {
        debug_assert!(idx < self.len as usize);
        if self.width == 0 {
            return 0;
        }
        let w = self.width as usize;
        let bit_pos = idx * w;
        let word_idx = bit_pos >> 6;
        let bit_off = bit_pos & 63;
        let mask = if w == 32 {
            u32::MAX as u64
        } else {
            (1u64 << w) - 1
        };
        let mut val = unsafe { *self.data.get_unchecked(word_idx) } >> bit_off;
        if bit_off + w > 64 {
            val |= unsafe { *self.data.get_unchecked(word_idx + 1) } << (64 - bit_off);
        }
        (val & mask) as u32
    }

    pub fn byte_size(&self) -> usize {
        9 + self.data.len() * 8
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        w.write_all(&self.len.to_le_bytes())?;
        w.write_all(&[self.width])?;
        w.write_all(&(self.data.len() as u32).to_le_bytes())?;
        for &word in &self.data {
            w.write_all(&word.to_le_bytes())?;
        }
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self> {
        let mut hdr = [0u8; 9];
        r.read_exact(&mut hdr)?;
        let len = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let width = hdr[4];
        let num_words = u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize;
        if width > 32 {
            return Err(PageVmError::Format(format!(
                "invalid packed width: {width}"
            )));
        }
        let mut buf = vec![0u8; num_words * 8];
        r.read_exact(&mut buf)?;
        let mut data = Vec::with_capacity(num_words);
        for chunk in buf.chunks_exact(8) {
            data.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        Ok(Self { len, width, data })
    }
}
