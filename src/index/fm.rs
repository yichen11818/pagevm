use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::{PageVmError, Result};
use crate::index::mmap::MmapRegion;
use crate::index::packed::PackedInts;
use crate::index::sais::{build_lcp_kasai, build_suffix_array};
use crate::index::wavelet::{HuffmanWaveletTree, ALPHABET_SIZE};

/// Unique global end-of-corpus sentinel symbol.
pub const SENTINEL: u16 = 0;
/// Boundary symbol separating documents so exact searches never match across document borders.
pub const DOC_SEP: u16 = 257;

#[inline]
pub fn byte_to_sym(b: u8) -> u16 {
    (b as u16) + 1
}

/// Transparent size breakdown of a compressed FM-Index self-index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FmSizeBreakdown {
    pub wavelet_bytes: usize,
    pub sampled_sa_bytes: usize,
    pub sampled_isa_bytes: usize,
    pub header_bytes: usize,
    pub total_bytes: usize,
}

/// Phase-by-phase build timings (milliseconds) for a single FM-Index segment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FmBuildTimings {
    pub sais_ms: f64,
    pub bwt_ms: f64,
    pub lcp_dupes_ms: f64,
    pub wavelet_ms: f64,
}

/// Exact repeated substring block discovered directly via BWT/LCP (zero embeddings).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepeatedBlock {
    pub length: u32,
    pub count: u32,
    pub offsets: Vec<u32>,
    pub preview: String,
}

/// Compressed FM-Index self-index supporting:
/// - `O(|pattern|)` exact substring count independent of corpus size
/// - Fast `locate` of arbitrary byte offsets (works natively on UTF-8, code, and CJK)
/// - 100% lossless `extract_range` directly from the compressed BWT (no raw text copy needed)
/// - Infini-gram style preceding/next byte distribution queries
/// - Branch-and-bound ASCII case-insensitive backward search
#[derive(Debug, Clone)]
pub struct FmIndex {
    total_len: u32,
    sa_rate: u32,
    isa_rate: u32,
    c_table: [u32; ALPHABET_SIZE + 1],
    wavelet: HuffmanWaveletTree,
    sampled_sa: PackedInts,
    sampled_isa: PackedInts,
}

impl FmIndex {
    /// Build an FM-Index from multiple documents' raw byte slices.
    /// Returns `(FmIndex, doc_start_offsets, optional_repeated_blocks)`.
    /// Each document `k` occupies `[doc_start_offsets[k], doc_start_offsets[k] + docs[k].len())`.
    pub fn build_from_docs(
        docs: &[&[u8]],
        sa_rate: u32,
        isa_rate: u32,
        detect_dupes_min_len: Option<usize>,
    ) -> Result<(Self, Vec<u32>, Vec<RepeatedBlock>)> {
        let (fm, doc_starts, dupes, _) =
            Self::build_from_docs_timed(docs, sa_rate, isa_rate, detect_dupes_min_len)?;
        Ok((fm, doc_starts, dupes))
    }

