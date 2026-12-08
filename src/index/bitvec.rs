use std::io::{Read, Write};
use std::mem::{align_of, size_of};
use std::sync::Arc;

use crate::error::{PageVmError, Result};
use crate::index::mmap::{AlignedBuf, MmapRegion};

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

// Compile-time layout guard for zero-copy little-endian mmap slices (no padding bytes).
const _: () = assert!(size_of::<SuperBlock>() == 16 && align_of::<SuperBlock>() == 8);

// ---------------------------------------------------------------------------
// Runtime-detected SIMD / hardware popcount kernels (zero external crates)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
pub(crate) mod simd_x86 {
    use std::sync::atomic::{AtomicU8, Ordering};

    pub const MODE_SCALAR: u8 = 1;
    pub const MODE_POPCNT: u8 = 2;
    pub const MODE_AVX2: u8 = 3;

    static MODE: AtomicU8 = AtomicU8::new(0);

    #[cold]
    fn detect() -> u8 {
        let m = if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("popcnt")
        {
            MODE_AVX2
        } else if std::is_x86_feature_detected!("popcnt") {
            MODE_POPCNT
        } else {
            MODE_SCALAR
        };
        MODE.store(m, Ordering::Relaxed);
        m
    }

    #[inline(always)]
    pub fn mode() -> u8 {
        let m = MODE.load(Ordering::Relaxed);
        if m != 0 {
            m
        } else {
            detect()
        }
    }

    /// 256-bit AVX2 `vpshufb` + `vpsadbw` (Muła–Kurz–Lemire) popcount with hardware `popcnt` tail.
    /// Kept out-of-line so hot wavelet-walk loops with short BWT runs avoid `ymm` register spills
    /// and per-call `vzeroupper` penalties, while dense blocks and `popcount_slice` hit AVX2 cleanly.
    ///
    /// # Safety
    /// Caller must ensure `avx2` and `popcnt` CPU features are available.
    #[inline(never)]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    pub unsafe fn popcount_slice_avx2(words: &[u64]) -> u32 {
        use std::arch::x86_64::*;

        let n = words.len();
        let mut i = 0usize;
        let mut total = 0u64;

