use pagevm::index::bitvec::CompactBitVec;
use pagevm::index::packed::PackedInts;
use pagevm::index::sais::{build_lcp_kasai, build_suffix_array};
use pagevm::index::wavelet::HuffmanWaveletTree;
use pagevm::index::{FmIndex, DOC_SEP};

fn naive_suffix_array(text: &[u32]) -> Vec<u32> {
    let mut sa: Vec<u32> = (0..text.len() as u32).collect();
    sa.sort_by_key(|&a| &text[a as usize..]);
    sa
}

/// Deterministic xorshift64 PRNG so randomized property tests are 100% reproducible.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[test]
fn test_compact_bitvec_exhaustive_patterns() {
    let mut rng = Rng(0xDEADBEEF_CAFEBABE);
    let lengths = [
        0usize, 1, 2, 7, 63, 64, 65, 127, 128, 1023, 1024, 1025, 2047, 2048, 2049, 2500, 4096, 5001,
    ];

    for &n in &lengths {
        // 1. All zeros
        let zeros = vec![0u64; n.div_ceil(64)];
        let bv0 = CompactBitVec::from_words(n, &zeros);
        assert_eq!(bv0.total_ones(), 0);
        for i in 0..=n as u32 {
            assert_eq!(bv0.rank1(i), 0);
            assert_eq!(bv0.rank0(i), i);
        }

        // 2. All ones
        let ones = vec![u64::MAX; n.div_ceil(64)];
        let bv1 = CompactBitVec::from_words(n, &ones);
        assert_eq!(bv1.total_ones(), n as u32);
        for i in 0..=n as u32 {
            assert_eq!(bv1.rank1(i), i);
            assert_eq!(bv1.rank0(i), 0);
        }

        // 3. Mixed runs of all-0, all-1, and random words (like BWT)
        let mut words = vec![0u64; n.div_ceil(64)];
        for w in &mut words {
            *w = match rng.next() % 5 {
                0 | 1 => 0,
                2 => u64::MAX,
                _ => rng.next(),
            };
        }
        let bv = CompactBitVec::from_words(n, &words);
        let mut expected_ones = 0u32;
        for i in 0..n {
            let bit = ((words[i / 64] >> (i % 64)) & 1) != 0;
            assert_eq!(
                bv.rank1(i as u32),
                expected_ones,
                "rank1 mismatch at n={n}, i={i}"
            );
            let (got_bit, got_r1) = bv.access_and_rank1(i as u32);
            assert_eq!(got_bit, bit, "bit mismatch at n={n}, i={i}");
            assert_eq!(
                got_r1, expected_ones,
                "access_and_rank1 mismatch at n={n}, i={i}"
            );
            if bit {
                expected_ones += 1;
            }
        }
        assert_eq!(bv.rank1(n as u32), expected_ones);
        assert_eq!(bv.total_ones(), expected_ones);

        // Serialization roundtrip
        let mut buf = Vec::new();
        bv.write_to(&mut buf).unwrap();
        let bv2 = CompactBitVec::read_from(&mut buf.as_slice()).unwrap();
        assert_eq!(bv2.total_ones(), expected_ones);
        for i in (0..=n).step_by(7) {
            assert_eq!(bv2.rank1(i as u32), bv.rank1(i as u32));
        }
    }
}

#[test]
fn test_packed_ints_roundtrip() {
    let mut rng = Rng(42);
    for max_val in [0u32, 1, 2, 3, 7, 15, 255, 65535, 1_000_000, u32::MAX] {
        let vals: Vec<u32> = (0..300)
            .map(|_| {
                if max_val == 0 {
                    0
                } else {
                    (rng.next() as u32) % (max_val.saturating_add(1).max(1))
                }
            })
            .collect();
        let packed = PackedInts::from_slice(&vals);
        for (i, &v) in vals.iter().enumerate() {
            assert_eq!(packed.get(i), v);
        }
        let mut buf = Vec::new();
        packed.write_to(&mut buf).unwrap();
        let packed2 = PackedInts::read_from(&mut buf.as_slice()).unwrap();
        for (i, &v) in vals.iter().enumerate() {
            assert_eq!(packed2.get(i), v);
        }
    }
}

