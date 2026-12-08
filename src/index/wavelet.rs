use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{Read, Write};
use std::sync::Arc;

use crate::error::{PageVmError, Result};
use crate::index::bitvec::CompactBitVec;
use crate::index::mmap::MmapRegion;

pub const ALPHABET_SIZE: usize = 258; // 0 = SENTINEL, 1..=256 = raw bytes, 257 = DOC_SEP
const LEAF_FLAG: u16 = 0x8000;

#[derive(Debug, Clone)]
struct WtNode {
    left: u16,  // if LEAF_FLAG set, low 15 bits = symbol; else index into `nodes`
    right: u16, // same
    bits: CompactBitVec,
}

/// Huffman-shaped Wavelet Tree over BWT symbols `0..258`.
/// Combines zero-order entropy coding (Huffman shape) with higher-order
/// context compression (uniform-word elision in `CompactBitVec` over BWT runs),
/// delivering sub-raw-size storage with direct rank/access queries without decompression.
#[derive(Debug, Clone)]
pub struct HuffmanWaveletTree {
    /// Root reference (either internal node index or `LEAF_FLAG | sym` for singleton alphabet).
    root: u16,
    len: u32,
    nodes: Vec<WtNode>,
    /// Per-symbol Huffman bit path (`depth == 0` means symbol absent unless singleton root).
    /// Bit `d` (0-indexed from LSB) is the branch direction at depth `d` (`0` = left, `1` = right).
    codes: Vec<(u64, u8)>,
    present: Vec<bool>,
}

impl HuffmanWaveletTree {
    pub fn build(bwt: &[u16]) -> Self {
        let len = bwt.len() as u32;
        let mut freq = [0u64; ALPHABET_SIZE];
        for &s in bwt {
            freq[s as usize] += 1;
        }

        let mut present = vec![false; ALPHABET_SIZE];
        let mut codes = vec![(0u64, 0u8); ALPHABET_SIZE];

        // Min-heap entries: (freq, tie_breaker_id, node_ref)
        let mut heap: BinaryHeap<Reverse<(u64, u32, u16)>> = BinaryHeap::new();
        let mut tie: u32 = 0;
        for (sym, &f) in freq.iter().enumerate() {
            if f > 0 {
                present[sym] = true;
                heap.push(Reverse((f, tie, LEAF_FLAG | (sym as u16))));
                tie += 1;
            }
        }

        if heap.is_empty() {
            return Self {
                root: LEAF_FLAG,
                len: 0,
                nodes: Vec::new(),
                codes,
                present,
            };
        }

        if heap.len() == 1 {
            let Reverse((_, _, only_leaf)) = heap.pop().unwrap();
            return Self {
                root: only_leaf,
                len,
                nodes: Vec::new(),
                codes,
                present,
            };
        }

        // Build internal Huffman topology bottom-up.
        let mut raw_children: Vec<(u16, u16)> = Vec::with_capacity(heap.len());
        while heap.len() > 1 {
            let Reverse((f1, _, n1)) = heap.pop().unwrap();
            let Reverse((f2, _, n2)) = heap.pop().unwrap();
            let id = raw_children.len() as u16;
            raw_children.push((n1, n2));
            heap.push(Reverse((f1 + f2, tie, id)));
            tie += 1;
        }
        let Reverse((_, _, root)) = heap.pop().unwrap();

        // Populate per-symbol code paths via DFS.
        fn assign_codes(
            node_ref: u16,
            path: u64,
            depth: u8,
            raw_children: &[(u16, u16)],
            codes: &mut [(u64, u8)],
        ) {
            if (node_ref & LEAF_FLAG) != 0 {
                let sym = (node_ref & !LEAF_FLAG) as usize;
                codes[sym] = (path, depth);
                return;
            }
            assert!(
                depth < 64,
                "Huffman code depth exceeded 64 bits (corpus exceeds 2^44 bytes)"
            );
            let (l, r) = raw_children[node_ref as usize];
            assign_codes(l, path, depth + 1, raw_children, codes);
            assign_codes(r, path | (1u64 << depth), depth + 1, raw_children, codes);
        }
        assign_codes(root, 0, 0, &raw_children, &mut codes);

        let num_nodes = raw_children.len();
        let mut node_counts = vec![0usize; num_nodes];
        let mut code_bits = [0u64; ALPHABET_SIZE];
        for (sym, &f) in freq.iter().enumerate() {
            if f == 0 {
                continue;
            }
            let (code, depth) = codes[sym];
            code_bits[sym] = code;
            let mut cur = root;
            for d in 0..depth {
                let id = cur as usize;
                node_counts[id] += f as usize;
                let (l, r) = raw_children[id];
                cur = if ((code >> d) & 1) == 0 { l } else { r };
            }
        }

        // Top-down recursive 2-way partitioning: sequential L1-friendly writes per node,
        // skipping child buffer allocation for leaves, with fork-join parallelism on large upper subtrees.
        struct BuildCtx<'a> {
            raw_children: &'a [(u16, u16)],
            node_counts: &'a [usize],
            code_bits: &'a [u64; ALPHABET_SIZE],
        }

