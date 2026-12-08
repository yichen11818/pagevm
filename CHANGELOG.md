# Changelog

All notable changes to **PageVM** are documented here.

## [0.2.0] - 2026-12-08

### Performance
- **Compact Binary Varint Page Table (`PVM1` format v3)**: replaced `gzip(serde_json)` metadata serialization with a hand-rolled LEB128 varint + zigzag-delta binary codec (`src/mmu/page_table.rs`): 1-byte `PageKind` & common language codes, raw 32-byte SHA-256 digests, 1-byte `DocMetadata` bitmask, delta-varint `line_anchors` and `repeated_blocks.offsets`, elided redundant `page.addr` / `page.children` / `CrossRef.source_doc` fields (rebuilt deterministically on load), `flate2::Compression::new(4)`, and streaming CRC32 hashing without duplicating the combined segment body. Shrinks Page Table bytes by **34–37%** (`hello-algo`: `555.3 → 366.6 KiB`; `new-api`: `1.50 MiB → 966.3 KiB`), pulls total `.pvm` size down to **38.6% of raw** on `hello-algo` (`SA/64`) and **41.8%** on `new-api` (`SA/64`), and speeds up single-segment cold load by **2.4×–2.8×** (`66.3 → 26.8 ms` on 28 MiB `new-api`).
- **Zero-dependency Multi-Core Build Pipeline (`std::thread::scope`)**:
  - Top-down recursive 2-way partitioning in `HuffmanWaveletTree::build` (sequential L1-friendly writes, no child buffer allocation for leaves, fork-join parallelism on upper subtrees).
  - Overlapped `Kasai LCP` repeated-block scanning concurrently with `BWT + sampled SA/ISA + Wavelet Tree`.
  - Overlapped multi-threaded `parse_document` concurrently with FM-Index construction.
  - Parallel file `read` + binary check + SHA-256 hashing across up to 8 workers, plus single-canonicalize store exclusion and `DirEntry::file_type()` in `WalkBuilder` (eliminating per-file `fs::canonicalize` syscalls).
  - Parallel multi-segment cold loading in `VmStore::open` (**7.9×** faster on 8-shard `new-api`: `66.3 → 8.4 ms`) and parallel BWT doc extraction during `compact()`.
  - Speeds up single-segment ingestion by **3.5×** on `hello-algo` (`3.71 → 1.05 s`) and **1.86×** on 28 MiB `new-api` (`6.45 → 3.47 s`); with `--max-segment-mb 4`, 28 MiB `new-api` builds in **0.89 s (31.55 MiB/s, 7.25× faster)** or **0.72 s (38.80 MiB/s, 8.92× faster)** with `--no-dupes`.
- **Strided SA Sampling & Adaptive Sub-Token Expansion in `search_pages()`**: added `FmIndex::locate_strided` and `locate_case_insensitive_strided` to evenly sample large suffix-array intervals (with balanced per-segment quota across sharded stores), evaluated primary query terms (`weight >= 0.7`) first and expanded split `snake_case`/`CamelCase` sub-tokens only when primary terms miss or hit `< limit * 2` pages, and used unchecked `c_table` indexing inside `lf_step` (backed by load-time leaf symbol validation). Cuts `new-api` `search_pages()` latency from **`3.71 / 9.16 ms`** down to **`1.44 / 2.40 ms`** (`-61%` p50, `-74%` p95) and `hello-algo` p95 by **43–56%**.
- **2048-bit Bidirectional SWAR `CompactBitVec`** (`PVM1` v2 → v3): reduced superblock metadata overhead from 9.38% to 6.25%, elided superblocks completely for uniform bitvectors, and added bidirectional forward/backward `popcnt` scanning (`31 → 15` max word pops with zero extra memory) plus strict superblock table validation on load.
- **Parser & Single-Pass `locate()` Speedups**: cached all structural regexes via `std::sync::OnceLock`, added literal pre-checks, switched `estimate_tokens()` to direct UTF-8 byte scanning, eliminated quadratic provisional page token scans (`push_open_page`), combined line/col counting and UTF-8 snippet extraction into one BWT pass (`LINE_ANCHOR_STRIDE = 16` + 8 KiB minified-line guard), and replaced per-document heap allocations with zero-alloc `contains_ascii_icase`.