#[test]
fn test_sais_against_naive_edge_and_random() {
    let edge_cases: Vec<Vec<u32>> = vec![
        vec![0],
        vec![1, 0],
        vec![5, 5, 0],
        vec![1, 1, 1, 1, 1, 1, 1, 0],
        vec![1, 2, 1, 2, 1, 2, 1, 2, 0],
        vec![9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 0],
        // "mmiissiissiippii$" classic SA-IS stress string
        b"mmiissiissiippii"
            .iter()
            .map(|&b| b as u32)
            .chain(std::iter::once(0))
            .collect(),
        // Fibonacci word
        b"abaababaabaababaababa"
            .iter()
            .map(|&b| b as u32)
            .chain(std::iter::once(0))
            .collect(),
    ];

    for t in &edge_cases {
        let got = build_suffix_array(t, 258);
        let exp = naive_suffix_array(t);
        assert_eq!(got, exp, "SA-IS mismatch on edge case len={}", t.len());
    }

    // 250 random inputs across tiny and full alphabets
    let mut rng = Rng(123456789);
    for alpha in [2usize, 3, 5, 16, 257] {
        for _ in 0..50 {
            let len = (rng.next() % 180) as usize + 1;
            let t: Vec<u32> = (0..len)
                .map(|_| (rng.next() as usize % (alpha - 1) + 1) as u32)
                .chain(std::iter::once(0))
                .collect();
            let got = build_suffix_array(&t, alpha);
            let exp = naive_suffix_array(&t);
            assert_eq!(got, exp, "SA-IS mismatch alpha={alpha} len={len}");
        }
    }
}

#[test]
fn test_kasai_lcp_stops_at_doc_sep() {
    let mut t: Vec<u32> = b"hello world".iter().map(|&b| b as u32 + 1).collect();
    t.push(DOC_SEP as u32);
    t.extend(b"hello world".iter().map(|&b| b as u32 + 1));
    t.push(0);
    let sa = build_suffix_array(&t, 258);
    let lcp = build_lcp_kasai(&t, &sa, DOC_SEP as u32);
    assert_eq!(*lcp.iter().max().unwrap(), 11);
}

#[test]
fn test_huffman_wavelet_tree_rank_and_range_freq() {
    let mut rng = Rng(987654321);
    let bwt: Vec<u16> = (0..1500)
        .map(|i| match i % 10 {
            0..=4 => 98, // skewed high-frequency symbol
            5..=7 => 101,
            _ => (rng.next() % 258) as u16,
        })
        .collect();
    let wt = HuffmanWaveletTree::build(&bwt);

    for pos in 0..bwt.len() {
        let (sym, r) = wt.access_and_rank(pos as u32);
        assert_eq!(sym, bwt[pos]);
        let naive_r = bwt[..pos].iter().filter(|&&x| x == sym).count() as u32;
        assert_eq!(r, naive_r);
        assert_eq!(wt.rank(sym, pos as u32), naive_r);
    }

    let freqs = wt.range_frequencies(100, 600);
    let sum: u32 = freqs.iter().map(|x| x.1).sum();
    assert_eq!(sum, 500);
    for (sym, cnt) in freqs {
        let naive = bwt[100..600].iter().filter(|&&x| x == sym).count() as u32;
        assert_eq!(cnt, naive);
    }

    let mut buf = Vec::new();
    wt.write_to(&mut buf).unwrap();
    let wt2 = HuffmanWaveletTree::read_from(&mut buf.as_slice()).unwrap();
    assert_eq!(wt2.rank(98, 1234), wt.rank(98, 1234));
    assert_eq!(wt2.access_and_rank(777), wt.access_and_rank(777));
}