    /// Same as [`Self::build_from_docs`], additionally returning per-phase build timings.
    /// Overlaps Kasai LCP duplicate discovery concurrently with `BWT + sampled SA/ISA + Wavelet Tree`.
    pub fn build_from_docs_timed(
        docs: &[&[u8]],
        sa_rate: u32,
        isa_rate: u32,
        detect_dupes_min_len: Option<usize>,
    ) -> Result<(Self, Vec<u32>, Vec<RepeatedBlock>, FmBuildTimings)> {
        let sa_rate = sa_rate.max(1).next_power_of_two();
        let isa_rate = isa_rate.max(1).next_power_of_two();

        let estimated: usize = docs.iter().map(|d| d.len() + 1).sum::<usize>() + 1;
        if estimated > (u32::MAX as usize / 2) {
            return Err(PageVmError::Format(
                "single segment exceeds 2 GiB limit; split into multiple segments".into(),
            ));
        }

        let mut text = Vec::with_capacity(estimated);
        let mut doc_starts = Vec::with_capacity(docs.len());

        for (idx, doc) in docs.iter().enumerate() {
            doc_starts.push(text.len() as u32);
            for &b in *doc {
                text.push(byte_to_sym(b) as u32);
            }
            if idx + 1 < docs.len() {
                text.push(DOC_SEP as u32);
            }
        }
        text.push(SENTINEL as u32);

        let n = text.len();
        let t_sais = Instant::now();
        let sa = build_suffix_array(&text, ALPHABET_SIZE);
        let sais_ms = t_sais.elapsed().as_secs_f64() * 1000.0;

        let build_bwt_and_samples = |text_ref: &[u32], sa_ref: &[u32]| {
            let t_bwt = Instant::now();
            let mut counts = [0u32; ALPHABET_SIZE];
            for &sym in text_ref {
                counts[sym as usize] += 1;
            }
            let mut c_table = [0u32; ALPHABET_SIZE + 1];
            for i in 0..ALPHABET_SIZE {
                c_table[i + 1] = c_table[i] + counts[i];
            }

            let mut bwt = vec![0u16; n];
            let sa_mask = (sa_rate - 1) as usize;
            let isa_mask = (isa_rate - 1) as usize;
            let sa_shift = sa_rate.trailing_zeros();
            let isa_shift = isa_rate.trailing_zeros();
            let mut sa_samples = vec![0u32; n.div_ceil(sa_rate as usize)];
            let mut isa_samples = vec![0u32; n.div_ceil(isa_rate as usize)];

            for (i, &pos_u32) in sa_ref.iter().enumerate() {
                let pos = pos_u32 as usize;
                let prev = if pos == 0 { n - 1 } else { pos - 1 };
                bwt[i] = text_ref[prev] as u16;
                if (i & sa_mask) == 0 {
                    sa_samples[i >> sa_shift] = pos_u32;
                }
                if (pos & isa_mask) == 0 {
                    isa_samples[pos >> isa_shift] = i as u32;
                }
            }

            let sampled_sa = PackedInts::from_slice(&sa_samples);
            let sampled_isa = PackedInts::from_slice(&isa_samples);
            let bwt_ms = t_bwt.elapsed().as_secs_f64() * 1000.0;
            (c_table, bwt, sampled_sa, sampled_isa, bwt_ms)
        };

        let (c_table, wavelet, sampled_sa, sampled_isa, dupes, bwt_ms, lcp_dupes_ms, wavelet_ms) =
            if let Some(min_len) = detect_dupes_min_len {
                let text_ref = text.as_slice();
                let sa_ref = sa.as_slice();
                std::thread::scope(|s| {
                    let lcp_handle = s.spawn(move || {
                        let t_lcp = Instant::now();
                        let found = find_repeated_blocks(text_ref, sa_ref, min_len, 64);
                        (found, t_lcp.elapsed().as_secs_f64() * 1000.0)
                    });

                    let (c_table, bwt, sampled_sa, sampled_isa, bwt_ms) =
                        build_bwt_and_samples(text_ref, sa_ref);
                    let t_wt = Instant::now();
                    let wavelet = HuffmanWaveletTree::build(&bwt);
                    let wavelet_ms = t_wt.elapsed().as_secs_f64() * 1000.0;
                    drop(bwt);

                    let (dupes, lcp_dupes_ms) =
                        lcp_handle.join().expect("LCP duplicate thread panicked");
                    (
                        c_table,
                        wavelet,
                        sampled_sa,
                        sampled_isa,
                        dupes,
                        bwt_ms,
                        lcp_dupes_ms,
                        wavelet_ms,
                    )
                })
            } else {
                let (c_table, bwt, sampled_sa, sampled_isa, bwt_ms) =
                    build_bwt_and_samples(&text, &sa);
                drop(sa);
                drop(text);
                let t_wt = Instant::now();
                let wavelet = HuffmanWaveletTree::build(&bwt);
                let wavelet_ms = t_wt.elapsed().as_secs_f64() * 1000.0;
                drop(bwt);
                (
                    c_table,
                    wavelet,
                    sampled_sa,
                    sampled_isa,
                    Vec::new(),
                    bwt_ms,
                    0.0,
                    wavelet_ms,
                )
            };

        let fm = Self {
            total_len: n as u32,
            sa_rate,
            isa_rate,
            c_table,
            wavelet,
            sampled_sa,
            sampled_isa,
        };
        let timings = FmBuildTimings {
            sais_ms,
            bwt_ms,
            lcp_dupes_ms,
            wavelet_ms,
        };

        Ok((fm, doc_starts, dupes, timings))
    }

