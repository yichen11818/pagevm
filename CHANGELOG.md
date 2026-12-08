# Changelog

All notable changes to **PageVM** are documented here.

## [Unreleased]

### Performance
- **2048-bit Bidirectional SWAR `CompactBitVec`** (`PVM1` format v2): reduced superblock metadata overhead from 9.38% to 6.25%, elided superblocks completely for uniform bitvectors, and added bidirectional forward/backward `popcnt` scanning (`31 → 15` max word pops with zero extra memory) plus strict superblock table validation on load. Shrank `.pvm` size to **40.8%** of raw on `hello-algo` (`34.4%` FM-Index core) and **43.8%** on `new-api` (`38.4%` FM-Index core).
- **Parser speedups**: cached all structural regexes via `std::sync::OnceLock`, added literal pre-checks, switched `estimate_tokens()` to direct UTF-8 byte scanning, and eliminated quadratic provisional page token scans (`push_open_page`).
- **Single-pass `locate()` & `search_pages()`**: removed duplicate backward-search passes, combined line/col counting and UTF-8 snippet extraction into one BWT pass with `LINE_ANCHOR_STRIDE = 16` + 8 KiB minified-line guard, replaced per-document heap allocations with zero-alloc `contains_ascii_icase`, and tightened sub-token sampling caps. Cut `Store locate(10)` p50 by **24–37%** and p95 by **30–38%**.

### Added
- **Lossless `pagevm export <out_dir>`** CLI subcommand and Python `PageVM.export()` method to restore entire corpora byte-for-byte directly from compressed `.pvm` segments with path-traversal protection and SHA-256 verification.
- **New native structural parsers**: pretty-printed JSON top-level keys, SQL DDL (`CREATE TABLE / VIEW / INDEX / FUNCTION / PROCEDURE / TRIGGER`), and JS/TS arrow function declarations.
- **Smarter zero-vector search**: `CamelCase` / `PascalCase` identifier splitting, direct filename/path hit boosting, and parent-section multi-term aggregation when sibling subsections jointly cover a query.
- **Highlighting & Web UI polish**: CLI colored match highlighting for `--exact` and `--regex`, Web Inspector `<mark>` snippet highlights, stacked storage breakdown bar, and `/` search shortcut.
- **Detailed benchmark metrics**: `pagevm bench` now reports `FM-Index raw_locate(10)` (pure `SA` offsets) separately from enriched `Store locate(10)` (page + line + snippet).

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