### Added
- **Parallel sharded ingestion & fast ingest flags**: `--max-segment-mb <N>` (auto-shards documents into deterministic byte-bounded `.pvm` segments built in parallel; merge back to 1 segment anytime via `pagevm sleep`) and `--no-dupes` on `pagevm index`, `pagevm bench`, and Python `PageVM.index(max_segment_mb=..., no_dupes=...)`.
- **Built-in build phase profiler**: `BuildPhaseTimings` (`walk`, `read+sha256`, `sa-is`, `bwt`, `wt`, `lcp`, `parse`, `write`) recorded in `IndexReport` and printed in `pagevm bench` (human + `--json`), alongside `FM-Index raw_locate(10)` vs enriched `Store locate(10)`.
- **Lossless `pagevm export <out_dir>`** CLI subcommand and Python `PageVM.export()` method to restore entire corpora byte-for-byte directly from compressed `.pvm` segments with path-traversal protection and SHA-256 verification.
- **New native structural parsers**: pretty-printed JSON top-level keys, SQL DDL (`CREATE TABLE / VIEW / INDEX / FUNCTION / PROCEDURE / TRIGGER`), and JS/TS arrow function declarations.
- **Smarter zero-vector search**: `CamelCase` / `PascalCase` identifier splitting, direct filename/path hit boosting, and parent-section multi-term aggregation when sibling subsections jointly cover a query.
- **Highlighting & Web UI polish**: CLI colored match highlighting for `--exact` and `--regex`, Web Inspector `<mark>` snippet highlights, stacked storage breakdown bar, and `/` search shortcut.

### Changed / CI
- Upgraded GitHub Actions workflows to Node 24 compatible releases (`actions/checkout@v7`, `actions/upload-artifact@v7`, `actions/download-artifact@v8`, `softprops/action-gh-release@v3`) and added `pagevm export` verification to the cross-platform CI smoke test.
- Zero new external Rust dependencies added (stripped release binary remains `~6.36 MiB`).
- Note: `.pvm` format upgraded from v1 → v3 (`PVM1` magic header validates exact version; re-index existing v0.1.0 stores with `pagevm index`).

## [0.1.0] - 2026-12-08

### Added
- **Compressed FM-Index self-index** (`src/index/`): linear-time SA-IS suffix array, Kasai LCP array, Huffman-shaped Wavelet Tree over `u16` byte + `DOC_SEP` + sentinel alphabet, uniform-word-elided `CompactBitVec` (`O(1)` superblock rank/access), bit-packed sampled SA/ISA for 100% lossless byte reconstruction without storing raw text copies.
- **Zero-chunk native structural Page Table** (`src/mmu/parser.rs`): Markdown (frontmatter, code-fence-aware ATX heading tree, links & wikilinks), Rust, Python, TypeScript/JavaScript, Go, Java, C/C++, C#, TOML/INI, YAML, and HTML, with paragraph-boundary subdivision only for oversized unstructured leaves.
- **LSM multi-segment `.pvm` store** (`src/mmu/store.rs`): SHA-256 incremental indexing, `.gitignore`-aware walker, tombstones, CRC32 checksum verification, zero-source compaction straight from compressed segments, structural BM25+coverage+proximity page search, anchored regex search, exact quote verification, backlink graph, infini-gram continuation frequencies, and LCP repeated-block discovery.
- **MemR³ Working-Memory Pager & Evidence-Gap State Machine** (`src/engine/pager.rs`, `agent.rs`): token-budget RAM with pin/LRU auto-eviction, Context GC masked stubs retaining nested child evidence IDs, verbatim FM-Index quote verification, autonomous OpenAI-compatible closed-loop controller with RLM `sub_query` fan-out, and deterministic `--no-llm` evidence pack mode.
- **Sandboxed RLM query console** (`src/engine/rlm.rs`): multi-step programmable inspection via `pagevm eval`.
- **Sleep-time consolidation** (`src/engine/sleep.rs`): LSM compaction, cross-document LCP duplicate discovery, frontmatter version-override/deprecation/collision checks, Obsidian-compatible Living Wiki export, and optional offline LLM page summaries.
- **Native MCP stdio server** (`src/server/mcp.rs`): 17 JSON-RPC 2.0 virtual memory tools ready for Claude Code, Claude Desktop, Cursor, Windsurf, Cline, and Antigravity.
- **Embedded HTTP REST API & Web Inspector UI** (`src/server/http.rs`, `src/web/index.html`): zero-dependency single-binary dark-mode workstation.
- **Zero-dependency Python SDK & `RecursiveWorkspace`** (`python/pagevm/`).
- **Reproducible built-in benchmark** (`pagevm bench`).
