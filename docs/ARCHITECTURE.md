# PageVM Architecture

PageVM models external knowledge like **operating system virtual memory** instead of a flat bag of chunked embeddings.

## 1. Compressed FM-Index Self-Index (`src/index/`)

Classic vector RAG pipelines keep three bloated artifacts on disk: raw text, inverted/BM25 postings, and 1536-dim floating-point embeddings with HNSW graph edges (commonly **10×–14×** larger than the source corpus).

PageVM replaces that entire stack with a single **lossless compressed self-index** inside each `.pvm` segment:

1. **Alphabet encoding**: Every raw byte `b ∈ [0, 255]` maps to `b + 1` (`1..=256`). Symbol `0` is the unique trailing global sentinel `$`. Symbol `257` (`DOC_SEP`) separates documents so `count()` and `locate()` **never produce false matches across document boundaries**, while supporting arbitrary UTF-8, CJK, emoji, and binary bytes without escaping.
2. **Linear-time SA-IS (`src/index/sais.rs`)**: Implements Nong–Zhang–Chan (2009) Suffix Array Induced Sorting in pure safe Rust (`O(n)` worst-case time) plus Kasai's `O(n)` LCP array algorithm (used during build/compaction to discover exact repeated passages without embeddings).
3. **Burrows-Wheeler Transform + Huffman-Shaped Wavelet Tree (`src/index/wavelet.rs`)**:
   - Frequent bytes sit near the root (zero-order entropy coding `H_0`).
   - BWT clusters characters sharing similar right-hand contexts, creating long runs of identical bits inside every wavelet node's bitvector.
4. **Uniform-Word-Elided `CompactBitVec` (`src/index/bitvec.rs`)**:
   - Groups bits into 1024-bit superblocks (`16 × u64` words) with a 12-byte header (`rank_base: u32`, `payload_base: u32`, `tags: u32` storing 16 × 2-bit tags).
   - Tag `00` = all-zero `u64` (**0 payload bytes**); tag `01` = all-one `u64` (**0 payload bytes**); tag `10` = mixed `u64` stored in `payload`.
   - `rank1(i)` and `access_and_rank1(i)` execute in constant time directly over compressed blocks with **zero decompression**.
5. **Bit-Packed Sampled SA & ISA (`src/index/packed.rs`)**:
   - Sampled `SA[i]` for `i % sa_rate == 0` (default `32`) maps any suffix-array row back to its corpus offset via LF-mapping without an extra `is_sampled` bitmap.
   - Sampled `ISA[p]` for `p % isa_rate == 0` (default `64`) allows **100% lossless byte-exact reconstruction** of any range `[start, end)` directly backward through the BWT — no duplicate raw text is ever stored on disk.
6. **Branch-and-Bound Case-Insensitive Search & Wavelet Range Frequencies**:
   - ASCII letters branch over lower/upper case variants in backward search (pruning empty intervals immediately, with suffix-anchor fallback for pathological caps).
   - `range_frequencies(lo, hi)` answers exact preceding-byte distributions in `O(k log σ)`.

## 2. Binary `.pvm` Segment Format (`src/mmu/page_table.rs`)

```text
+--------+---------+-------+------------+-----------+----------+--------+--------------------+------------------+--------+
| "PVM1" | version | flags | segment_id | raw_bytes | meta_len | fm_len | gzip(SegmentMeta)  | FmIndex binary   | CRC32  |
|  4 B   |   4 B   |  4 B  |    8 B     |    8 B    |   8 B    |  8 B   |    meta_len B      |    fm_len B      |  4 B   |
+--------+---------+-------+------------+-----------+----------+--------+--------------------+------------------+--------+
```

Every `VmStore::open()` verifies the trailing CRC32 checksum across the entire payload before exposing data.

## 3. Zero-Chunk Structural Page Table (`src/mmu/parser.rs`)

Rather than slicing every 512 tokens with arbitrary overlap, PageVM parses each document's **native logical tree** in milliseconds with **zero LLM calls**:

- **Markdown**: YAML frontmatter (`title`, `version`, `date`, `author`, `status`, `supersedes`, `tags`), code-fence-aware ATX heading tree (`H1..H6`), preamble, `[md](links)`, and `[[wikilinks]]`.
- **Source Code**: Rust, Python, TypeScript/JavaScript, Go, Java/Kotlin, C/C++, C# — functions, structs, classes, traits, impls, enums, interfaces, modules, and import/use edges.
- **Configs & Markup**: TOML/INI sections, YAML top-level keys, HTML headings & links.
- **Safety Subdivision**: Only if an unstructured leaf exceeds 12 KiB without subheadings, child `paragraph_group` pages are added strictly on blank-line (`\n\n`) boundaries while keeping the parent section completely intact.

Every page receives a stable virtual address `{doc_path}#p{local_id}` covering exact `[byte_start, byte_end)` and 1-indexed `[line_start, line_end)`.

## 4. LSM Delta Store (`src/mmu/store.rs`)

- Re-indexing hashes files with SHA-256 and appends a **new delta `.pvm` segment** containing only added/modified files.
- Old versions or removed files (`--prune` / `pagevm remove`) are recorded as `(segment_id, doc_id)` tombstones in `manifest.json`.
- `compact()` (run by `pagevm sleep`) reconstructs every live document **directly from the existing compressed `.pvm` segments** (original source files do not even need to remain on disk), builds a single fresh `.pvm` segment, runs global LCP duplicate discovery, and atomically swaps the manifest.

## 5. Working-Memory Pager & MemR³ State Machine (`src/engine/pager.rs`)

Models the LLM context window as finite physical RAM:

- **Token Budget & LRU Eviction**: `page_in(addr, pin)` mounts intact structural pages into RAM; overflowing the budget automatically evicts the oldest unpinned page.
- **Verbatim FM-Index Quote Verification**: `record_evidence(claim, quote, doc_hint)` runs exact backward search over the FM-Index. Every citation receives an objective `verified_by_fm: bool` badge with canonical `(doc_path, page_addr, line)`.
- **Context GC**: `evict(addr, digest)` replaces raw page bytes with a compact `[MASKED ...]` stub while retaining IDs of all verified `EvidenceAtom`s within that page's line span (including child sections).
- **Evidence-Gap Loop**: Tracks `Open`, `Resolved`, and `Unanswerable` sub-questions (`InfoGap`) so multi-hop agents converge cleanly instead of accumulating bloated history.

## 6. RLM Runtime & Sleep-Time Consolidation (`src/engine/rlm.rs`, `sleep.rs`)

- **RLM Runtime**: Provides both a safe built-in expression evaluator (`pagevm eval`, no shell execution) and a zero-dependency Python `RecursiveWorkspace` for programmatic slicing and recursive `sub_query()` fan-outs with strict depth & token limits.
- **Sleep-Time Consolidation**: Idle-time `VACUUM` equivalent that compacts LSM segments, detects repeated blocks via Kasai LCP + Abouelhoda interval scanning, flags frontmatter `supersedes` / `deprecated` / title collisions, exports an Obsidian-compatible Living Wiki under `<store>/wiki/`, and optionally caches concise 1-sentence LLM summaries per page in `sleep_state.json`.
