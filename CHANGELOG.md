# Changelog

All notable changes to **PageVM** are documented here.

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
