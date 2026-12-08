# PageVM Architecture

PageVM models external knowledge like **operating system virtual memory** instead of a flat bag of chunked embeddings.

## 1. Compressed FM-Index Self-Index (`src/index/`)

Classic vector RAG pipelines keep three bloated artifacts on disk: raw text, inverted/BM25 postings, and 1536-dim floating-point embeddings with HNSW graph edges (commonly **10×–14×** larger than the source corpus).

PageVM replaces that entire stack with a single **lossless compressed self-index** inside each `.pvm` segment:

1. **Alphabet encoding**: Every raw byte `b ∈ [0, 255]` maps to `b + 1` (`1..=256`). Symbol `0` is the unique trailing global sentinel `$`. Symbol `257` (`DOC_SEP`) separates documents so `count()` and `locate()` **never produce false matches across document boundaries**, while supporting arbitrary UTF-8, CJK, emoji, and binary bytes without escaping.
2. **Linear-time SA-IS (`src/index/sais.rs`)**: Implements Nong–Zhang–Chan (2009) Suffix Array Induced Sorting in pure safe Rust (`O(n)` worst-case time) plus Kasai's `O(n)` LCP array algorithm (used during build/compaction to discover exact repeated passages without embeddings).
3. **Burrows-Wheeler Transform + Parallel Huffman-Shaped Wavelet Tree (`src/index/wavelet.rs`)**:
   - Frequent bytes sit near the root (zero-order entropy coding `H_0`).
   - BWT clusters characters sharing similar right-hand contexts, creating long runs of identical bits inside every wavelet node's bitvector.
   - Built via **top-down recursive 2-way partitioning**: writes 64-bit bitvector words sequentially (L1-cache-friendly), skips allocating child buffers for leaf branches, and spawns fork-join `std::thread::scope` workers on upper subtrees (`depth < 3`, both halves `>= 65,536` symbols) with zero external dependencies.
4. **Uniform-Word-Elided `CompactBitVec` (`src/index/bitvec.rs`)**:
   - Groups bits into **2048-bit cache-line-friendly superblocks** (`32 × u64` words) with a `16`-byte `#[repr(C)]` header (`rank_base: u32`, `payload_base: u32`, `tags: u64` storing 32 × 2-bit tags — 4 superblocks fit exactly per 64-byte cache line, only **6.25%** metadata overhead).
   - Tag `00` = all-zero `u64` (**0 payload bytes**); tag `01` = all-one `u64` (**0 payload bytes**); tag `10` = mixed `u64` stored in `payload`. Completely uniform bitvectors store zero superblocks and zero payload words.
   - **Bidirectional SIMD / SWAR popcount scan**: counts `TAG_ONE` and `TAG_RAW` masks in parallel with `count_ones()`. For `blk <= 16` accumulates forward from `sb.rank_base`; for `blk > 16` subtracts backward from `superblocks[sb_idx + 1].rank_base`, cutting worst-case payload word pops strictly in half (`31 → 15`) with zero extra memory. Runtime CPU detection (`active_popcount_kernel()`) dispatches to `avx2+popcnt` (out-of-line 256-bit `vpshufb` + `vpsadbw` for `>= 12` raw words + 4-way unrolled hardware `popcnt`), `popcnt`, `aarch64` NEON (`vcntq_u8` + pairwise widening), or scalar SWAR, with `#[target_feature]` hoisted to the full root-to-leaf walk in `HuffmanWaveletTree`.
   - `read_from` and `from_mmap` strictly validate tag legality (`0b11` rejected), payload-base continuity, and rank monotonicity before any unchecked indexing occurs (without faulting `payload` pages under `mmap`).
5. **Bit-Packed Sampled SA & ISA (`src/index/packed.rs`)**:
   - Sampled `SA[i]` for `i % sa_rate == 0` (default `32`) maps any suffix-array row back to its corpus offset via LF-mapping without an extra `is_sampled` bitmap.
   - Sampled `ISA[p]` for `p % isa_rate == 0` (default `64`) allows **100% lossless byte-exact reconstruction** of any range `[start, end)` directly backward through the BWT — no duplicate raw text is ever stored on disk.
6. **Branch-and-Bound Case-Insensitive Search, Strided Sampling & Wavelet Range Frequencies**:
   - ASCII letters branch over lower/upper case variants in backward search (pruning empty intervals immediately, with suffix-anchor fallback for pathological caps).
   - `locate_strided` and `locate_case_insensitive_strided` evenly sample large suffix-array intervals `[lo, hi)` (used by `search_pages()` with adaptive sub-token expansion and balanced per-segment quotas) for representative corpus coverage at tightly bounded latency.
   - `range_frequencies(lo, hi)` answers exact preceding-byte distributions in `O(k log σ)`.
   - `lf_step()` uses unchecked `c_table` indexing guaranteed sound by load-time leaf validation (`sym < ALPHABET_SIZE`).