#[test]
fn test_fm_index_multidoc_utf8_cjk_binary_and_lossless_extract() {
    let doc1 =
        "PageVM: 零切块、零向量的虚拟内存引擎! ErrorCode::E_TIMEOUT_404 happens here.\n".repeat(4);
    let doc2 = "Another document with mixed Case: Pagevm, PAGEVM, and 中文检索测试 🚀.\n".repeat(3);
    let doc3: Vec<u8> = vec![0x00, 0x01, 0x02, 0xFF, 0xFE, b'A', b'B', 0x00, b'Z'];

    let docs: Vec<&[u8]> = vec![doc1.as_bytes(), doc2.as_bytes(), doc3.as_slice()];
    let (fm, starts, _dupes) = FmIndex::build_from_docs(&docs, 16, 32, Some(24)).unwrap();

    // Lossless byte-exact roundtrip for every document
    assert_eq!(
        fm.extract_range(starts[0], starts[0] + doc1.len() as u32),
        doc1.as_bytes()
    );
    assert_eq!(
        fm.extract_range(starts[1], starts[1] + doc2.len() as u32),
        doc2.as_bytes()
    );
    assert_eq!(
        fm.extract_range(starts[2], starts[2] + doc3.len() as u32),
        doc3.as_slice()
    );

    // Exact cross-document isolation: boundary sequence must NOT match
    assert_eq!(fm.count(b"here.\nAnother"), 0);

    // Exact English, symbol, CJK, and emoji counts
    assert_eq!(fm.count(b"ErrorCode::E_TIMEOUT_404"), 4);
    assert_eq!(fm.count("虚拟内存引擎".as_bytes()), 4);
    assert_eq!(fm.count("中文检索测试 🚀".as_bytes()), 3);
    assert_eq!(fm.count(&[0x00, 0x01, 0x02, 0xFF]), 1);

    // Case-insensitive search (contiguous + strided across multiple case variants)
    let (ci_cnt, ci_hits) = fm.locate_case_insensitive(b"pagevm", 50);
    assert_eq!(ci_cnt, 4 + 3 * 2); // 4 in doc1 + 2 per repeat (Pagevm, PAGEVM) in doc2
    assert_eq!(ci_hits.len(), 10);

    let (strided_cnt, strided_hits) = fm.locate_case_insensitive_strided(b"pagevm", 5);
    assert_eq!(strided_cnt, 10);
    assert_eq!(strided_hits.len(), 5);
    assert!(strided_hits.iter().any(|&o| o < starts[1]));
    assert!(strided_hits.iter().any(|&o| o >= starts[1]));
    assert!(strided_hits.windows(2).all(|w| w[0] < w[1]));

    let (exact_s_cnt, exact_s_hits) = fm.locate_strided(b"ErrorCode::E_TIMEOUT_404", 2);
    assert_eq!(exact_s_cnt, 4);
    assert_eq!(exact_s_hits.len(), 2);
    assert!(exact_s_hits[0] < exact_s_hits[1]);

    // Binary serialization roundtrip
    let mut blob = Vec::new();
    fm.write_to(&mut blob).unwrap();
    let fm2 = FmIndex::read_from(&mut blob.as_slice()).unwrap();
    assert_eq!(fm2.count("虚拟内存引擎".as_bytes()), 4);
    assert_eq!(
        fm2.extract_range(starts[1], starts[1] + doc2.len() as u32),
        doc2.as_bytes()
    );

    // Next continuations
    let (tot, conts) = fm2.next_continuations(b"ErrorCode::", 16, 5, 64);
    assert_eq!(tot, 4);
    assert!(conts.iter().any(|(s, _)| s.starts_with("E_TIMEOUT_404")));
}