        if n >= 4 {
            let lookup = _mm256_setr_epi8(
                0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4, 0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3,
                2, 3, 3, 4,
            );
            let low_mask = _mm256_set1_epi8(0x0f);
            let zero = _mm256_setzero_si256();
            let mut acc = zero;
            let ptr = words.as_ptr() as *const __m256i;
            let vec_limit = n & !3;

            // Up to 31 vectors per inner loop: max byte value is 31 * 8 = 248 <= 255 (no u8 overflow).
            while i < vec_limit {
                let batch_end = (i + 31 * 4).min(vec_limit);
                let mut local = zero;
                while i < batch_end {
                    let v = _mm256_loadu_si256(ptr.add(i >> 2));
                    let lo = _mm256_and_si256(v, low_mask);
                    let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), low_mask);
                    let pc = _mm256_add_epi8(
                        _mm256_shuffle_epi8(lookup, lo),
                        _mm256_shuffle_epi8(lookup, hi),
                    );
                    local = _mm256_add_epi8(local, pc);
                    i += 4;
                }
                acc = _mm256_add_epi64(acc, _mm256_sad_epu8(local, zero));
            }

            let mut lanes = [0u64; 4];
            _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, acc);
            total += lanes[0] + lanes[1] + lanes[2] + lanes[3];
        }

        while i < n {
            total += words.get_unchecked(i).count_ones() as u64;
            i += 1;
        }
        total as u32
    }

    /// Hardware scalar `popcnt` over a slice of `u64` words (4-way unrolled for ILP).
    ///
    /// # Safety
    /// Caller must ensure the `popcnt` CPU feature is available.
    #[inline]
    #[target_feature(enable = "popcnt")]
    pub unsafe fn popcount_slice_popcnt(words: &[u64]) -> u32 {
        let mut s0 = 0u32;
        let mut s1 = 0u32;
        let mut s2 = 0u32;
        let mut s3 = 0u32;
        let mut chunks = words.chunks_exact(4);
        for c in chunks.by_ref() {
            s0 += c[0].count_ones();
            s1 += c[1].count_ones();
            s2 += c[2].count_ones();
            s3 += c[3].count_ones();
        }
        let mut sum = (s0 + s1) + (s2 + s3);
        for &w in chunks.remainder() {
            sum += w.count_ones();
        }
        sum
    }

    /// Full `rank1` compiled with `avx2` + `popcnt` so tag, payload, and mask counts all use
    /// native instructions without per-word dispatch overhead. Marked `#[inline]` so callers
    /// annotated with matching `#[target_feature]` (e.g. `HuffmanWaveletTree`) inline the whole walk.
    ///
    /// # Safety
    /// Caller must ensure `avx2` and `popcnt` are available, `sb_idx < sbs.len()`, and validated
    /// superblock payload invariants hold.
    #[inline]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    pub(super) unsafe fn rank1_avx2(sbs: &[super::SuperBlock], payload: &[u64], pos: u32) -> u32 {
        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (mut r, cur_tag, p) = prefix_before_word_avx2(sbs, payload, sb_idx, blk);
        if rem > 0 {
            match cur_tag {
                super::TAG_ZERO => {}
                super::TAG_ONE => r += rem,
                _ => {
                    let w = *payload.get_unchecked(p);
                    r += (w & ((1u64 << rem) - 1)).count_ones();
                }
            }
        }
        r
    }

    /// Full `access_and_rank1` compiled with `avx2` + `popcnt`.
    ///
    /// # Safety
    /// Same preconditions as [`rank1_avx2`].
    #[inline]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    pub(super) unsafe fn access_and_rank1_avx2(
        sbs: &[super::SuperBlock],
        payload: &[u64],
        pos: u32,
    ) -> (bool, u32) {
        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (r, cur_tag, p) = prefix_before_word_avx2(sbs, payload, sb_idx, blk);
        match cur_tag {
            super::TAG_ZERO => (false, r),
            super::TAG_ONE => (true, r + rem),
            _ => {
                let w = *payload.get_unchecked(p);
                let bit = ((w >> rem) & 1) != 0;
                (bit, r + (w & ((1u64 << rem) - 1)).count_ones())
            }
        }
    }

    #[inline(always)]
    unsafe fn prefix_before_word_avx2(
        sbs: &[super::SuperBlock],
        payload: &[u64],
        sb_idx: usize,
        blk: usize,
    ) -> (u32, u64, usize) {
        let sb = *sbs.get_unchecked(sb_idx);
        let shift = (blk as u32) << 1;
        let cur_tag = (sb.tags >> shift) & 3;

        if blk <= 16 || sb_idx + 1 >= sbs.len() {
            let pre_tags = sb.tags & ((1u64 << shift) - 1);
            let ones_words = (pre_tags & super::EVEN_BITS).count_ones();
            let raw_words = (pre_tags & super::ODD_BITS).count_ones() as usize;
            let base = sb.payload_base as usize;
            let slice = payload.get_unchecked(base..base + raw_words);
            let bits = if raw_words >= 12 {
                popcount_slice_avx2(slice)
            } else {
                popcount_slice_popcnt(slice)
            };
            (
                sb.rank_base + (ones_words << 6) + bits,
                cur_tag,
                base + raw_words,
            )
        } else {
            let next_sb = *sbs.get_unchecked(sb_idx + 1);
            let tail_tags = sb.tags & (u64::MAX << shift);
            let tail_ones_words = (tail_tags & super::EVEN_BITS).count_ones();
            let tail_raw_words = (tail_tags & super::ODD_BITS).count_ones() as usize;
            let end_p = next_sb.payload_base as usize;
            let cur_p = end_p - tail_raw_words;
            let slice = payload.get_unchecked(cur_p..end_p);
            let bits = if tail_raw_words >= 12 {
                popcount_slice_avx2(slice)
            } else {
                popcount_slice_popcnt(slice)
            };
            (
                next_sb.rank_base - ((tail_ones_words << 6) + bits),
                cur_tag,
                cur_p,
            )
        }
    }

    /// Full `rank1` compiled with scalar hardware `popcnt` (for pre-AVX2 x86_64 CPUs).
    ///
    /// # Safety
    /// Caller must ensure `popcnt` is available and superblock invariants hold.
    #[inline]
    #[target_feature(enable = "popcnt")]
    pub(super) unsafe fn rank1_popcnt(sbs: &[super::SuperBlock], payload: &[u64], pos: u32) -> u32 {
        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (mut r, cur_tag, p) =
            super::prefix_before_word_scalar_inline(sbs, payload, sb_idx, blk);
        if rem > 0 {
            match cur_tag {
                super::TAG_ZERO => {}
                super::TAG_ONE => r += rem,
                _ => {
                    let w = *payload.get_unchecked(p);
                    r += (w & ((1u64 << rem) - 1)).count_ones();
                }
            }
        }
        r
    }

    /// Full `access_and_rank1` compiled with scalar hardware `popcnt`.
    ///
    /// # Safety
    /// Same preconditions as [`rank1_popcnt`].
    #[inline]
    #[target_feature(enable = "popcnt")]
    pub(super) unsafe fn access_and_rank1_popcnt(
        sbs: &[super::SuperBlock],
        payload: &[u64],
        pos: u32,
    ) -> (bool, u32) {
        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (r, cur_tag, p) = super::prefix_before_word_scalar_inline(sbs, payload, sb_idx, blk);
        match cur_tag {
            super::TAG_ZERO => (false, r),
            super::TAG_ONE => (true, r + rem),
            _ => {
                let w = *payload.get_unchecked(p);
                let bit = ((w >> rem) & 1) != 0;
                (bit, r + (w & ((1u64 << rem) - 1)).count_ones())
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod simd_neon {
    /// 128-bit NEON `vcntq_u8` popcount with pairwise widening accumulation.
    ///
    /// # Safety
    /// NEON is standard on all `aarch64` targets.
    #[target_feature(enable = "neon")]
    pub unsafe fn popcount_slice_neon(words: &[u64]) -> u32 {
        use std::arch::aarch64::*;

        let n = words.len();
        let mut i = 0usize;
        let mut total = 0u64;

        if n >= 2 {
            let ptr = words.as_ptr() as *const u8;
            let vec_limit = n & !1;
            let mut acc = vdupq_n_u64(0);
            // Up to 31 vectors per inner loop: 31 * 8 = 248 <= 255 (no u8 overflow).
            while i < vec_limit {
                let batch_end = (i + 31 * 2).min(vec_limit);
                let mut local = vdupq_n_u8(0);
                while i < batch_end {
                    let v = vld1q_u8(ptr.add(i * 8));
                    local = vaddq_u8(local, vcntq_u8(v));
                    i += 2;
                }
                let s16 = vpaddlq_u8(local);
                let s32 = vpaddlq_u16(s16);
                acc = vaddq_u64(acc, vpaddlq_u32(s32));
            }
            let mut lanes = [0u64; 2];
            vst1q_u64(lanes.as_mut_ptr(), acc);
            total += lanes[0] + lanes[1];
        }

        while i < n {
            total += words.get_unchecked(i).count_ones() as u64;
            i += 1;
        }
        total as u32
    }
}

/// Name of the active runtime-selected popcount kernel on this CPU.
pub fn active_popcount_kernel() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        match simd_x86::mode() {
            simd_x86::MODE_AVX2 => "avx2+popcnt",
            simd_x86::MODE_POPCNT => "popcnt",
            _ => "scalar",
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        "neon"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        "scalar"
    }
}

/// Pure scalar SWAR popcount over a `u64` slice (reference fallback).
#[inline]
pub fn popcount_slice_scalar(words: &[u64]) -> u32 {
    let mut r = 0u32;
    for &w in words {
        r += w.count_ones();
    }
    r
}

/// Popcount over a `u64` slice dispatched to the fastest runtime-detected SIMD/hardware kernel.
#[inline]
pub fn popcount_slice(words: &[u64]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        match simd_x86::mode() {
            simd_x86::MODE_AVX2 => {
                // SAFETY: `simd_x86::mode()` verified `avx2` and `popcnt`.
                unsafe { simd_x86::popcount_slice_avx2(words) }
            }
            simd_x86::MODE_POPCNT => {
                // SAFETY: `simd_x86::mode()` verified `popcnt`.
                unsafe { simd_x86::popcount_slice_popcnt(words) }
            }
            _ => popcount_slice_scalar(words),
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is always available on `aarch64`.
        unsafe { simd_neon::popcount_slice_neon(words) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        popcount_slice_scalar(words)
    }
}

/// Direct AVX2 `vpshufb` slice popcount entrypoint (available when CPU reports `avx2` + `popcnt`).
#[cfg(target_arch = "x86_64")]
pub fn popcount_slice_avx2_if_supported(words: &[u64]) -> Option<u32> {
    if simd_x86::mode() == simd_x86::MODE_AVX2 {
        Some(unsafe { simd_x86::popcount_slice_avx2(words) })
    } else {
        None
    }
}

/// Direct hardware `popcnt` slice entrypoint (available when CPU reports `popcnt`).
#[cfg(target_arch = "x86_64")]
pub fn popcount_slice_popcnt_if_supported(words: &[u64]) -> Option<u32> {
    if simd_x86::mode() >= simd_x86::MODE_POPCNT {
        Some(unsafe { simd_x86::popcount_slice_popcnt(words) })
    } else {
        None
    }
}

#[inline(always)]
unsafe fn prefix_before_word_scalar_inline(
    sbs: &[SuperBlock],
    payload: &[u64],
    sb_idx: usize,
    blk: usize,
) -> (u32, u64, usize) {
    let sb = *sbs.get_unchecked(sb_idx);
    let shift = (blk as u32) << 1; // blk in 0..32 => shift in 0..=62
    let cur_tag = (sb.tags >> shift) & 3;

    if blk <= 16 || sb_idx + 1 >= sbs.len() {
        let pre_tags = sb.tags & ((1u64 << shift) - 1);
        let ones_words = (pre_tags & EVEN_BITS).count_ones();
        let raw_words = (pre_tags & ODD_BITS).count_ones() as usize;

        let mut r = sb.rank_base + (ones_words << 6);
        let base = sb.payload_base as usize;
        #[cfg(target_arch = "aarch64")]
        {
            if raw_words >= 4 {
                r += simd_neon::popcount_slice_neon(payload.get_unchecked(base..base + raw_words));
            } else {
                for j in 0..raw_words {
                    r += payload.get_unchecked(base + j).count_ones();
                }
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            for j in 0..raw_words {
                r += payload.get_unchecked(base + j).count_ones();
            }
        }
        (r, cur_tag, base + raw_words)
    } else {
        let next_sb = *sbs.get_unchecked(sb_idx + 1);
        let tail_tags = sb.tags & (u64::MAX << shift);
        let tail_ones_words = (tail_tags & EVEN_BITS).count_ones();
        let tail_raw_words = (tail_tags & ODD_BITS).count_ones() as usize;

        let end_p = next_sb.payload_base as usize;
        let cur_p = end_p - tail_raw_words;
        let mut tail_ones = tail_ones_words << 6;
        #[cfg(target_arch = "aarch64")]
        {
            if tail_raw_words >= 4 {
                tail_ones += simd_neon::popcount_slice_neon(payload.get_unchecked(cur_p..end_p));
            } else {
                for j in cur_p..end_p {
                    tail_ones += payload.get_unchecked(j).count_ones();
                }
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            for j in cur_p..end_p {
                tail_ones += payload.get_unchecked(j).count_ones();
            }
        }
        (next_sb.rank_base - tail_ones, cur_tag, cur_p)
    }
}

/// Validate superblock tags (`0b11` rejected), payload continuity, bounds, and rank monotonicity.
fn validate_superblocks(sbs: &[SuperBlock], num_payload: usize) -> Result<()> {
    let mut expected_payload = 0usize;
    let mut prev_rank = 0u32;
    for sb in sbs {
        if ((sb.tags & EVEN_BITS) & ((sb.tags & ODD_BITS) >> 1)) != 0 {
            return Err(PageVmError::Format(
                "corrupt bitvec tag value (0b11)".into(),
            ));
        }
        let raw_in_sb = (sb.tags & ODD_BITS).count_ones() as usize;
        if sb.payload_base as usize != expected_payload
            || expected_payload.saturating_add(raw_in_sb) > num_payload
            || sb.rank_base < prev_rank
        {
            return Err(PageVmError::Format(
                "corrupt bitvec superblock table".into(),
            ));
        }
        expected_payload += raw_in_sb;
        prev_rank = sb.rank_base;
    }
    Ok(())
}

/// Succinct bitvector with uniform-word elision, bidirectional SIMD/SWAR popcount rank/access,
/// and optional zero-copy `mmap` backing storage.
#[derive(Debug, Clone)]
pub struct CompactBitVec {
    total_bits: u32,
    total_ones: u32,
    superblocks: AlignedBuf<SuperBlock>,
    payload: AlignedBuf<u64>,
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
                superblocks: AlignedBuf::empty(),
                payload: AlignedBuf::empty(),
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
                superblocks: AlignedBuf::empty(),
                payload: AlignedBuf::empty(),
            };
        }

        Self {
            total_bits: total_bits_u32,
            total_ones: cum_ones,
            superblocks: AlignedBuf::from_vec(superblocks),
            payload: AlignedBuf::from_vec(payload),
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

    /// Whether the non-empty superblock/payload storage is backed by a zero-copy `mmap` region.
    #[inline]
    pub fn is_mmap_backed(&self) -> bool {
        self.superblocks.is_mapped() || self.payload.is_mapped()
    }

    /// Inlineable `rank1` for callers already inside an `avx2+popcnt` target-feature region.
    ///
    /// # Safety
    /// Caller must ensure `avx2` and `popcnt` are enabled.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    pub(crate) unsafe fn rank1_in_avx2(&self, pos: u32) -> u32 {
        if pos == 0 || self.total_ones == 0 {
            return 0;
        }
        if pos >= self.total_bits {
            return self.total_ones;
        }
        if self.total_ones == self.total_bits {
            return pos;
        }
        simd_x86::rank1_avx2(self.superblocks.as_slice(), self.payload.as_slice(), pos)
    }

    /// Inlineable `rank1` for callers already inside a `popcnt` target-feature region.
    ///
    /// # Safety
    /// Caller must ensure `popcnt` is enabled.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[target_feature(enable = "popcnt")]
    pub(crate) unsafe fn rank1_in_popcnt(&self, pos: u32) -> u32 {
        if pos == 0 || self.total_ones == 0 {
            return 0;
        }
        if pos >= self.total_bits {
            return self.total_ones;
        }
        if self.total_ones == self.total_bits {
            return pos;
        }
        simd_x86::rank1_popcnt(self.superblocks.as_slice(), self.payload.as_slice(), pos)
    }

    /// Inlineable `access_and_rank1` for callers already inside an `avx2+popcnt` region.
    ///
    /// # Safety
    /// Caller must ensure `avx2` and `popcnt` are enabled and `pos < self.total_bits`.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    pub(crate) unsafe fn access_and_rank1_in_avx2(&self, pos: u32) -> (bool, u32) {
        if self.total_ones == 0 {
            return (false, 0);
        }
        if self.total_ones == self.total_bits {
            return (true, pos);
        }
        simd_x86::access_and_rank1_avx2(self.superblocks.as_slice(), self.payload.as_slice(), pos)
    }

    /// Inlineable `access_and_rank1` for callers already inside a `popcnt` region.
    ///
    /// # Safety
    /// Caller must ensure `popcnt` is enabled and `pos < self.total_bits`.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[target_feature(enable = "popcnt")]
    pub(crate) unsafe fn access_and_rank1_in_popcnt(&self, pos: u32) -> (bool, u32) {
        if self.total_ones == 0 {
            return (false, 0);
        }
        if self.total_ones == self.total_bits {
            return (true, pos);
        }
        simd_x86::access_and_rank1_popcnt(self.superblocks.as_slice(), self.payload.as_slice(), pos)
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

        #[cfg(target_arch = "x86_64")]
        {
            let sbs = self.superblocks.as_slice();
            let payload = self.payload.as_slice();
            match simd_x86::mode() {
                simd_x86::MODE_AVX2 => {
                    // SAFETY: feature verified; `pos < total_bits` guarantees `sb_idx < sbs.len()`;
                    // superblock payload bounds validated on build & load.
                    return unsafe { simd_x86::rank1_avx2(sbs, payload, pos) };
                }
                simd_x86::MODE_POPCNT => {
                    return unsafe { simd_x86::rank1_popcnt(sbs, payload, pos) };
                }
                _ => {}
            }
        }

        self.rank1_scalar(pos)
    }

    /// Explicit scalar reference `rank1` (also used for cross-checking SIMD backends in tests).
    #[inline]
    pub fn rank1_scalar(&self, pos: u32) -> u32 {
        if pos == 0 || self.total_ones == 0 {
            return 0;
        }
        if pos >= self.total_bits {
            return self.total_ones;
        }
        if self.total_ones == self.total_bits {
            return pos;
        }

        let sbs = self.superblocks.as_slice();
        let payload = self.payload.as_slice();
        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (mut r, cur_tag, p) =
            unsafe { prefix_before_word_scalar_inline(sbs, payload, sb_idx, blk) };

        if rem > 0 {
            match cur_tag {
                TAG_ZERO => {}
                TAG_ONE => r += rem,
                _ => {
                    let w = unsafe { *payload.get_unchecked(p) };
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

        let sbs = self.superblocks.as_slice();
        let payload = self.payload.as_slice();

        #[cfg(target_arch = "x86_64")]
        {
            match simd_x86::mode() {
                simd_x86::MODE_AVX2 => {
                    return unsafe { simd_x86::access_and_rank1_avx2(sbs, payload, pos) };
                }
                simd_x86::MODE_POPCNT => {
                    return unsafe { simd_x86::access_and_rank1_popcnt(sbs, payload, pos) };
                }
                _ => {}
            }
        }

        let sb_idx = (pos >> 11) as usize;
        let blk = ((pos >> 6) & 31) as usize;
        let rem = pos & 63;

        let (r, cur_tag, p) =
            unsafe { prefix_before_word_scalar_inline(sbs, payload, sb_idx, blk) };

        match cur_tag {
            TAG_ZERO => (false, r),
            TAG_ONE => (true, r + rem),
            _ => {
                let w = unsafe { *payload.get_unchecked(p) };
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
        let sbs = self.superblocks.as_slice();
        let payload = self.payload.as_slice();
        w.write_all(&self.total_bits.to_le_bytes())?;
        w.write_all(&self.total_ones.to_le_bytes())?;
        w.write_all(&(sbs.len() as u32).to_le_bytes())?;
        w.write_all(&(payload.len() as u32).to_le_bytes())?;
        for sb in sbs {
            w.write_all(&sb.rank_base.to_le_bytes())?;
            w.write_all(&sb.payload_base.to_le_bytes())?;
            w.write_all(&sb.tags.to_le_bytes())?;
        }
        for &word in payload {
            w.write_all(&word.to_le_bytes())?;
        }
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self> {
        let mut hdr = [0u8; 16];
        r.read_exact(&mut hdr)?;
        let (total_bits, total_ones, num_sb, num_payload) = parse_header(&hdr)?;

        let sb_bytes = num_sb
            .checked_mul(16)
            .ok_or_else(|| PageVmError::Format("bitvec superblock size overflow".into()))?;
        let mut sb_buf = vec![0u8; sb_bytes];
        r.read_exact(&mut sb_buf)?;
        let mut superblocks = Vec::with_capacity(num_sb);
        for chunk in sb_buf.chunks_exact(16) {
            superblocks.push(SuperBlock {
                rank_base: u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                payload_base: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                tags: u64::from_le_bytes(chunk[8..16].try_into().unwrap()),
            });
        }
        validate_superblocks(&superblocks, num_payload)?;

        let p_bytes = num_payload
            .checked_mul(8)
            .ok_or_else(|| PageVmError::Format("bitvec payload size overflow".into()))?;
        let mut p_buf = vec![0u8; p_bytes];
        r.read_exact(&mut p_buf)?;
        let mut payload = Vec::with_capacity(num_payload);
        for chunk in p_buf.chunks_exact(8) {
            payload.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }

        Ok(Self {
            total_bits,
            total_ones,
            superblocks: AlignedBuf::from_vec(superblocks),
            payload: AlignedBuf::from_vec(payload),
        })
    }

    /// Map a `CompactBitVec` directly out of `region` starting at `*offset` (bounded by `limit`).
    /// Preserves full tag (`0b11` rejected), payload continuity, bounds, and rank monotonicity
    /// validation without copying or eagerly faulting `payload` pages when 8-byte aligned.
    pub(crate) fn from_mmap(
        region: &Arc<MmapRegion>,
        offset: &mut usize,
        limit: usize,
    ) -> Result<Self> {
        let bytes = region.as_bytes();
        let hdr_end = offset
            .checked_add(16)
            .ok_or_else(|| PageVmError::Format("bitvec header offset overflow".into()))?;
        if hdr_end > limit || hdr_end > bytes.len() {
            return Err(PageVmError::Format("truncated bitvec header".into()));
        }
        let hdr: [u8; 16] = bytes[*offset..hdr_end].try_into().unwrap();
        let (total_bits, total_ones, num_sb, num_payload) = parse_header(&hdr)?;

        let sb_bytes = num_sb
            .checked_mul(16)
            .ok_or_else(|| PageVmError::Format("bitvec superblock size overflow".into()))?;
        let sb_start = hdr_end;
        let sb_end = sb_start
            .checked_add(sb_bytes)
            .ok_or_else(|| PageVmError::Format("bitvec superblock offset overflow".into()))?;
        let p_bytes = num_payload
            .checked_mul(8)
            .ok_or_else(|| PageVmError::Format("bitvec payload size overflow".into()))?;
        let p_start = sb_end;
        let p_end = p_start
            .checked_add(p_bytes)
            .ok_or_else(|| PageVmError::Format("bitvec payload offset overflow".into()))?;
        if p_end > limit || p_end > bytes.len() {
            return Err(PageVmError::Format("truncated bitvec mmap payload".into()));
        }

        #[cfg(target_endian = "little")]
        let superblocks =
            match unsafe { AlignedBuf::<SuperBlock>::try_from_mmap(region, sb_start, num_sb)? } {
                Some(mapped) => mapped,
                None => decode_superblocks_owned(&bytes[sb_start..sb_end], num_sb),
            };
        #[cfg(not(target_endian = "little"))]
        let superblocks = decode_superblocks_owned(&bytes[sb_start..sb_end], num_sb);

        // Strictly validate tags, payload continuity, bounds, and rank monotonicity.
        validate_superblocks(superblocks.as_slice(), num_payload)?;

        #[cfg(target_endian = "little")]
        let payload =
            match unsafe { AlignedBuf::<u64>::try_from_mmap(region, p_start, num_payload)? } {
                Some(mapped) => mapped,
                None => decode_u64s_owned(&bytes[p_start..p_end], num_payload),
            };
        #[cfg(not(target_endian = "little"))]
        let payload = decode_u64s_owned(&bytes[p_start..p_end], num_payload);

        *offset = p_end;
        Ok(Self {
            total_bits,
            total_ones,
            superblocks,
            payload,
        })
    }
}

fn parse_header(hdr: &[u8; 16]) -> Result<(u32, u32, usize, usize)> {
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
    Ok((total_bits, total_ones, num_sb, num_payload))
}

fn decode_superblocks_owned(raw: &[u8], num_sb: usize) -> AlignedBuf<SuperBlock> {
    let mut v = Vec::with_capacity(num_sb);
    for chunk in raw.chunks_exact(16) {
        v.push(SuperBlock {
            rank_base: u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
            payload_base: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
            tags: u64::from_le_bytes(chunk[8..16].try_into().unwrap()),
        });
    }
    AlignedBuf::from_vec(v)
}

fn decode_u64s_owned(raw: &[u8], count: usize) -> AlignedBuf<u64> {
    let mut v = Vec::with_capacity(count);
    for chunk in raw.chunks_exact(8) {
        v.push(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    AlignedBuf::from_vec(v)
}