        const PAR_MIN_LEN: usize = 65_536;
        const PAR_MAX_DEPTH: u8 = 3;

        fn partition_node(
            ctx: &BuildCtx<'_>,
            node_id: u16,
            depth: u8,
            syms: &[u16],
        ) -> (CompactBitVec, Vec<u16>, Vec<u16>) {
            let (left, right) = ctx.raw_children[node_id as usize];
            let left_internal = (left & LEAF_FLAG) == 0;
            let right_internal = (right & LEAF_FLAG) == 0;

            let mut left_syms = if left_internal {
                Vec::with_capacity(ctx.node_counts[left as usize])
            } else {
                Vec::new()
            };
            let mut right_syms = if right_internal {
                Vec::with_capacity(ctx.node_counts[right as usize])
            } else {
                Vec::new()
            };

            let mut words = vec![0u64; syms.len().div_ceil(64)];
            let mask = 1u64 << depth;
            let mut chunks = syms.chunks_exact(64);
            for (wi, chunk) in chunks.by_ref().enumerate() {
                let mut w = 0u64;
                for (bit_idx, &sym) in chunk.iter().enumerate() {
                    let code = unsafe { *ctx.code_bits.get_unchecked(sym as usize) };
                    if (code & mask) == 0 {
                        if left_internal {
                            left_syms.push(sym);
                        }
                    } else {
                        w |= 1u64 << bit_idx;
                        if right_internal {
                            right_syms.push(sym);
                        }
                    }
                }
                words[wi] = w;
            }
            let rem = chunks.remainder();
            if !rem.is_empty() {
                let mut w = 0u64;
                for (bit_idx, &sym) in rem.iter().enumerate() {
                    let code = unsafe { *ctx.code_bits.get_unchecked(sym as usize) };
                    if (code & mask) == 0 {
                        if left_internal {
                            left_syms.push(sym);
                        }
                    } else {
                        w |= 1u64 << bit_idx;
                        if right_internal {
                            right_syms.push(sym);
                        }
                    }
                }
                if let Some(last) = words.last_mut() {
                    *last = w;
                }
            }

            let bits = CompactBitVec::from_words(syms.len(), &words);
            (bits, left_syms, right_syms)
        }

        fn build_subtree_owned(
            ctx: &BuildCtx<'_>,
            node_id: u16,
            depth: u8,
            syms: Vec<u16>,
            out: &mut Vec<(u16, CompactBitVec)>,
        ) {
            let (bits, left_syms, right_syms) = partition_node(ctx, node_id, depth, &syms);
            drop(syms);
            recurse_children(ctx, node_id, depth, bits, left_syms, right_syms, out);
        }

        fn recurse_children(
            ctx: &BuildCtx<'_>,
            node_id: u16,
            depth: u8,
            bits: CompactBitVec,
            left_syms: Vec<u16>,
            right_syms: Vec<u16>,
            out: &mut Vec<(u16, CompactBitVec)>,
        ) {
            out.push((node_id, bits));
            let (left, right) = ctx.raw_children[node_id as usize];
            let left_internal = (left & LEAF_FLAG) == 0;
            let right_internal = (right & LEAF_FLAG) == 0;
            let next_depth = depth + 1;

            if left_internal
                && right_internal
                && depth < PAR_MAX_DEPTH
                && left_syms.len() >= PAR_MIN_LEN
                && right_syms.len() >= PAR_MIN_LEN
            {
                let mut right_out = Vec::new();
                std::thread::scope(|s| {
                    let r_handle = s.spawn(|| {
                        let mut ro = Vec::new();
                        build_subtree_owned(ctx, right, next_depth, right_syms, &mut ro);
                        ro
                    });
                    build_subtree_owned(ctx, left, next_depth, left_syms, out);
                    right_out = r_handle.join().expect("wavelet builder thread panicked");
                });
                out.extend(right_out);
            } else {
                if left_internal {
                    build_subtree_owned(ctx, left, next_depth, left_syms, out);
                }
                if right_internal {
                    build_subtree_owned(ctx, right, next_depth, right_syms, out);
                }
            }
        }