#[test]
fn test_fm_index_compression_sub_raw_size_on_repetitive_corpus() {
    let sample = r#"
# Architecture Specification
The PageVM memory management unit mounts intact structural pages directly from a compressed
Burrows-Wheeler Transform self-index using Huffman-shaped wavelet trees and uniform-word elision.
pub fn backward_search(pattern: &[u8]) -> (u32, u32) {
    // O(|pattern|) exact substring matching with zero chunking and zero vector embeddings.
}
"#;
    let corpus = sample.repeat(400); // ~140 KiB
    let (fm, starts, _) = FmIndex::build_from_docs(&[corpus.as_bytes()], 32, 64, None).unwrap();
    let bd = fm.size_breakdown();
    let ratio = bd.total_bytes as f64 / corpus.len() as f64;
    assert!(
        ratio < 0.45,
        "expected sub-raw self-index ratio < 0.45, got {ratio:.3} ({} vs {} bytes)",
        bd.total_bytes,
        corpus.len()
    );
    assert_eq!(
        fm.extract_range(starts[0], starts[0] + corpus.len() as u32),
        corpus.as_bytes()
    );
}

#[test]
fn test_simd_popcount_slice_parity_and_batch_boundaries() {
    use pagevm::index::bitvec::{active_popcount_kernel, popcount_slice, popcount_slice_scalar};

    let kernel = active_popcount_kernel();
    assert!(
        matches!(kernel, "avx2+popcnt" | "popcnt" | "neon" | "scalar"),
        "unexpected popcount kernel: {kernel}"
    );

    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    // Cover tiny tails, SIMD vector sizes (2, 4, 8), superblock max (15, 31, 32),
    // and multi-batch accumulator rollovers (62, 64, 124, 128, 248, 300).
    let mut lengths: Vec<usize> = (0..=40).collect();
    lengths.extend_from_slice(&[
        61, 62, 63, 64, 65, 123, 124, 125, 127, 128, 247, 248, 249, 300,
    ]);

    for &n in &lengths {
        let patterns: [Vec<u64>; 4] = [
            vec![0u64; n],
            vec![u64::MAX; n],
            vec![0x5555_AAAA_3333_CCCC; n],
            (0..n).map(|_| rng.next()).collect(),
        ];
        for words in &patterns {
            let expected = popcount_slice_scalar(words);
            assert_eq!(popcount_slice(words), expected, "dispatch mismatch len={n}");
            #[cfg(target_arch = "x86_64")]
            {
                if let Some(got) = pagevm::index::bitvec::popcount_slice_avx2_if_supported(words) {
                    assert_eq!(got, expected, "avx2 mismatch len={n}");
                }
                if let Some(got) = pagevm::index::bitvec::popcount_slice_popcnt_if_supported(words)
                {
                    assert_eq!(got, expected, "popcnt mismatch len={n}");
                }
            }
        }
    }

    // Verify rank1 (SIMD dispatched) matches rank1_scalar on every position of dense 2048-bit blocks
    // (forces raw_words >= 8 inside prefix_before_word in both forward and backward directions).
    let n_bits: usize = 6144 + 77;
    let dense: Vec<u64> = (0..n_bits.div_ceil(64))
        .map(|_| {
            let v = rng.next();
            if v == 0 || v == u64::MAX {
                0xA5A5_5A5A_F00F_0FF0
            } else {
                v
            }
        })
        .collect();
    let bv = CompactBitVec::from_words(n_bits, &dense);
    for pos in 0..=n_bits as u32 {
        assert_eq!(
            bv.rank1(pos),
            bv.rank1_scalar(pos),
            "rank1 SIMD vs scalar mismatch at pos={pos}"
        );
    }
}

#[test]
fn test_packed_ints_rejects_truncated_word_count() {
    let vals: Vec<u32> = (0..100).map(|i| i * 17).collect();
    let p = PackedInts::from_slice(&vals);
    let mut raw = Vec::new();
    p.write_to(&mut raw).unwrap();
    // Corrupt num_words (bytes 5..9) to 1 while len=100, width>0.
    raw[5..9].copy_from_slice(&1u32.to_le_bytes());
    let err = PackedInts::read_from(&mut raw.as_slice());
    assert!(err.is_err(), "expected truncated packed array rejection");
}
