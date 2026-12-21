# Changelog

All notable changes to **PageVM** are documented here.

## [0.8.0] - 2026-12-21

### Added
- **Optional `--features tree-sitter` AST symbol & call-graph parser (closes #5, `src/mmu/ts_parser.rs`)**:
  - Opt-in Cargo feature (`cargo build --release --features tree-sitter`) powered by `tree-sitter 0.25` with bundled grammars for **Rust, Python, TypeScript/TSX, JavaScript, and Go**.
  - Extracts AST-accurate nested methods (`impl` / `trait` / `class`), multi-line signatures, Rust `macro_rules!` and leading `#[...]` attributes, Python `@decorator` definitions, TS/JS `export` arrow functions and class methods, and Go receiver methods.
  - Extracts denoised outgoing `import` and `call` `CrossRef` edges (capped cleanly per document), and enhances `VmStore::links()` (`vm_links`) to surface incoming cross-file `call` callers matching declared symbols.
  - Default `cargo build` stays **100% zero-C-toolchain** and fast; languages without a `tree-sitter` grammar (Markdown, SQL, JSON, YAML, TOML, HTML, C/C++, Java, etc.) fall back seamlessly to the built-in parser.
  - `pagevm doctor` now reports the active `parser_backend`.
- **Automated `crates.io` & `PyPI` publishing pipeline (closes #7, `.github/workflows/publish-packages.yml`)**:
  - Added dual-mode `publish-packages.yml` publishing the Rust crate (`crates.io` via `CARGO_REGISTRY_TOKEN` or OIDC `crates-io-auth-action`) and zero-dependency Python SDK (`PyPI` via OIDC Trusted Publishing) on `v*` tags and `workflow_dispatch`.
  - Updated `python/pyproject.toml`, `python/README.md`, `Cargo.toml` exclude patterns, and CI matrix (`--features tree-sitter` + wheel/sdist + crate tarball verification).

### Tests
- Added `test_mcp_all_17_tools_end_to_end_and_annotations` (17/17 MCP tools + all 4 boolean annotations verified end-to-end) and `test_tree_sitter_ast_symbols_nested_methods_decorators_and_call_graph` (**25 default tests / 26 with `--features tree-sitter`**).

## [0.7.0] - 2026-12-10

### Added
- **Lazy paginated `vm_tree` (`VmStore::live_docs_page`, `src/server/mcp.rs`)**:
  - `vm_tree` now defaults to `limit: 40` (max `200`) with `offset: 0` and emits `total_docs`, `returned_docs`, `truncated`, and `next_offset`, inflating **only** the `PVM1` v5 64-doc metadata block(s) covering the requested slice.
  - Prevents context-window overflows on large repositories (measured on a 318-file repo: `vm_tree` payload drops from `903 KB` to `100 KB` at default `limit: 40` / `max_depth: 2`, **`-88.9%`**; on `pagevm` itself, `222 KB → 47.5 KB`, **`-78.6%`**).
- **Scoped `path_filter` across MCP & CLI**:
  - Added optional `path_filter` to `vm_search_pages` and `vm_locate`, `VmStore::search_pages_filtered` / `locate_filtered`, and `--path <SUBSTR>` on `pagevm search` so users and agents can restrict searches to a subdirectory or file pattern (e.g. `src/` or `docs/`).
- **Smarter natural-query retrieval (`extract_query_terms`, `src/mmu/store.rs`)**:
  - Added conservative zero-dependency English inflection stem fallbacks (`-ies`, `-ing`, `-ed`, `-tion`, `-es`/`-s`) in low-weight `sub_terms` (zero latency cost on exact hits; surfaces `load`/`retry`/`truncate` when querying `"loading"`, `"retries"`, or `"truncation"`).
  - Split natural-language Chinese clauses on grammatical particles (`的/了/是/在/和/与/...`) and fixed the 3-char `"为什么"` stop-bigram guard so multi-clause Chinese questions avoid cross-particle noise.
- **Default junk-directory pruning (`store.rs`, `watcher.rs`)**:
  - Directory-level `WalkBuilder::filter_entry` skips `node_modules`, `target`, `.venv`, `venv`, `__pycache__`, `.next`, `.nuxt`, `.git`, and `.pagevm` by default even in non-git folders without `.gitignore` (still overridable with `--no-ignore`).
- **Official MCP Registry, GHCR OCI image, Homebrew tap & Claude Code plugin**:
  - Added root `server.json` (`io.github.yichen11818/pagevm`), OCI label in `Dockerfile`, and `.github/workflows/publish-mcp.yml` publishing `ghcr.io/yichen11818/pagevm` + GitHub OIDC submission to `registry.modelcontextprotocol.io`.
  - Added Claude Code plugin marketplace manifest (`.claude-plugin/marketplace.json`, `plugins/pagevm/`).
  - Published Homebrew tap formula (`brew install yichen11818/tap/pagevm`).
- **MCP Tool Quality & Token Efficiency (`src/server/mcp.rs`)**:
  - Switched MCP `tools/call` text payloads from pretty-printed to compact JSON (`~35–45%` fewer wasted whitespace tokens per tool call) and omitted null `summary` / empty `metadata` fields in `vm_tree`.
  - Expanded `vm_dupes` and `vm_next` tool descriptions and parameter guidance (all 17 tools annotated with `readOnlyHint`/`idempotentHint`/`destructiveHint`).

### Tests
- Added `test_v07_lazy_tree_pagination_path_filter_stems_cjk_and_default_dir_skip` (**24 total Rust tests**, zero new external Rust crates).

## [0.6.0] - 2026-12-09

### Added
- **Demand-paged `PMV2` lazy Page Table (`PVM1` v5, closes #4, `src/mmu/page_table.rs`, `src/mmu/store.rs`)**:
  - Splits `SegmentMeta` into independently raw-deflate-compressed **64-doc blocks** (`META_BLOCK_DOCS = 64`) preceded by a 76-byte `PMV2` summary header (`44 + 76 = 120`, 8-byte aligned!) and zero-copy 8-byte-aligned `doc_spans` (`(fm_start, byte_len)`) and `block_table` (`(rel_offset, byte_len)`) directories borrowed straight out of `MmapRegion` via `AlignedBuf<u64>`.
  - `Segment::open_mmap` performs **zero Page Table decompression at open time** (`0/N` blocks inflated). `stat()`, `doctor`, and `count()` (even with tombstones!) read summary counters and binary-search `doc_spans` with **zero block inflation**; `read_doc()`, `read_page()`, `locate()`, and `verify_quote()` lazily inflate only the specific 64-doc block(s) touched into lock-free `OnceLock<Vec<DocEntry>>` slots; full scans (`live_docs()`, `export_all()`) preload remaining uncached blocks in parallel via `std::thread::scope`.
  - Updated `search_pages()` filename boosting to scan already-resident `manifest.docs` keys so untouched Page Table blocks stay cold during unique-term searches.
  - Added `Segment::is_meta_lazy()`, `loaded_meta_blocks()`, `preload_all_docs()`, `materialize_meta()`, `write_pvm_v4()`, and `VmStore::is_meta_lazy()` / `loaded_meta_blocks()`.
  - **100% backward-compatible with legacy `PVM1` v3 and v4 stores** (`read_pvm` and `open_mmap` detect and open v3/v4 transparently; `pagevm doctor` flags legacy segments and suggests `pagevm sleep` to upgrade in-place).
- **Zero-dependency layout-preserving `.docx` extractor + optional `pdftotext` PDF bridge (closes #6, `src/mmu/docx.rs`)**:
  - Enabled explicitly via `pagevm index --extract-docs` (`IndexOptions::extract_docs = true`) so default raw-byte lossless indexing is unchanged.
  - Pure-Rust ZIP reader (store `0` + `flate2` DEFLATE `8`, CRC32 verified, 64 MiB uncompressed zip-bomb guard) + WordprocessingML XML → Markdown converter preserving `Title` / `Subtitle` / `Heading1..6` / `标题 1..6`, list items (`<w:numPr>`), GFM tables (`<w:tbl>` with `|` escaping), XML numeric/named entities (incl. Unicode/emoji), while skipping tracked deletions (`<w:del>` / `<w:delText>`).
  - Optional external `pdftotext -layout -enc UTF-8` bridge for `.pdf` files when `pdftotext` is installed on `PATH` (gracefully skips as binary otherwise).
  - Extracted artifacts are stored under `<file>.docx.md` / `<file>.pdf.txt` with SHA-256 of extracted UTF-8 bytes so native Markdown heading pages parse cleanly and `pagevm export` emits valid openable files with 100% SHA-256 verification.

### Performance
- **Full `VmStore::open_mmap()` cold open (`SA/64 ISA/128`, Ryzen 7 7800X3D)**:
  - `hello-algo` (`8.44 MiB`, `3,276` docs, `9,140` pages): `v0.4` full `mmap` `8.1–8.6 ms` → **`1.84 ms`** (**`4.5×`** faster than `v0.4` mmap, **`6.0×`** faster than heap `11.05 ms`; `+CRC32 --verify`: **`2.67 ms`** vs `8.7–9.2 ms`). Size delta: `+45.5 KiB` (`38.64% → 39.17%` of raw).
  - `new-api` (`28.05 MiB`, `2,802` docs, `23,824` pages): `v0.4` full `mmap` `19.4–20.0 ms` → **`2.76 ms`** (**`7.1×`** faster than `v0.4` mmap, **`10.0×`** faster than heap `27.61 ms`; `+CRC32 --verify`: **`5.47 ms`** vs `21.5–21.8 ms`). Size delta: **`+51.4 KiB` (`41.79% → 41.97%` of raw, +0.18%)**. *(~2.0 ms of `2.76 ms` is parsing `manifest.json`; `Segment::open_mmap` itself is `~0.77 ms`.)*
- **Single-shot CLI wall-clock p50 on 28.05 MiB `new-api`** (7 runs, incl. ~32 ms Windows process startup):
  - `stat`: `69.9 →` **`35.6 ms` (`-49.1%`)**
  - `count "channel"`: `68.8 →` **`37.0 ms` (`-46.2%`)**
  - `search "RelayFormat" --exact -n 5`: `70.3 →` **`42.6 ms` (`-39.4%`)**
  - `read README.md#p0` (4,426 tokens): `71.6 →` **`49.3 ms` (`-31.1%`)**
  - `search "channel rate limit" -n 5`: `72.6 →` **`65.7 ms` (`-9.5%`)** *(broad common terms sample across most 64-doc blocks)*.

### Tests
- Added 2 integration tests (**23 total Rust tests**): `test_pvm_v5_lazy_paged_meta_zero_inflate_on_open_and_single_block_read` and `test_docx_zero_dep_zip_heading_table_extraction_and_index` (incl. `PVM1` v3 & v4 backward-compat checks and zip-bomb cap verification). Zero new external Rust crates.

## [0.5.0] - 2026-12-09

### Added
- **One-command MCP client setup (`pagevm setup <client>`, `src/server/setup.rs`)**: safely merges (or removes via `--remove`) the `pagevm` MCP stdio server entry (`--mmap --watch <project> --budget 16384`) into **Claude Code** (`.mcp.json`), **Cursor** (`.cursor/mcp.json`), **VS Code** (`.vscode/mcp.json` using `"servers"` + `"type": "stdio"`), **Claude Desktop**, **Windsurf**, **Antigravity**, or prints a canonical snippet (`generic`). Preserves all unrelated keys and sibling servers, creates a `.bak` backup before modifying existing files, aborts instead of overwriting invalid/JSONC files, and supports `--dry-run`, `--json`, `--config <path>`, `--no-mmap`, and `--no-watch`.
- **Environment & store diagnostics (`pagevm doctor`)**: inspects binary path & version, active runtime SIMD popcount kernel (`avx2+popcnt` / `popcnt` / `neon` / `scalar`), `.pagevm` store health, per-segment `PVM1` header versions (`v3` vs `v4`), `mmap_zero_copy` open latency, optional `--verify` CRC32 check, MCP client config detection (without exposing sibling secrets), and actionable compaction/upgrade hints.
- **Reproducible Repository QA & Structural Integrity Evaluation Harness (`scripts/bench_rag_eval.py`)**: zero-dependency, zero-API-key Python harness benchmarking PageVM's persistent `pagevm --mmap mcp` JSON-RPC 2.0 server against fixed-size overlapping chunk RAG baselines (`SQLite FTS5 unicode61` 2048 B & `trigram` 2048 B / 512 B) over the exact same `.gitignore`-filtered files (Evidence Recall@5 across whole symbols / mid-word substrings / unsegmented CJK / fenced code-block sections, **severed `` ``` `` code-fence rate**, verbatim citation verification true/false-positive rate, MemR³ Context GC token telemetry, and disk footprint).
- **Glama MCP directory ownership descriptor (`glama.json`)** for listing & verifying ownership on `glama.ai`.

### Fixed
- **Code-fence-aware Markdown leaf subdivision (`src/mmu/parser.rs`)**: `subdivide_large_leaves()` previously split oversized (`> 12 KiB`) Markdown leaf sections on blank lines without tracking CommonMark `` ``` `` / `~~~` fenced code blocks. Added `update_md_fence()` so child `ParagraphGroup` pages never slice mid-code-fence (with a `48 KiB` hard cap for pathological unclosed fences). Cuts severed `` ``` `` fences in retrieved `hello-algo` hits from **`3/30 (10%)` to `0/30 (0%)`** (vs **`85%`** severed fences under 512-token fixed chunking!).
- **High-frequency `verify_quote(..., Some(doc_filter))` false negatives (`src/mmu/store.rs`)**: previously capped global `locate()` at `16` suffix-array rows before filtering by `doc_path`, so genuine quotes appearing in `> 16` files (e.g., shared imports/headers across a monorepo) could return `UNVERIFIED`. Now scans matching live doc(s) directly whenever `total > 16`, restoring `new-api` verbatim quote verification from **`28/30 (93%)` to `30/30 (100%)`** (`0/30` false positives on mutated quotes).

### Tests / CI
- Added 2 integration tests (**21 total Rust tests**): `test_mcp_setup_merge_backup_vscode_remove_and_doctor` and `test_markdown_subdivide_keeps_fences_intact_and_verify_quote_high_freq_doc_filter`.
- Added `pagevm --verify doctor` and `pagevm setup generic` checks to the cross-platform CI smoke test.
- Zero new external Rust dependencies (`.pvm` format remains **`PVM1` v4**, transparently compatible with v3 stores).

## [0.4.0] - 2026-12-08

### Added
- **Zero-dependency cross-platform `mmap` `.pvm` segment reader** (closes #1, `src/index/mmap.rs`):
  - Read-only OS virtual memory mapping (`CreateFileMappingW` / `MapViewOfFile` on Windows, `mmap(PROT_READ, MAP_PRIVATE)` on 64-bit Unix, safe `fs::read` fallback elsewhere) wrapped in `Arc<MmapRegion>` with RAII `Drop` and branchless `AlignedBuf<T>` (`(ptr, len, Backing)` — zero enum tag check on hot slice access, stable `Box<[T]>` pointer for owned buffers).
  - Global CLI flags `--mmap` (`PAGEVM_MMAP`) and `--verify` wired through `OpenOptions { mmap, verify_crc }` (`VmStore::open_mmap`, `open_with_options`, `open_or_create_with_options`).
  - Zero-metadata fast path `VmStore::count_fast` (`Segment::open_mmap_fm_only`) for `pagevm --mmap count` on tombstone-free stores — skips gzip-decoding `SegmentMeta` completely.
  - **`PVM1` v4 8-byte-aligned segment format**: aligns `FmIndex`, wavelet node headers (`left: u16, right: u16, pad: u32`), `CompactBitVec` superblocks/payloads, and `PackedInts` (`16 B` header) to 8-byte boundaries so little-endian hosts borrow slices straight out of the OS page cache with zero heap copy. Alignment padding adds only **`+717 B` (+0.02%)** on `hello-algo` and **`+751 B` (+0.006%)** on 28.05 MiB `new-api`.
  - **100% transparent backward compatibility with `PVM1` v3 stores** (`v0.2.0` / `v0.3.0`): `read_pvm` and `open_mmap` detect v3 automatically and fall back cleanly to unaligned little-endian copy — no re-index required.
  - `VmStore::compact()` explicitly releases old mapped segments before `fs::remove_file` so compaction works safely on Windows file-mapping semantics.
- **Runtime-detected SIMD / hardware popcount rank kernels** (closes #2, `src/index/bitvec.rs`, `src/index/wavelet.rs`, zero new crates):
  - `x86_64`: cached `AtomicU8` runtime detection selecting `avx2+popcnt` (256-bit `vpshufb` + `vpsadbw` Muła–Kurz–Lemire batched to `31 × 4` words to avoid `u8` overflow, kept `#[inline(never)]` so short BWT wavelet walks avoid `ymm` register spills and `vzeroupper` overhead, plus 4-way unrolled hardware `popcnt` for `< 12` words), `popcnt`, or scalar SWAR fallback.
  - `aarch64`: 128-bit NEON `vcntq_u8` + pairwise widening `vpaddlq_u8`/`vpaddlq_u16`/`vpaddlq_u32` (batched to `31 × 2` words).
  - Hoisted `#[target_feature]` dispatch in `HuffmanWaveletTree::rank` and `access_and_rank` to execute each entire root-to-leaf walk natively with zero per-level cross-ABI call overhead.
  - Exposed `active_popcount_kernel()`, `popcount_slice()`, `popcount_slice_scalar()`, and extended `pagevm bench` (text + `--json`) with `popcount_kernel`, `query_mode`, `mmap_zero_copy`, `mmap_load_ms`, `mmap_verify_load_ms`, and `mmap_fm_only_ms`.

### Performance
- **Cold open (`mmap`)**:
  - `hello-algo` (`8.44 MiB`, 1 seg `3.26 MiB`): heap `9.7–11.1 ms` → full `mmap` **`8.1–8.6 ms`** → **`fm-only mmap` `0.35–0.39 ms` (`~25–28×` faster)**.
  - `new-api` (`28.05 MiB`, 1 seg `11.72 MiB`): heap `26.5–34.8 ms` → full `mmap` **`19.4–20.0 ms`** → **`fm-only mmap` `0.62–0.67 ms` (`~40–50×` faster)** (`mmap+verify` `21.5–21.8 ms`). ~96% of full `open_mmap` latency is gzip-decoding the 966 KiB Page Table into 23,824 heap `PageEntry` structs.
  - Single-shot CLI `pagevm count "channel"` wall-clock p50 (9 runs, incl. ~30 ms Windows process spawn) on `new-api`: heap **`66.7 ms`** → `--mmap` **`37.0 ms` (`-44.5%`)** → `--mmap --verify` **`38.3 ms` (`-42.6%`)**.
- **SIMD query latency note**: While `popcount_slice` accelerates dense bitvector scans directly, uniform-word elision on real BWT corpora leaves only ~3–6 mixed `u64` payload words per superblock hop. As a result, single-threaded FM-Index traversal remains dominated by dependent random L3 cache-line latency rather than popcount ALU throughput (`hello-algo` `count()` p50 `3.2 → 3.0–3.1 µs`, `new-api` `5.5 → 5.6–6.2 µs`, `loc(10)` within `±5%` across runs).

### Security & Hardening
- `PackedInts` load validation (`validate_packed_header`) now enforces `width <= 32` **and** `num_words >= total_bits.div_ceil(64) + 1`, rejecting truncated word counts on corrupt `.pvm` files without out-of-bounds access.
- `CompactBitVec::from_mmap` preserves full load-time tag (`0b11` rejection), `payload_base` continuity, bounds, and `rank_base` monotonicity verification without faulting `payload` pages.
- Compile-time layout guard `size_of::<SuperBlock>() == 16 && align_of::<SuperBlock>() == 8`.

### Tests
- Added 4 integration tests (19 total Rust tests): SIMD popcount parity across batch boundaries (`0..=40`, `61..65`, `123..128`, `247..249`, `300`) and dense `rank1` vs `rank1_scalar`, `PackedInts` truncated-word rejection, zero-copy `PVM1` v4 + legacy v3 `mmap` compat / `--verify` / Windows delete-after-compact, and corrupt `0b11` tag rejection on `mmap`.
- Added `--mmap` and `--mmap --verify` checks to cross-platform CI smoke test (`ubuntu-latest`, `macos-latest`, `windows-latest`).

## [0.3.0] - 2026-12-08

### Added
- **Live `--watch <dir>` auto-reindexing for `pagevm mcp` and `pagevm serve`** (closes #3): zero-dependency polling watcher (`src/server/watcher.rs`) computing fast `(size, mtime)` fingerprints outside the store lock and appending lightweight delta `.pvm` segments (plus pruning deleted files) only on real changes. Auto-creates the `.pagevm` store when `--watch` is supplied so MCP servers can run against a fresh repo with zero prior `pagevm index` step. Configurable via `--watch-interval-ms` (default `2000`, min `250`). MCP watcher logs write strictly to `stderr`.
- **Honest per-session token-savings telemetry** (closes #3): tracks `touched_doc_tokens`, `unique_pages_mounted`, `doc_tokens_avoided` (per-document mounted pages clamped to full-doc tokens so nested parent+child mounts never inflate savings), and `tokens_reclaimed_by_gc` across `SessionSnapshot`, `vm_stat`, `vm_state`, `render_prompt_state()`, and the Web Inspector `RAM` cell.
- **One-line verified installers**: `scripts/install.sh` (macOS arm64/x86_64 & Linux x86_64, enforced LF via `.gitattributes`) and `scripts/install.ps1` (Windows x86_64) resolving the latest GitHub Release without API rate limits and verifying `SHA256SUMS.txt`.
- **Reproducible head-to-head benchmark script**: `scripts/bench_compare.py` comparing PageVM `.pvm` against SQLite FTS5 (`unicode61` & `trigram`) and `ripgrep` over identical `.gitignore`-filtered corpora (disk footprint, build speed, warm/CLI latency, whole-token / mid-word substring / unsegmented CJK recall).

### Performance
- **Bidirectional sparse `line_anchors` scanning** (`src/mmu/store.rs`, zero `.pvm` format change — remains `PVM1` v3): `build_hit_location()` picks whichever is closer between the preceding anchor and immediately following 16-line anchor, halving average and worst-case BWT extraction bytes for exact `(line, col)` resolution. Cuts `Store locate(10)` p50 by **14–18%** (`new-api` drops below 1 ms: **`988.4 µs`**; `hello-algo SA/32`: **`254.3 µs`**).
- **Single-extract `search_pages()`**: eliminated redundant secondary BWT line extraction per top hit and tightened single-term strided sample caps (`(limit * 6).clamp(28, 96)`, `ctx_bytes = 64`). Cuts `search_pages()` p50 / p95 on `hello-algo SA/32` to **`456.6 / 784.6 µs`** (-25% / -32%), `hello-algo SA/64` to **`507.1 / 875.7 µs`** (-37% / -34%), and `new-api SA/64` (28.05 MiB) to **`1,031.0 / 1,305.0 µs`** (-28% / -46%, **7.0× faster p95** than `PVM1` v2).

### Changed
- **Monochrome technical Web Inspector UI (`src/web/index.html`)**: removed blue-cyan glows, rounded card nesting, pill clutter, and marketing copy in favor of a flat `#0a0a0a` neutral dark palette, `1px` hairline dividers, single-row telemetry bar with compact `wt / sa / isa` breakdown, `tabular-nums` alignment, thin dark scrollbars, `Ctrl/Cmd+Enter` RLM execution, non-blocking header status bar (replacing `alert()`), and `data-a` attribute handlers.
- Added GitHub Issue/PR templates, terminal demo GIF, updated Web UI screenshot, and OpenGraph social preview card.
- `.pvm` format stays **`PVM1` v3** — 100% compatible with `v0.2.0` stores (no re-index required when upgrading from `v0.2.0`).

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