        let ctx = BuildCtx {
            raw_children: &raw_children,
            node_counts: &node_counts,
            code_bits: &code_bits,
        };
        let mut built: Vec<(u16, CompactBitVec)> = Vec::with_capacity(num_nodes);
        let (root_bits, left_syms, right_syms) = partition_node(&ctx, root, 0, bwt);
        recurse_children(&ctx, root, 0, root_bits, left_syms, right_syms, &mut built);

        let mut slots: Vec<Option<CompactBitVec>> = (0..num_nodes).map(|_| None).collect();
        for (id, bits) in built {
            slots[id as usize] = Some(bits);
        }

        let nodes: Vec<WtNode> = raw_children
            .into_iter()
            .zip(slots)
            .map(|((left, right), bits)| WtNode {
                left,
                right,
                bits: bits.expect("every internal wavelet node must be built"),
            })
            .collect();

        Self {
            root,
            len,
            nodes,
            codes,
            present,
        }
    }

    #[inline]
    pub fn contains_symbol(&self, sym: u16) -> bool {
        (sym as usize) < ALPHABET_SIZE && self.present[sym as usize]
    }

    /// Count occurrences of `sym` in `bwt[0..pos)`.
    /// On `x86_64`, dispatches once per root-to-leaf walk into a `#[target_feature]` inner loop
    /// so every wavelet level compiles with native `popcnt`/`avx2` and zero cross-ABI call overhead.
    #[inline]
    pub fn rank(&self, sym: u16, mut pos: u32) -> u32 {
        if pos == 0 || !self.contains_symbol(sym) {
            return 0;
        }
        pos = pos.min(self.len);
        if (self.root & LEAF_FLAG) != 0 {
            return if (self.root & !LEAF_FLAG) == sym {
                pos
            } else {
                0
            };
        }
        let (code, depth) = unsafe { *self.codes.get_unchecked(sym as usize) };
        #[cfg(target_arch = "x86_64")]
        {
            use crate::index::bitvec::simd_x86;
            match simd_x86::mode() {
                simd_x86::MODE_AVX2 => {
                    return unsafe { self.rank_walk_avx2(code, depth, pos) };
                }
                simd_x86::MODE_POPCNT => {
                    return unsafe { self.rank_walk_popcnt(code, depth, pos) };
                }
                _ => {}
            }
        }
        let mut cur = self.root;
        for d in 0..depth {
            let node = unsafe { self.nodes.get_unchecked(cur as usize) };
            if ((code >> d) & 1) == 0 {
                pos = node.bits.rank0(pos);
                cur = node.left;
            } else {
                pos = node.bits.rank1(pos);
                cur = node.right;
            }
            if pos == 0 {
                return 0;
            }
        }
        pos
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    unsafe fn rank_walk_avx2(&self, code: u64, depth: u8, mut pos: u32) -> u32 {
        let mut cur = self.root;
        for d in 0..depth {
            let node = self.nodes.get_unchecked(cur as usize);
            let r1 = node.bits.rank1_in_avx2(pos);
            if ((code >> d) & 1) == 0 {
                pos -= r1;
                cur = node.left;
            } else {
                pos = r1;
                cur = node.right;
            }
            if pos == 0 {
                return 0;
            }
        }
        pos
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "popcnt")]
    unsafe fn rank_walk_popcnt(&self, code: u64, depth: u8, mut pos: u32) -> u32 {
        let mut cur = self.root;
        for d in 0..depth {
            let node = self.nodes.get_unchecked(cur as usize);
            let r1 = node.bits.rank1_in_popcnt(pos);
            if ((code >> d) & 1) == 0 {
                pos -= r1;
                cur = node.left;
            } else {
                pos = r1;
                cur = node.right;
            }
            if pos == 0 {
                return 0;
            }
        }
        pos
    }

    /// Returns `(bwt[pos], rank(bwt[pos], pos))` in a single root-to-leaf walk.
    #[inline]
    pub fn access_and_rank(&self, mut pos: u32) -> (u16, u32) {
        debug_assert!(pos < self.len);
        #[cfg(target_arch = "x86_64")]
        {
            use crate::index::bitvec::simd_x86;
            match simd_x86::mode() {
                simd_x86::MODE_AVX2 => {
                    return unsafe { self.access_and_rank_walk_avx2(pos) };
                }
                simd_x86::MODE_POPCNT => {
                    return unsafe { self.access_and_rank_walk_popcnt(pos) };
                }
                _ => {}
            }
        }
        let mut cur = self.root;
        while (cur & LEAF_FLAG) == 0 {
            let node = unsafe { self.nodes.get_unchecked(cur as usize) };
            let (bit, r1) = node.bits.access_and_rank1(pos);
            if bit {
                pos = r1;
                cur = node.right;
            } else {
                pos -= r1;
                cur = node.left;
            }
        }
        (cur & !LEAF_FLAG, pos)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2", enable = "popcnt")]
    unsafe fn access_and_rank_walk_avx2(&self, mut pos: u32) -> (u16, u32) {
        let mut cur = self.root;
        while (cur & LEAF_FLAG) == 0 {
            let node = self.nodes.get_unchecked(cur as usize);
            let (bit, r1) = node.bits.access_and_rank1_in_avx2(pos);
            if bit {
                pos = r1;
                cur = node.right;
            } else {
                pos -= r1;
                cur = node.left;
            }
        }
        (cur & !LEAF_FLAG, pos)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "popcnt")]
    unsafe fn access_and_rank_walk_popcnt(&self, mut pos: u32) -> (u16, u32) {
        let mut cur = self.root;
        while (cur & LEAF_FLAG) == 0 {
            let node = self.nodes.get_unchecked(cur as usize);
            let (bit, r1) = node.bits.access_and_rank1_in_popcnt(pos);
            if bit {
                pos = r1;
                cur = node.right;
            } else {
                pos -= r1;
                cur = node.left;
            }
        }
        (cur & !LEAF_FLAG, pos)
    }

    /// Collect all distinct symbols and their exact frequencies inside `bwt[lo..hi)`.
    pub fn range_frequencies(&self, lo: u32, hi: u32) -> Vec<(u16, u32)> {
        let mut out = Vec::new();
        if lo >= hi || self.len == 0 {
            return out;
        }
        self.range_freq_rec(self.root, lo, hi.min(self.len), &mut out);
        out
    }

    fn range_freq_rec(&self, cur: u16, lo: u32, hi: u32, out: &mut Vec<(u16, u32)>) {
        if lo >= hi {
            return;
        }
        if (cur & LEAF_FLAG) != 0 {
            out.push((cur & !LEAF_FLAG, hi - lo));
            return;
        }
        let node = &self.nodes[cur as usize];
        let r1_lo = node.bits.rank1(lo);
        let r1_hi = node.bits.rank1(hi);
        let r0_lo = lo - r1_lo;
        let r0_hi = hi - r1_hi;
        if r0_hi > r0_lo {
            self.range_freq_rec(node.left, r0_lo, r0_hi, out);
        }
        if r1_hi > r1_lo {
            self.range_freq_rec(node.right, r1_lo, r1_hi, out);
        }
    }

    pub fn is_mmap_backed(&self) -> bool {
        self.nodes.iter().any(|n| n.bits.is_mmap_backed())
    }

    pub fn byte_size(&self) -> usize {
        8 + self
            .nodes
            .iter()
            .map(|n| 4 + n.bits.byte_size())
            .sum::<usize>()
    }

    /// Serialized footprint using 8-byte-aligned node headers (`PVM1` v4).
    pub fn aligned_byte_size(&self) -> usize {
        8 + self
            .nodes
            .iter()
            .map(|n| 8 + n.bits.byte_size())
            .sum::<usize>()
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        self.write_with_alignment(w, false)
    }

    pub(crate) fn write_aligned_to<W: Write>(&self, w: &mut W) -> Result<()> {
        self.write_with_alignment(w, true)
    }

    fn write_with_alignment<W: Write>(&self, w: &mut W, aligned: bool) -> Result<()> {
        w.write_all(&self.root.to_le_bytes())?;
        w.write_all(&self.len.to_le_bytes())?;
        w.write_all(&(self.nodes.len() as u16).to_le_bytes())?;
        for node in &self.nodes {
            w.write_all(&node.left.to_le_bytes())?;
            w.write_all(&node.right.to_le_bytes())?;
            if aligned {
                w.write_all(&0u32.to_le_bytes())?;
            }
            node.bits.write_to(w)?;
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
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr)?;
        let root = u16::from_le_bytes(hdr[0..2].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[2..6].try_into().unwrap());
        let num_nodes = u16::from_le_bytes(hdr[6..8].try_into().unwrap()) as usize;

        let mut nodes = Vec::with_capacity(num_nodes);
        for _ in 0..num_nodes {
            let (left, right) = if aligned {
                let mut ch = [0u8; 8];
                r.read_exact(&mut ch)?;
                (
                    u16::from_le_bytes(ch[0..2].try_into().unwrap()),
                    u16::from_le_bytes(ch[2..4].try_into().unwrap()),
                )
            } else {
                let mut ch = [0u8; 4];
                r.read_exact(&mut ch)?;
                (
                    u16::from_le_bytes(ch[0..2].try_into().unwrap()),
                    u16::from_le_bytes(ch[2..4].try_into().unwrap()),
                )
            };
            let bits = CompactBitVec::read_from(r)?;
            nodes.push(WtNode { left, right, bits });
        }

        Self::finish_loaded(root, len, nodes)
    }

    pub(crate) fn from_mmap(
        region: &Arc<MmapRegion>,
        offset: &mut usize,
        limit: usize,
        aligned: bool,
    ) -> Result<Self> {
        let bytes = region.as_bytes();
        let hdr_end = offset
            .checked_add(8)
            .ok_or_else(|| PageVmError::Format("wavelet header offset overflow".into()))?;
        if hdr_end > limit || hdr_end > bytes.len() {
            return Err(PageVmError::Format("truncated wavelet header".into()));
        }
        let root = u16::from_le_bytes(bytes[*offset..*offset + 2].try_into().unwrap());
        let len = u32::from_le_bytes(bytes[*offset + 2..*offset + 6].try_into().unwrap());
        let num_nodes =
            u16::from_le_bytes(bytes[*offset + 6..*offset + 8].try_into().unwrap()) as usize;
        *offset = hdr_end;

        let node_hdr_len = if aligned { 8 } else { 4 };
        let mut nodes = Vec::with_capacity(num_nodes);
        for _ in 0..num_nodes {
            let ch_end = offset
                .checked_add(node_hdr_len)
                .ok_or_else(|| PageVmError::Format("wavelet node header overflow".into()))?;
            if ch_end > limit || ch_end > bytes.len() {
                return Err(PageVmError::Format("truncated wavelet node header".into()));
            }
            let left = u16::from_le_bytes(bytes[*offset..*offset + 2].try_into().unwrap());
            let right = u16::from_le_bytes(bytes[*offset + 2..*offset + 4].try_into().unwrap());
            *offset = ch_end;
            let bits = CompactBitVec::from_mmap(region, offset, limit)?;
            nodes.push(WtNode { left, right, bits });
        }

        Self::finish_loaded(root, len, nodes)
    }

    fn finish_loaded(root: u16, len: u32, nodes: Vec<WtNode>) -> Result<Self> {
        let mut codes = vec![(0u64, 0u8); ALPHABET_SIZE];
        let mut present = vec![false; ALPHABET_SIZE];

        if len > 0 {
            fn rebuild_codes(
                cur: u16,
                path: u64,
                depth: u8,
                nodes: &[WtNode],
                codes: &mut [(u64, u8)],
                present: &mut [bool],
            ) -> Result<()> {
                if (cur & LEAF_FLAG) != 0 {
                    let sym = (cur & !LEAF_FLAG) as usize;
                    if sym >= ALPHABET_SIZE {
                        return Err(PageVmError::Format(format!("invalid WT symbol: {sym}")));
                    }
                    codes[sym] = (path, depth);
                    present[sym] = true;
                    return Ok(());
                }
                let id = cur as usize;
                if id >= nodes.len() || depth >= 64 {
                    return Err(PageVmError::Format("corrupt wavelet tree topology".into()));
                }
                let n = &nodes[id];
                rebuild_codes(n.left, path, depth + 1, nodes, codes, present)?;
                rebuild_codes(
                    n.right,
                    path | (1u64 << depth),
                    depth + 1,
                    nodes,
                    codes,
                    present,
                )?;
                Ok(())
            }
            rebuild_codes(root, 0, 0, &nodes, &mut codes, &mut present)?;
        }

        Ok(Self {
            root,
            len,
            nodes,
            codes,
            present,
        })
    }
}