    #[inline]
    pub fn total_len(&self) -> u32 {
        self.total_len
    }

    #[inline]
    pub fn sa_rate(&self) -> u32 {
        self.sa_rate
    }

    #[inline]
    pub fn isa_rate(&self) -> u32 {
        self.isa_rate
    }

    /// Perform LF-mapping step returning `(prev_symbol, prev_row)`.
    #[inline]
    fn lf_step(&self, row: u32) -> (u16, u32) {
        let (sym, r) = self.wavelet.access_and_rank(row);
        // SAFETY: `HuffmanWaveletTree` validates all leaf symbols are `< ALPHABET_SIZE` on build & load,
        // and `self.c_table` has length `ALPHABET_SIZE + 1`.
        let base = unsafe { *self.c_table.get_unchecked(sym as usize) };
        (sym, base + r)
    }

    /// Exact backward search returning half-open suffix array range `[lo, hi)`.
    /// Runs in `O(|pattern| * avg_huffman_depth)` regardless of corpus size.
    pub fn backward_search(&self, pattern: &[u8]) -> (u32, u32) {
        if pattern.is_empty() || self.total_len <= 1 {
            return (0, 0);
        }
        let mut lo = 0u32;
        let mut hi = self.total_len;
        for &b in pattern.iter().rev() {
            let sym = byte_to_sym(b);
            if !self.wavelet.contains_symbol(sym) {
                return (0, 0);
            }
            let base = self.c_table[sym as usize];
            lo = base + self.wavelet.rank(sym, lo);
            hi = base + self.wavelet.rank(sym, hi);
            if lo >= hi {
                return (0, 0);
            }
        }
        (lo, hi)
    }

    /// Exact count of `pattern` across all documents in this segment.
    #[inline]
    pub fn count(&self, pattern: &[u8]) -> u32 {
        let (lo, hi) = self.backward_search(pattern);
        hi - lo
    }

    /// Map a suffix array row index `row` back to its corpus coordinate `SA[row]`.
    #[inline]
    pub fn locate_row(&self, mut row: u32) -> u32 {
        let mask = self.sa_rate - 1;
        let shift = self.sa_rate.trailing_zeros();
        let mut steps = 0u32;
        while (row & mask) != 0 {
            let (_, next_row) = self.lf_step(row);
            row = next_row;
            steps += 1;
        }
        let base = self.sampled_sa.get((row >> shift) as usize);
        let n = self.total_len;
        (base + steps) % n
    }

    /// Return up to `limit` exact byte offsets matching `pattern`.
    pub fn locate(&self, pattern: &[u8], limit: usize) -> Vec<u32> {
        if limit == 0 {
            return Vec::new();
        }
        let (lo, hi) = self.backward_search(pattern);
        let take = ((hi - lo) as usize).min(limit);
        let mut out = Vec::with_capacity(take);
        for row in lo..lo + (take as u32) {
            out.push(self.locate_row(row));
        }
        out.sort_unstable();
        out
    }

    /// Return `(total_exact_count, offsets_up_to_limit)` evenly stride-sampled across `[lo, hi)`
    /// when `total > limit`, giving diverse corpus coverage without suffix-context clustering.
    pub fn locate_strided(&self, pattern: &[u8], limit: usize) -> (u32, Vec<u32>) {
        let (lo, hi) = self.backward_search(pattern);
        let total = hi - lo;
        if total == 0 || limit == 0 {
            return (total, Vec::new());
        }
        let take = (total as usize).min(limit);
        let mut out = Vec::with_capacity(take);
        if (total as usize) <= limit {
            for row in lo..hi {
                out.push(self.locate_row(row));
            }
        } else {
            let step = ((total as u64) / (take as u64)).max(1);
            let mut row = lo as u64;
            let hi_u64 = hi as u64;
            while row < hi_u64 && out.len() < take {
                out.push(self.locate_row(row as u32));
                row += step;
            }
        }
        out.sort_unstable();
        (total, out)
    }

