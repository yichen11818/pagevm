use std::io::{Read, Write};

use crate::error::{PageVmError, Result};

const TAG_ZERO: u64 = 0; // 0b00 — all-zero u64 word (0 payload bytes)
const TAG_ONE: u64 = 1; // 0b01 — all-one  u64 word (0 payload bytes)
const TAG_RAW: u64 = 2; // 0b10 — mixed    u64 word (8 payload bytes)

const EVEN_BITS: u64 = 0x5555_5555_5555_5555; // selects bit 0 of each 2-bit tag (TAG_ONE)
const ODD_BITS: u64 = 0xAAAA_AAAA_AAAA_AAAA; // selects bit 1 of each 2-bit tag (TAG_RAW)

/// 16-byte cache-line-friendly superblock covering 2048 bits (32 x u64 words).
/// Four superblocks fit exactly inside a 64-byte CPU cache line.
/// Any all-zero or all-one 64-bit word is elided completely (0 payload bytes),
/// exploiting the long runs produced by the Burrows-Wheeler Transform.
/// Tag metadata overhead is 6.25% (down from 9.38% with 1024-bit superblocks).
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
struct SuperBlock {
    rank_base: u32,
    payload_base: u32,
    tags: u64, // 32 x 2-bit tags
}

/// Succinct bitvector with uniform-word elision and SWAR bit-parallel popcount rank/access.
#[derive(Debug, Clone)]
pub struct CompactBitVec {
    total_bits: u32,
    total_ones: u32,
    superblocks: Vec<SuperBlock>,
    payload: Vec<u64>,
}

impl CompactBitVec {
    /// Build a compact bitvector from packed little-endian bit words
    /// (`bit i` is `(words[i/64] >> (i%64)) & 1`).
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
        let num_sb = num_words.div_ceil(32);
        let mut superblocks = Vec::with_capacity(num_sb);
        let mut payload = Vec::new();
        let mut cum_ones: u32 = 0;

        for sb_idx in 0..num_sb {
            let word_start = sb_idx * 32;
            let word_end = (word_start + 32).min(num_words);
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

        // Completely uniform bitvectors need zero superblocks and zero payload words.
        if cum_ones == 0 || cum_ones == total_bits_u32 {
            return Self {
                total_bits: total_bits_u32,
                total_ones: cum_ones,
                superblocks: Vec::new(),
                payload: Vec::new(),
            };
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

    /// Compute `(rank_before_blk, cur_word_tag, payload_index_for_blk)` via bidirectional SWAR popcnt.
    /// - For `blk <= 16` (or the final superblock), accumulates forward from `sb.rank_base`.
    /// - For `blk > 16` on any full superblock, subtracts backward from `superblocks[sb_idx + 1].rank_base`.
    ///
    /// Cuts worst-case payload word pops in half (31 -> 15, avg 7.75) with zero extra memory.
    #[inline(always)]
    fn prefix_before_word(&self, sb_idx: usize, blk: usize) -> (u32, u64, usize) {
        let sb = unsafe { *self.superblocks.get_unchecked(sb_idx) };
        let shift = (blk as u32) << 1; // blk in 0..32 => shift in 0..=62
        let cur_tag = (sb.tags >> shift) & 3;

        if blk <= 16 || sb_idx + 1 >= self.superblocks.len() {
            let pre_tags = sb.tags & ((1u64 << shift) - 1);
            let ones_words = (pre_tags & EVEN_BITS).count_ones();
            let raw_words = (pre_tags & ODD_BITS).count_ones() as usize;

            let mut r = sb.rank_base + (ones_words << 6);
            let base = sb.payload_base as usize;
            for j in 0..raw_words {
                r += unsafe { *self.payload.get_unchecked(base + j) }.count_ones();
            }
            (r, cur_tag, base + raw_words)
        } else {
            let next_sb = unsafe { *self.superblocks.get_unchecked(sb_idx + 1) };
            let tail_tags = sb.tags & (u64::MAX << shift);
            let tail_ones_words = (tail_tags & EVEN_BITS).count_ones();
            let tail_raw_words = (tail_tags & ODD_BITS).count_ones() as usize;

            let end_p = next_sb.payload_base as usize;
            let cur_p = end_p - tail_raw_words;
            let mut tail_ones = tail_ones_words << 6;
            for j in cur_p..end_p {
                tail_ones += unsafe { *self.payload.get_unchecked(j) }.count_ones();
            }
            (next_sb.rank_base - tail_ones, cur_tag, cur_p)
        }
    }

    /// Number of `1` bits in `[0, pos)`.
    #[inline]
    pub fn rank1(&self, pos: u32) -> u32 {
        if pos == 0 || self.total_ones == 0 {
            return 0;
        }
        if pos >= self.total_bits {
            return self.total_ones;
        }
        if self.total_ones == self.total_bits {
            return pos;
        }

        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (mut r, cur_tag, p) = self.prefix_before_word(sb_idx, blk);

        if rem > 0 {
            match cur_tag {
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
        if self.total_ones == 0 {
            return (false, 0);
        }
        if self.total_ones == self.total_bits {
            return (true, pos);
        }

        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (r, cur_tag, p) = self.prefix_before_word(sb_idx, blk);

        match cur_tag {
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
        16 + self.superblocks.len() * 16 + self.payload.len() * 8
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
        let is_uniform = total_bits == 0 || total_ones == 0 || total_ones == total_bits;
        let expected_sb = if is_uniform {
            0
        } else {
            (total_bits as usize).div_ceil(2048)
        };
        if num_sb != expected_sb {
            return Err(PageVmError::Format(format!(
                "corrupt bitvec superblock count: got {num_sb}, expected {expected_sb}"
            )));
        }

        let mut sb_buf = vec![0u8; num_sb * 16];
        r.read_exact(&mut sb_buf)?;
        let mut superblocks = Vec::with_capacity(num_sb);
        let mut expected_payload = 0usize;
        let mut prev_rank = 0u32;
        for chunk in sb_buf.chunks_exact(16) {
            let rank_base = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let payload_base = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let tags = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
            if ((tags & EVEN_BITS) & ((tags & ODD_BITS) >> 1)) != 0 {
                return Err(PageVmError::Format(
                    "corrupt bitvec tag value (0b11)".into(),
                ));
            }
            let raw_in_sb = (tags & ODD_BITS).count_ones() as usize;
            if payload_base as usize != expected_payload
                || expected_payload.saturating_add(raw_in_sb) > num_payload
                || rank_base < prev_rank
            {
                return Err(PageVmError::Format(
                    "corrupt bitvec superblock table".into(),
                ));
            }
            expected_payload += raw_in_sb;
            prev_rank = rank_base;
            superblocks.push(SuperBlock {
                rank_base,
                payload_base,
                tags,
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
