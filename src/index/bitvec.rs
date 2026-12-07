use std::io::{Read, Write};

use crate::error::{PageVmError, Result};

const TAG_ZERO: u32 = 0;
const TAG_ONE: u32 = 1;
const TAG_RAW: u32 = 2;

/// 12-byte superblock covering 1024 bits (16 x u64 words).
/// Any all-zero or all-one 64-bit word is elided completely (0 payload bytes),
/// exploiting the long runs produced by the Burrows-Wheeler Transform.
#[derive(Debug, Clone, Copy, Default)]
struct SuperBlock {
    rank_base: u32,
    payload_base: u32,
    tags: u32, // 16 x 2-bit tags
}

/// Succinct bitvector with uniform-word elision and O(1) superblock rank/access.
#[derive(Debug, Clone)]
pub struct CompactBitVec {
    total_bits: u32,
    total_ones: u32,
    superblocks: Vec<SuperBlock>,
    payload: Vec<u64>,
}

impl CompactBitVec {
    /// Build a compact bitvector from packed little-endian bit words (`bit i` is `(words[i/64] >> (i%64)) & 1`).
    pub fn from_words(total_bits: usize, words: &[u64]) -> Self {
        let total_bits_u32 = total_bits as u32;
        if total_bits == 0 {
            return Self {
                total_bits: 0,
                total_ones: 0,
                superblocks: Vec::new(),
                payload: Vec::new(),
            };
        }

        let num_words = total_bits.div_ceil(64);
        let num_sb = num_words.div_ceil(16);
        let mut superblocks = Vec::with_capacity(num_sb);
        let mut payload = Vec::new();
        let mut cum_ones: u32 = 0;

        for sb_idx in 0..num_sb {
            let word_start = sb_idx * 16;
            let word_end = (word_start + 16).min(num_words);
            let mut sb = SuperBlock {
                rank_base: cum_ones,
                payload_base: payload.len() as u32,
                tags: 0,
            };

            for (k, w_idx) in (word_start..word_end).enumerate() {
                let mut w = words[w_idx];
                let valid_bits = (total_bits - w_idx * 64).min(64);
                let full_mask = if valid_bits == 64 {
                    u64::MAX
                } else {
                    (1u64 << valid_bits) - 1
                };
                w &= full_mask;

                let tag = if w == 0 {
                    TAG_ZERO
                } else if w == full_mask {
                    cum_ones += valid_bits as u32;
                    TAG_ONE
                } else {
                    cum_ones += w.count_ones();
                    payload.push(w);
                    TAG_RAW
                };
                sb.tags |= tag << (k * 2);
            }

            superblocks.push(sb);
        }

        Self {
            total_bits: total_bits_u32,
            total_ones: cum_ones,
            superblocks,
            payload,
        }
    }

    #[inline]
    pub fn len(&self) -> u32 {
        self.total_bits
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_bits == 0
    }

    #[inline]
    pub fn total_ones(&self) -> u32 {
        self.total_ones
    }

    #[inline]
    pub fn total_zeros(&self) -> u32 {
        self.total_bits - self.total_ones
    }

    /// Number of `1` bits in `[0, pos)`.
    #[inline]
    pub fn rank1(&self, pos: u32) -> u32 {
        if pos == 0 {
            return 0;
        }
        if pos >= self.total_bits {
            return self.total_ones;
        }

        let sb_idx = (pos >> 10) as usize;
        let blk = ((pos >> 6) & 15) as usize;
        let rem = pos & 63;

        let sb = unsafe { *self.superblocks.get_unchecked(sb_idx) };
        let mut r = sb.rank_base;
        let mut p = sb.payload_base as usize;
        let mut tags = sb.tags;

        for _ in 0..blk {
            match tags & 3 {
                TAG_ZERO => {}
                TAG_ONE => r += 64,
                _ => {
                    r += unsafe { *self.payload.get_unchecked(p) }.count_ones();
                    p += 1;
                }
            }
            tags >>= 2;
        }

        if rem > 0 {
            match tags & 3 {
                TAG_ZERO => {}
                TAG_ONE => r += rem,
                _ => {
                    let w = unsafe { *self.payload.get_unchecked(p) };
                    let mask = (1u64 << rem) - 1;
                    r += (w & mask).count_ones();
                }
            }
        }

        r
    }

    /// Number of `0` bits in `[0, pos)`.
    #[inline]
    pub fn rank0(&self, pos: u32) -> u32 {
        let clamped = pos.min(self.total_bits);
        clamped - self.rank1(clamped)
    }

    /// Returns `(bit[pos], rank1(pos))` in a single superblock pass.
    /// Panics in debug mode if `pos >= self.total_bits`.
    #[inline]
    pub fn access_and_rank1(&self, pos: u32) -> (bool, u32) {
        debug_assert!(pos < self.total_bits);
        let sb_idx = (pos >> 10) as usize;
        let blk = ((pos >> 6) & 15) as usize;
        let rem = pos & 63;

        let sb = unsafe { *self.superblocks.get_unchecked(sb_idx) };
        let mut r = sb.rank_base;
        let mut p = sb.payload_base as usize;
        let mut tags = sb.tags;

        for _ in 0..blk {
            match tags & 3 {
                TAG_ZERO => {}
                TAG_ONE => r += 64,
                _ => {
                    r += unsafe { *self.payload.get_unchecked(p) }.count_ones();
                    p += 1;
                }
            }
            tags >>= 2;
        }

        match tags & 3 {
            TAG_ZERO => (false, r),
            TAG_ONE => (true, r + rem),
            _ => {
                let w = unsafe { *self.payload.get_unchecked(p) };
                let mask = (1u64 << rem) - 1;
                let bit = ((w >> rem) & 1) != 0;
                (bit, r + (w & mask).count_ones())
            }
        }
    }

    /// Exact serialized byte footprint.
    pub fn byte_size(&self) -> usize {
        16 + self.superblocks.len() * 12 + self.payload.len() * 8
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        w.write_all(&self.total_bits.to_le_bytes())?;
        w.write_all(&self.total_ones.to_le_bytes())?;
        w.write_all(&(self.superblocks.len() as u32).to_le_bytes())?;
        w.write_all(&(self.payload.len() as u32).to_le_bytes())?;
        for sb in &self.superblocks {
            w.write_all(&sb.rank_base.to_le_bytes())?;
            w.write_all(&sb.payload_base.to_le_bytes())?;
            w.write_all(&sb.tags.to_le_bytes())?;
        }
        for &word in &self.payload {
            w.write_all(&word.to_le_bytes())?;
        }
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self> {
        let mut hdr = [0u8; 16];
        r.read_exact(&mut hdr)?;
        let total_bits = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let total_ones = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let num_sb = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        let num_payload = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;

        if total_ones > total_bits {
            return Err(PageVmError::Format("corrupt bitvec header".into()));
        }

        let mut sb_buf = vec![0u8; num_sb * 12];
        r.read_exact(&mut sb_buf)?;
        let mut superblocks = Vec::with_capacity(num_sb);
        for chunk in sb_buf.chunks_exact(12) {
            superblocks.push(SuperBlock {
                rank_base: u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                payload_base: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                tags: u32::from_le_bytes(chunk[8..12].try_into().unwrap()),
            });
        }

        let mut p_buf = vec![0u8; num_payload * 8];
        r.read_exact(&mut p_buf)?;
        let mut payload = Vec::with_capacity(num_payload);
        for chunk in p_buf.chunks_exact(8) {
            payload.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }

        Ok(Self {
            total_bits,
            total_ones,
            superblocks,
            payload,
        })
    }
}