    /// Case-insensitive backward search (ASCII letters fold; UTF-8/CJK bytes match exactly).
    /// Returns `(total_exact_count_or_estimate, offsets_up_to_limit)`.
    pub fn locate_case_insensitive(&self, pattern: &[u8], limit: usize) -> (u32, Vec<u32>) {
        self.locate_case_insensitive_impl(pattern, limit, false)
    }

    /// Case-insensitive backward search that stride-samples evenly across all matching
    /// suffix-array variant ranges when `total > limit`.
    pub fn locate_case_insensitive_strided(&self, pattern: &[u8], limit: usize) -> (u32, Vec<u32>) {
        self.locate_case_insensitive_impl(pattern, limit, true)
    }

    fn locate_case_insensitive_impl(
        &self,
        pattern: &[u8],
        limit: usize,
        strided: bool,
    ) -> (u32, Vec<u32>) {
        if pattern.is_empty() || self.total_len <= 1 {
            return (0, Vec::new());
        }
        // If no ASCII letters exist, delegate straight to exact backward search.
        if !pattern.iter().any(|b| b.is_ascii_alphabetic()) {
            if strided {
                return self.locate_strided(pattern, limit);
            }
            let (lo, hi) = self.backward_search(pattern);
            let count = hi - lo;
            let take = (count as usize).min(limit);
            let mut out = Vec::with_capacity(take);
            for row in lo..lo + (take as u32) {
                out.push(self.locate_row(row));
            }
            out.sort_unstable();
            return (count, out);
        }

        // Branch-and-bound backward search over ASCII case variants.
        const MAX_ACTIVE_RANGES: usize = 8192;
        let mut ranges: Vec<(u32, u32)> = vec![(0, self.total_len)];
        let mut next_ranges: Vec<(u32, u32)> = Vec::new();
        let mut truncated = false;

        for &b in pattern.iter().rev() {
            next_ranges.clear();
            let variants: [Option<u8>; 2] = if b.is_ascii_alphabetic() {
                [Some(b.to_ascii_lowercase()), Some(b.to_ascii_uppercase())]
            } else {
                [Some(b), None]
            };

            for &(lo, hi) in &ranges {
                for vb in variants.into_iter().flatten() {
                    let sym = byte_to_sym(vb);
                    if !self.wavelet.contains_symbol(sym) {
                        continue;
                    }
                    let base = self.c_table[sym as usize];
                    let nlo = base + self.wavelet.rank(sym, lo);
                    let nhi = base + self.wavelet.rank(sym, hi);
                    if nlo < nhi {
                        next_ranges.push((nlo, nhi));
                        if next_ranges.len() >= MAX_ACTIVE_RANGES {
                            truncated = true;
                            break;
                        }
                    }
                }
                if truncated {
                    break;
                }
            }
            std::mem::swap(&mut ranges, &mut next_ranges);
            if ranges.is_empty() || truncated {
                break;
            }
        }

        if truncated {
            // Fall back to searching a shorter suffix anchor (last 6 bytes)
            // and filtering candidates via lossless extract_range.
            let anchor_len = pattern.len().min(6);
            let anchor_start = pattern.len() - anchor_len;
            let (_, anchor_hits) =
                self.locate_case_insensitive_impl(&pattern[anchor_start..], 4096, strided);
            let pat_lower: Vec<u8> = pattern.iter().map(|b| b.to_ascii_lowercase()).collect();
            let mut matched = Vec::new();
            for hit in anchor_hits {
                if (hit as usize) < anchor_start {
                    continue;
                }
                let start = hit - anchor_start as u32;
                let end = start + pattern.len() as u32;
                if end >= self.total_len {
                    continue;
                }
                let slice = self.extract_range_raw_syms(start, end);
                if slice.len() == pattern.len()
                    && slice.iter().zip(pat_lower.iter()).all(|(&s, &pl)| {
                        (1..=256).contains(&s) && ((s - 1) as u8).to_ascii_lowercase() == pl
                    })
                {
                    matched.push(start);
                    if matched.len() >= limit {
                        break;
                    }
                }
            }
            return (matched.len() as u32, matched);
        }

        let total: u32 = ranges.iter().map(|&(lo, hi)| hi - lo).sum();
        if total == 0 || limit == 0 {
            return (total, Vec::new());
        }
        let take = (total as usize).min(limit);
        let mut out = Vec::with_capacity(take);
        if strided && (total as usize) > limit {
            let step = ((total as u64) / (take as u64)).max(1);
            let mut cursor = 0u64;
            let mut next_pick = 0u64;
            'outer: for &(lo, hi) in &ranges {
                let len = (hi - lo) as u64;
                let end = cursor + len;
                while next_pick < end {
                    if out.len() >= take {
                        break 'outer;
                    }
                    let offset_in_range = (next_pick - cursor) as u32;
                    out.push(self.locate_row(lo + offset_in_range));
                    next_pick += step;
                }
                cursor = end;
            }
        } else {
            'outer: for &(lo, hi) in &ranges {
                for row in lo..hi {
                    if out.len() >= limit {
                        break 'outer;
                    }
                    out.push(self.locate_row(row));
                }
            }
        }
        out.sort_unstable();
        (total, out)
    }

    fn extract_range_raw_syms(&self, start: u32, end: u32) -> Vec<u16> {
        let max_pos = self.total_len.saturating_sub(1);
        let start = start.min(max_pos);
        let end = end.min(max_pos);
        if start >= end {
            return Vec::new();
        }

        // Start from the closest sampled ISA at or after `end`.
        let block = end.div_ceil(self.isa_rate);
        let (mut pos, mut row) = if (block * self.isa_rate) < self.total_len
            && (block as usize) < self.sampled_isa.len()
        {
            (block * self.isa_rate, self.sampled_isa.get(block as usize))
        } else {
            // Sentinel sits at `total_len - 1` and its SA row is always 0.
            (self.total_len - 1, 0u32)
        };

        let out_len = (end - start) as usize;
        let mut out = vec![0u16; out_len];

        while pos > start {
            let (sym, prev_row) = self.lf_step(row);
            pos -= 1;
            row = prev_row;
            if pos < end {
                out[(pos - start) as usize] = sym;
            }
        }
        out
    }

    /// Losslessly reconstruct exact original bytes for `[start, end)` directly from the BWT.
    /// Any `DOC_SEP` boundary bytes encountered are skipped.
    pub fn extract_range(&self, start: u32, end: u32) -> Vec<u8> {
        let syms = self.extract_range_raw_syms(start, end);
        let mut bytes = Vec::with_capacity(syms.len());
        for s in syms {
            if (1..=256).contains(&s) {
                bytes.push((s - 1) as u8);
            }
        }
        bytes
    }

    /// Infini-gram style exact preceding-byte distribution for `pattern`.
    pub fn preceding_byte_counts(&self, pattern: &[u8]) -> Vec<(u8, u32)> {
        let (lo, hi) = self.backward_search(pattern);
        if lo >= hi {
            return Vec::new();
        }
        let mut out: Vec<(u8, u32)> = self
            .wavelet
            .range_frequencies(lo, hi)
            .into_iter()
            .filter_map(|(sym, cnt)| {
                if (1..=256).contains(&sym) {
                    Some(((sym - 1) as u8, cnt))
                } else {
                    None
                }
            })
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.1));
        out
    }

    /// Infini-gram style next-token/continuation distribution following `pattern`.
    /// Samples up to `max_samples` occurrences and groups UTF-8 continuation spans.
    pub fn next_continuations(
        &self,
        pattern: &[u8],
        span_bytes: usize,
        top_k: usize,
        max_samples: usize,
    ) -> (u32, Vec<(String, u32)>) {
        let (lo, hi) = self.backward_search(pattern);
        let total = hi - lo;
        if total == 0 {
            return (0, Vec::new());
        }
        let sample_n = (total as usize).min(max_samples.max(1));
        let step = ((total as usize) / sample_n).max(1);
        let span = span_bytes.clamp(1, 128) as u32;
        let mut freq: HashMap<String, u32> = HashMap::new();

        let mut taken = 0usize;
        let mut row = lo;
        while row < hi && taken < sample_n {
            let pos = self.locate_row(row);
            let start = pos + pattern.len() as u32;
            let end = (start + span).min(self.total_len.saturating_sub(1));
            let syms = self.extract_range_raw_syms(start, end);
            let mut buf = Vec::with_capacity(syms.len());
            for s in syms {
                if s == DOC_SEP || s == SENTINEL {
                    break;
                }
                buf.push((s - 1) as u8);
            }
            let text = String::from_utf8_lossy(&buf).into_owned();
            // Snap to first word/line boundary for readable token-like continuation
            let trimmed = text.lines().next().unwrap_or("").to_string();
            if !trimmed.is_empty() {
                *freq.entry(trimmed).or_insert(0) += 1;
            }
            taken += 1;
            row = row.saturating_add(step as u32);
        }

        let mut ranked: Vec<(String, u32)> = freq.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(top_k);
        (total, ranked)
    }

    /// Whether any non-empty bitvector or sampled array in this index is zero-copy `mmap`-backed.
    pub fn is_mmap_backed(&self) -> bool {
        self.wavelet.is_mmap_backed()
            || self.sampled_sa.is_mmap_backed()
            || self.sampled_isa.is_mmap_backed()
    }

    pub fn size_breakdown(&self) -> FmSizeBreakdown {
        let wavelet_bytes = self.wavelet.byte_size();
        let sampled_sa_bytes = self.sampled_sa.byte_size();
        let sampled_isa_bytes = self.sampled_isa.byte_size();
        let header_bytes = 12 + (ALPHABET_SIZE + 1) * 4;
        FmSizeBreakdown {
            wavelet_bytes,
            sampled_sa_bytes,
            sampled_isa_bytes,
            header_bytes,
            total_bytes: header_bytes + wavelet_bytes + sampled_sa_bytes + sampled_isa_bytes,
        }
    }

    /// Serialized footprint using 8-byte-aligned headers (`PVM1` v4).
    pub fn aligned_size_breakdown(&self) -> FmSizeBreakdown {
        let wavelet_bytes = self.wavelet.aligned_byte_size();
        let sampled_sa_bytes = self.sampled_sa.aligned_byte_size();
        let sampled_isa_bytes = self.sampled_isa.aligned_byte_size();
        let header_bytes = 12 + (ALPHABET_SIZE + 1) * 4; // 1048 bytes (multiple of 8)
        FmSizeBreakdown {
            wavelet_bytes,
            sampled_sa_bytes,
            sampled_isa_bytes,
            header_bytes,
            total_bytes: header_bytes + wavelet_bytes + sampled_sa_bytes + sampled_isa_bytes,
        }
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        self.write_with_alignment(w, false)
    }

    pub(crate) fn write_aligned_to<W: Write>(&self, w: &mut W) -> Result<()> {
        self.write_with_alignment(w, true)
    }

    fn write_with_alignment<W: Write>(&self, w: &mut W, aligned: bool) -> Result<()> {
        w.write_all(&self.total_len.to_le_bytes())?;
        w.write_all(&self.sa_rate.to_le_bytes())?;
        w.write_all(&self.isa_rate.to_le_bytes())?;
        for &c in &self.c_table {
            w.write_all(&c.to_le_bytes())?;
        }
        if aligned {
            self.wavelet.write_aligned_to(w)?;
            self.sampled_sa.write_aligned_to(w)?;
            self.sampled_isa.write_aligned_to(w)?;
        } else {
            self.wavelet.write_to(w)?;
            self.sampled_sa.write_to(w)?;
            self.sampled_isa.write_to(w)?;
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
        let mut hdr = [0u8; 12];
        r.read_exact(&mut hdr)?;
        let total_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sa_rate = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let isa_rate = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        if sa_rate == 0
            || !sa_rate.is_power_of_two()
            || isa_rate == 0
            || !isa_rate.is_power_of_two()
        {
            return Err(PageVmError::Format("invalid SA/ISA sample rate".into()));
        }

        let mut c_buf = vec![0u8; (ALPHABET_SIZE + 1) * 4];
        r.read_exact(&mut c_buf)?;
        let mut c_table = [0u32; ALPHABET_SIZE + 1];
        for (i, chunk) in c_buf.chunks_exact(4).enumerate() {
            c_table[i] = u32::from_le_bytes(chunk.try_into().unwrap());
        }

        let (wavelet, sampled_sa, sampled_isa) = if aligned {
            (
                HuffmanWaveletTree::read_aligned_from(r)?,
                PackedInts::read_aligned_from(r)?,
                PackedInts::read_aligned_from(r)?,
            )
        } else {
            (
                HuffmanWaveletTree::read_from(r)?,
                PackedInts::read_from(r)?,
                PackedInts::read_from(r)?,
            )
        };

        Ok(Self {
            total_len,
            sa_rate,
            isa_rate,
            c_table,
            wavelet,
            sampled_sa,
            sampled_isa,
        })
    }

    /// Load an `FmIndex` directly from an `MmapRegion` byte range `[fm_start, fm_end)`.
    /// When `aligned` (`PVM1` v4) on little-endian targets, `CompactBitVec` superblocks/payloads
    /// and sampled SA/ISA word arrays are borrowed zero-copy straight from OS page cache while
    /// keeping strict header, tag (`0b11` rejected), payload continuity, and rank monotonicity checks.
    pub(crate) fn from_mmap(
        region: &Arc<MmapRegion>,
        fm_start: usize,
        fm_end: usize,
        aligned: bool,
    ) -> Result<Self> {
        let bytes = region.as_bytes();
        let header_bytes = 12 + (ALPHABET_SIZE + 1) * 4;
        let hdr_end = fm_start
            .checked_add(header_bytes)
            .ok_or_else(|| PageVmError::Format("FM header offset overflow".into()))?;
        if fm_end > bytes.len() || hdr_end > fm_end {
            return Err(PageVmError::Format("truncated FM-Index mmap header".into()));
        }
        let total_len = u32::from_le_bytes(bytes[fm_start..fm_start + 4].try_into().unwrap());
        let sa_rate = u32::from_le_bytes(bytes[fm_start + 4..fm_start + 8].try_into().unwrap());
        let isa_rate = u32::from_le_bytes(bytes[fm_start + 8..fm_start + 12].try_into().unwrap());
        if sa_rate == 0
            || !sa_rate.is_power_of_two()
            || isa_rate == 0
            || !isa_rate.is_power_of_two()
        {
            return Err(PageVmError::Format("invalid SA/ISA sample rate".into()));
        }

        let mut c_table = [0u32; ALPHABET_SIZE + 1];
        for (i, chunk) in bytes[fm_start + 12..hdr_end].chunks_exact(4).enumerate() {
            c_table[i] = u32::from_le_bytes(chunk.try_into().unwrap());
        }

        let mut cursor = hdr_end;
        let wavelet = HuffmanWaveletTree::from_mmap(region, &mut cursor, fm_end, aligned)?;
        let sampled_sa = PackedInts::from_mmap(region, &mut cursor, fm_end, aligned)?;
        let sampled_isa = PackedInts::from_mmap(region, &mut cursor, fm_end, aligned)?;

        Ok(Self {
            total_len,
            sa_rate,
            isa_rate,
            c_table,
            wavelet,
            sampled_sa,
            sampled_isa,
        })
    }
}

