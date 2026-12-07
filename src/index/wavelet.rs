use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{Read, Write};

use crate::error::{PageVmError, Result};
use crate::index::bitvec::CompactBitVec;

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

        // Build each internal node's bitvector in a single pass per node via streaming counters.
        // We compute exact node lengths first so we avoid intermediate Vec<u16> copies!
        let num_nodes = raw_children.len();
        let mut node_counts = vec![0usize; num_nodes];
        for (sym, &f) in freq.iter().enumerate() {
            if f == 0 {
                continue;
            }
            let (code, depth) = codes[sym];
            let mut cur = root;
            for d in 0..depth {
                let id = cur as usize;
                node_counts[id] += f as usize;
                let (l, r) = raw_children[id];
                cur = if ((code >> d) & 1) == 0 { l } else { r };
            }
        }

        let mut raw_words: Vec<Vec<u64>> = node_counts
            .iter()
            .map(|&cnt| vec![0u64; cnt.div_ceil(64)])
            .collect();
        let mut cursors = vec![0usize; num_nodes];

        for &sym in bwt {
            let (code, depth) = unsafe { *codes.get_unchecked(sym as usize) };
            let mut cur = root;
            for d in 0..depth {
                let id = cur as usize;
                let bit = (code >> d) & 1;
                let pos = cursors[id];
                cursors[id] = pos + 1;
                if bit != 0 {
                    raw_words[id][pos >> 6] |= 1u64 << (pos & 63);
                }
                let (l, r) = raw_children[id];
                cur = if bit == 0 { l } else { r };
            }
        }

        let nodes: Vec<WtNode> = raw_children
            .into_iter()
            .enumerate()
            .map(|(id, (left, right))| {
                let words = std::mem::take(&mut raw_words[id]);
                WtNode {
                    left,
                    right,
                    bits: CompactBitVec::from_words(node_counts[id], &words),
                }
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

    /// Returns `(bwt[pos], rank(bwt[pos], pos))` in a single root-to-leaf walk.
    #[inline]
    pub fn access_and_rank(&self, mut pos: u32) -> (u16, u32) {
        debug_assert!(pos < self.len);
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

    pub fn byte_size(&self) -> usize {
        8 + self
            .nodes
            .iter()
            .map(|n| 4 + n.bits.byte_size())
            .sum::<usize>()
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        w.write_all(&self.root.to_le_bytes())?;
        w.write_all(&self.len.to_le_bytes())?;
        w.write_all(&(self.nodes.len() as u16).to_le_bytes())?;
        for node in &self.nodes {
            w.write_all(&node.left.to_le_bytes())?;
            w.write_all(&node.right.to_le_bytes())?;
            node.bits.write_to(w)?;
        }
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self> {
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr)?;
        let root = u16::from_le_bytes(hdr[0..2].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[2..6].try_into().unwrap());
        let num_nodes = u16::from_le_bytes(hdr[6..8].try_into().unwrap()) as usize;

        let mut nodes = Vec::with_capacity(num_nodes);
        for _ in 0..num_nodes {
            let mut ch = [0u8; 4];
            r.read_exact(&mut ch)?;
            let left = u16::from_le_bytes(ch[0..2].try_into().unwrap());
            let right = u16::from_le_bytes(ch[2..4].try_into().unwrap());
            let bits = CompactBitVec::read_from(r)?;
            nodes.push(WtNode { left, right, bits });
        }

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