## 2. Binary `.pvm` Segment Format (`PVM1` v5, `src/mmu/page_table.rs`)

```text
+--------+---------+-------+------------+-----------+----------+--------+-------------------------------+-----------+------------------+--------+
| "PVM1" | version | flags | segment_id | raw_bytes | meta_len | fm_len | PMV2 paged-block SegmentMeta  | pad (0..7)| FmIndex binary   | CRC32  |
|  4 B   |  4 B(5) |  4 B  |    8 B     |    8 B    |   8 B    |  8 B   |          meta_len B           | align-8 B |    fm_len B      |  4 B   |
+--------+---------+-------+------------+-----------+----------+--------+-------------------------------+-----------+------------------+--------+
```

- **Demand-Paged `PMV2` Lazy Page Table (`PVM1` v5, `flags & 2`)**: Starts with a `76 B` summary header (`44 + 76 = 120`, 8-byte aligned) carrying exact `total_pages`, `total_lines`, `total_est_tokens`, and `repeated_blocks_count`, followed by two zero-copy 8-byte-aligned `u64` arrays: `doc_spans` (`(fm_start, byte_len)`) and `block_table` (`(rel_offset, byte_len)`), then independently raw-deflate-compressed **64-doc blocks** (`META_BLOCK_DOCS = 64`) and a separate `repeated_blocks` deflate slice. Under `--mmap`, `open_mmap()` inflates **0 blocks** (`1.84 ms` on `hello-algo`, `2.76 ms` on 28.05 MiB `new-api` incl. `manifest.json` — **7.1×** faster than `v4` monolithic gzip!); `read_doc`, `locate`, and `verify_quote` lazily inflate only touched blocks into lock-free `OnceLock<Vec<DocEntry>>` slots, while full scans (`live_docs`, `export_all`) inflate uncached blocks in parallel via `std::thread::scope`.
- **8-Byte Aligned Zero-Copy `FmIndex` (`flags & 1`)**: Inserts `0..7` zero padding bytes after `meta_blob` (covered by CRC32) and aligns wavelet node headers (`8 B`), `CompactBitVec` superblocks/payloads, and `PackedInts` (`16 B` header) to 8-byte boundaries. Little-endian hosts borrow `&[SuperBlock]` and `&[u64]` slices directly from the OS page cache via branchless `AlignedBuf<T>` (`src/index/mmap.rs`, zero external crates). Legacy **`PVM1` v3 and v4** segments remain transparently readable without re-indexing (`pagevm sleep` upgrades them to v5 in-place).
- **Compact Binary Varint Doc Codec**: Uses unsigned LEB128 varints and zigzag delta encoding (`line_anchors`, `repeated_blocks.offsets`), 1-byte `PageKind` and common language enum codes, raw 32-byte SHA-256 digests, and a 1-byte `DocMetadata` presence bitmask, omitting redundant `page.addr`, `page.children`, and `CrossRef.source_doc` fields (rebuilt deterministically per block).
- **Streaming CRC32**: `write_pvm()` hashes header, `meta_blob`, alignment pad, and FM-Index payload directly via a CRC32 writer without duplicating buffers. Heap `VmStore::open()` always verifies CRC32; `--mmap` makes full-file CRC32 opt-in via `--verify` (`2.67–5.47 ms` on `hello-algo` / `new-api`).

## 3. Zero-Chunk Structural Page Table (`src/mmu/parser.rs`)

Rather than slicing every 512 tokens with arbitrary overlap, PageVM parses each document's **native logical tree** in milliseconds with **zero LLM calls**:

- **Markdown**: YAML frontmatter (`title`, `version`, `date`, `author`, `status`, `supersedes`, `tags`), code-fence-aware ATX heading tree (`H1..H6`), preamble, `[md](links)`, and `[[wikilinks]]`.
- **Source Code**: Rust, Python, TypeScript/JavaScript (including `const fn = (...) => {` arrow functions), Go, Java/Kotlin, C/C++, C# — functions, structs, classes, traits, impls, enums, interfaces, modules, and import/use edges.
- **Configs, Schemas & Markup**: TOML/INI sections, YAML top-level keys, pretty-printed JSON top-level keys, SQL DDL (`CREATE TABLE / VIEW / INDEX / FUNCTION / PROCEDURE / TRIGGER`), and HTML headings & links.
- **Zero Per-File Regex Overhead**: All parser regular expressions are compiled once via `std::sync::OnceLock`, preceded by fast literal pre-checks, with `O(n)` deferred page token accounting (`push_open_page` → `finalize_page_span`).
- **Sparse Line Anchors (Bidirectional)**: Stores byte offsets every `16` lines (`LINE_ANCHOR_STRIDE = 16`). `build_hit_location()` picks whichever is closer between the preceding anchor and immediately following sparse anchor — halving average and worst-case BWT extraction bytes with zero `.pvm` format change — and combines line/column counting with UTF-8 snippet extraction into a **single BWT pass** (with an 8 KiB guard against minified single-line bundles).
- **Safety Subdivision**: Only if an unstructured leaf exceeds 12 KiB without subheadings, child `paragraph_group` pages are added strictly on blank-line (`\n\n`) boundaries while keeping the parent section completely intact.

Every page receives a stable virtual address `{doc_path}#p{local_id}` covering exact `[byte_start, byte_end)` and 1-indexed `[line_start, line_end)`.

## 4. Parallel Multi-Core LSM Delta Store (`src/mmu/store.rs`)

- **Parallel Ingestion Pipeline (pure `std::thread::scope`, zero new crates)**:
  - Canonicalizes source & store paths once during `WalkBuilder` traversal and inspects `DirEntry::file_type()` to avoid redundant per-file OS syscalls.
  - Reads files, screens binary payloads, and computes SHA-256 hashes in parallel across up to 8 worker threads while preserving deterministic sorted path order.
  - Overlaps multi-threaded `parse_document()` concurrently with `FmIndex::build_from_docs_timed()`, and overlaps Kasai LCP repeated-block scanning concurrently with `BWT + sampled SA/ISA + Wavelet Tree` (optional `--no-dupes` skips LCP at ingest time).
  - **Sharded Parallel `SA-IS` (`--max-segment-mb`)**: When total pending raw bytes exceed the configured cap, documents are partitioned into contiguous deterministic shards whose `SA-IS` suffix arrays and `.pvm` files are built and written in parallel (up to **38.8 MiB/s** on 28 MiB `new-api`), updating `manifest.json` atomically once all shards succeed.
- Re-indexing appends new delta `.pvm` segment(s) containing only added/modified files; old versions or removed files (`--prune` / `pagevm remove`) are recorded as `(segment_id, doc_id)` tombstones in `manifest.json`.
- `VmStore::open()` loads and CRC32-verifies multi-segment stores in parallel.
- `compact()` (run by `pagevm sleep`) reconstructs every live document **in parallel directly from the existing compressed `.pvm` segments** (original source files do not even need to remain on disk), builds a single fresh `.pvm` segment, runs global LCP duplicate discovery, and atomically swaps the manifest.

## 5. Working-Memory Pager & MemR³ State Machine (`src/engine/pager.rs`)

Models the LLM context window as finite physical RAM:

- **Token Budget & LRU Eviction**: `page_in(addr, pin)` mounts intact structural pages into RAM; overflowing the budget automatically evicts the oldest unpinned page.
- **Verbatim FM-Index Quote Verification**: `record_evidence(claim, quote, doc_hint)` runs exact backward search over the FM-Index. Every citation receives an objective `verified_by_fm: bool` badge with canonical `(doc_path, page_addr, line)`.
- **Context GC**: `evict(addr, digest)` replaces raw page bytes with a compact `[MASKED ...]` stub while retaining IDs of all verified `EvidenceAtom`s within that page's line span (including child sections).
- **Evidence-Gap Loop**: Tracks `Open`, `Resolved`, and `Unanswerable` sub-questions (`InfoGap`) so multi-hop agents converge cleanly instead of accumulating bloated history.

## 6. RLM Runtime & Sleep-Time Consolidation (`src/engine/rlm.rs`, `sleep.rs`)

- **RLM Runtime**: Provides both a safe built-in expression evaluator (`pagevm eval`, no shell execution) and a zero-dependency Python `RecursiveWorkspace` for programmatic slicing and recursive `sub_query()` fan-outs with strict depth & token limits.
- **Sleep-Time Consolidation**: Idle-time `VACUUM` equivalent that compacts LSM segments, detects repeated blocks via Kasai LCP + Abouelhoda interval scanning, flags frontmatter `supersedes` / `deprecated` / title collisions, exports an Obsidian-compatible Living Wiki under `<store>/wiki/`, and optionally caches concise 1-sentence LLM summaries per page in `sleep_state.json`.