/// Discover non-trivial left-maximal repeated substrings of length >= `min_len`
/// directly from `(text, sa)` using Kasai's O(n) LCP array.
fn find_repeated_blocks(
    text: &[u32],
    sa: &[u32],
    min_len: usize,
    max_results: usize,
) -> Vec<RepeatedBlock> {
    let n = text.len();
    if n < min_len * 2 || min_len < 16 {
        return Vec::new();
    }
    let lcp = build_lcp_kasai(text, sa, DOC_SEP as u32);
    let mut candidates: Vec<(u32, usize, usize)> = Vec::new(); // (len, lcp_start_idx, lcp_end_idx)

    // Stack-based LCP interval scan (classical Abouelhoda et al. algorithm).
    let mut stack: Vec<(usize, u32)> = Vec::new(); // (left_idx, lcp_val)
    for i in 1..=n {
        let cur_lcp = if i < n { lcp[i] } else { 0 };
        let mut lb = i - 1;
        while let Some(&(top_lb, top_lcp)) = stack.last() {
            if top_lcp > cur_lcp {
                stack.pop();
                if top_lcp as usize >= min_len {
                    // Check left-maximality so we avoid emitting shifted sub-windows.
                    let first_pos = sa[top_lb] as usize;
                    let first_prev = if first_pos > 0 {
                        text[first_pos - 1]
                    } else {
                        0
                    };
                    let mut left_max = first_prev == 0 || first_prev == DOC_SEP as u32;
                    if !left_max {
                        for &s in &sa[top_lb + 1..i] {
                            let p = s as usize;
                            let prev = if p > 0 { text[p - 1] } else { 0 };
                            if prev != first_prev {
                                left_max = true;
                                break;
                            }
                        }
                    }
                    if left_max {
                        candidates.push((top_lcp, top_lb, i));
                    }
                }
                lb = top_lb;
            } else {
                break;
            }
        }
        if stack.last().map(|x| x.1) != Some(cur_lcp) && cur_lcp as usize >= min_len {
            stack.push((lb, cur_lcp));
        }
    }

    // Score by saved bytes: length * (count - 1).
    candidates.sort_by(|a, b| {
        let sa_score = (a.0 as u64) * ((a.2 - a.1 - 1) as u64);
        let sb_score = (b.0 as u64) * ((b.2 - b.1 - 1) as u64);
        sb_score.cmp(&sa_score)
    });

    let mut out = Vec::new();
    let mut seen_ranges: Vec<(u32, u32)> = Vec::new();

    for (len, lo, hi) in candidates {
        if out.len() >= max_results {
            break;
        }
        let mut offsets: Vec<u32> = sa[lo..hi].to_vec();
        offsets.sort_unstable();
        // Skip heavily overlapping self-repetitions (e.g. "--------").
        let mut non_overlapping = Vec::new();
        for off in offsets {
            if non_overlapping
                .last()
                .map(|&prev: &u32| off >= prev + len)
                .unwrap_or(true)
            {
                non_overlapping.push(off);
            }
        }
        if non_overlapping.len() < 2 {
            continue;
        }
        let first = non_overlapping[0];
        // Skip substrings nested inside an already emitted larger block.
        if seen_ranges
            .iter()
            .any(|&(s, e)| first >= s && first + len <= e)
        {
            continue;
        }

        // Convert preview bytes and filter whitespace-only boilerplate.
        let preview_len = (len as usize).min(140);
        let raw_bytes: Vec<u8> = text[first as usize..first as usize + preview_len]
            .iter()
            .filter_map(|&s| {
                if (1..=256).contains(&s) {
                    Some((s - 1) as u8)
                } else {
                    None
                }
            })
            .collect();
        let preview = String::from_utf8_lossy(&raw_bytes).trim().to_string();
        if preview.len() < 16 {
            continue;
        }

        for &off in &non_overlapping {
            seen_ranges.push((off, off + len));
        }
        let count = non_overlapping.len() as u32;
        non_overlapping.truncate(16);
        out.push(RepeatedBlock {
            length: len,
            count,
            offsets: non_overlapping,
            preview: preview.replace('\n', "\\n"),
        });
    }

    out
}
