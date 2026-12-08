use std::io::{Read, Write};
use std::sync::Arc;

use crate::error::{PageVmError, Result};
use crate::index::mmap::{AlignedBuf, MmapRegion};

/// Fixed bit-width packed array of `u32` integers for minimal sampled SA/ISA footprint.
/// Supports both heap-owned `Vec<u64>` and zero-copy 8-byte-aligned `mmap` backing storage.
#[derive(Debug, Clone)]
pub struct PackedInts {
    len: u32,
    width: u8,
    data: AlignedBuf<u64>,
}

fn validate_packed_header(len: u32, width: u8, num_words: usize) -> Result<()> {
    if width > 32 {
        return Err(PageVmError::Format(format!(
            "invalid packed width: {width}"
        )));
    }
    if len > 0 && width > 0 {
        let total_bits = (len as usize)
            .checked_mul(width as usize)
            .ok_or_else(|| PageVmError::Format("packed bit length overflow".into()))?;
        let min_words = total_bits.div_ceil(64) + 1; // +1 sentinel word for branchless unaligned get
        if num_words < min_words {
            return Err(PageVmError::Format(format!(
                "corrupt packed array word count: got {num_words}, need at least {min_words}"
            )));
        }
    }
    Ok(())
}

impl PackedInts {
    pub fn from_slice(values: &[u32]) -> Self {
        let len = values.len() as u32;
        if values.is_empty() {
            return Self {
                len: 0,
                width: 0,
                data: AlignedBuf::empty(),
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
                data: AlignedBuf::empty(),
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

        Self {
            len,
            width,
            data: AlignedBuf::from_vec(data),
        }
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
    pub fn is_mmap_backed(&self) -> bool {
        self.data.is_mapped()
    }

    #[inline]
    pub fn get(&self, idx: usize) -> u32 {
        debug_assert!(idx < self.len as usize);
        if self.width == 0 {
            return 0;
        }
        let words = self.data.as_slice();
        let w = self.width as usize;
        let bit_pos = idx * w;
        let word_idx = bit_pos >> 6;
        let bit_off = bit_pos & 63;
        let mask = if w == 32 {
            u32::MAX as u64
        } else {
            (1u64 << w) - 1
        };
        let mut val = unsafe { *words.get_unchecked(word_idx) } >> bit_off;
        if bit_off + w > 64 {
            val |= unsafe { *words.get_unchecked(word_idx + 1) } << (64 - bit_off);
        }
        (val & mask) as u32
    }

    /// Serialized footprint using the legacy unaligned 9-byte header (`PVM1` v3).
    pub fn byte_size(&self) -> usize {
        9 + self.data.len() * 8
    }

    /// Serialized footprint using the 8-byte-aligned 16-byte header (`PVM1` v4).
    pub fn aligned_byte_size(&self) -> usize {
        16 + self.data.len() * 8
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        self.write_with_alignment(w, false)
    }

    pub(crate) fn write_aligned_to<W: Write>(&self, w: &mut W) -> Result<()> {
        self.write_with_alignment(w, true)
    }

    fn write_with_alignment<W: Write>(&self, w: &mut W, aligned: bool) -> Result<()> {
        let words = self.data.as_slice();
        w.write_all(&self.len.to_le_bytes())?;
        w.write_all(&[self.width])?;
        if aligned {
            w.write_all(&[0u8; 3])?;
            w.write_all(&(words.len() as u32).to_le_bytes())?;
            w.write_all(&0u32.to_le_bytes())?;
        } else {
            w.write_all(&(words.len() as u32).to_le_bytes())?;
        }
        for &word in words {
            w.write_all(&word.to_le_bytes())?;
        }
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self> {
        Self::read_with_alignment(r, false)
    }

    pub(crate) fn read_aligned_from<R: Read>(r: &mut R) -> Result<Self> {
        Self::read_with_alignment(r, true)
    }

    fn read_with_alignment<R: Read>(r: &mut R, aligned: bool) -> Result<Self> {
        let (len, width, num_words) = if aligned {
            let mut hdr = [0u8; 16];
            r.read_exact(&mut hdr)?;
            (
                u32::from_le_bytes(hdr[0..4].try_into().unwrap()),
                hdr[4],
                u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize,
            )
        } else {
            let mut hdr = [0u8; 9];
            r.read_exact(&mut hdr)?;
            (
                u32::from_le_bytes(hdr[0..4].try_into().unwrap()),
                hdr[4],
                u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize,
            )
        };
        validate_packed_header(len, width, num_words)?;
        let byte_len = num_words
            .checked_mul(8)
            .ok_or_else(|| PageVmError::Format("packed array byte length overflow".into()))?;
        let mut buf = vec![0u8; byte_len];
        r.read_exact(&mut buf)?;
        let mut data = Vec::with_capacity(num_words);
        for chunk in buf.chunks_exact(8) {
            data.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        Ok(Self {
            len,
            width,
            data: AlignedBuf::from_vec(data),
        })
    }

    pub(crate) fn from_mmap(
        region: &Arc<MmapRegion>,
        offset: &mut usize,
        limit: usize,
        aligned: bool,
    ) -> Result<Self> {
        let bytes = region.as_bytes();
        let hdr_size = if aligned { 16 } else { 9 };
        let hdr_end = offset
            .checked_add(hdr_size)
            .ok_or_else(|| PageVmError::Format("packed header offset overflow".into()))?;
        if hdr_end > limit || hdr_end > bytes.len() {
            return Err(PageVmError::Format("truncated packed header".into()));
        }
        let len = u32::from_le_bytes(bytes[*offset..*offset + 4].try_into().unwrap());
        let width = bytes[*offset + 4];
        let num_words = if aligned {
            u32::from_le_bytes(bytes[*offset + 8..*offset + 12].try_into().unwrap()) as usize
        } else {
            u32::from_le_bytes(bytes[*offset + 5..*offset + 9].try_into().unwrap()) as usize
        };
        validate_packed_header(len, width, num_words)?;

        let byte_len = num_words
            .checked_mul(8)
            .ok_or_else(|| PageVmError::Format("packed array byte length overflow".into()))?;
        let data_end = hdr_end
            .checked_add(byte_len)
            .ok_or_else(|| PageVmError::Format("packed data offset overflow".into()))?;
        if data_end > limit || data_end > bytes.len() {
            return Err(PageVmError::Format("truncated packed mmap payload".into()));
        }

        #[cfg(target_endian = "little")]
        let data = match unsafe { AlignedBuf::<u64>::try_from_mmap(region, hdr_end, num_words)? } {
            Some(mapped) => mapped,
            None => decode_words(&bytes[hdr_end..data_end], num_words),
        };
        #[cfg(not(target_endian = "little"))]
        let data = decode_words(&bytes[hdr_end..data_end], num_words);

        *offset = data_end;
        Ok(Self { len, width, data })
    }
}

fn decode_words(raw: &[u8], num_words: usize) -> AlignedBuf<u64> {
    let mut data = Vec::with_capacity(num_words);
    for chunk in raw.chunks_exact(8) {
        data.push(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    AlignedBuf::from_vec(data)
}
