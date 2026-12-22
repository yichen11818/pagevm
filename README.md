<div align="center">

# PageVM

**Virtual Memory for LLMs — Zero-Chunk, Zero-Vector Knowledge Engine**

*Mount intact structural pages from codebases, docs, and specs — straight from a compressed FM-Index smaller than your raw text.*
*Built for verifiable agent memory (zero chunks, zero vectors); pair with embeddings when you need fuzzy paraphrase recall.*

[![CI](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml/badge.svg)](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yichen11818/pagevm?color=34d399)](https://github.com/yichen11818/pagevm/releases/latest)
[![crates.io](https://img.shields.io/crates/v/pagevm?color=f97316)](https://crates.io/crates/pagevm)
[![PyPI](https://img.shields.io/pypi/v/pagevm?color=3b82f6)](https://pypi.org/project/pagevm/)
[![License: MIT](https://img.shields.io/badge/License-MIT-34d399.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-Single%20Binary%20(~7.5%20MiB)-38bdf8.svg)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-17%20Native%20Tools-fbbf24.svg)](#drop-in-mcp-server)
[![Glama MCP](https://glama.ai/mcp/servers/@yichen11818/pagevm/badges/score.svg)](https://glama.ai/mcp/servers/@yichen11818/pagevm)
[![M8ven Score](https://m8ven.ai/badge/mcp/yichen11818-pagevm-v44w4a?v=91278d7a93e54ad1cd9a9690ab6910b2)](https://m8ven.ai/mcp/yichen11818-pagevm-v44w4a?s=readme)
[![Indexed on TensorBlock MCP Index](https://mcp-index.tensorblock.co/v1/servers/github-yichen11818-pagevm-a9dff878/badge.svg)](https://www.tensorblock.co/mcp/servers/github-yichen11818-pagevm-a9dff878)

<a href="https://origintech.live/products/pagevm" target="_blank"><img src="https://origintech.live/badge.svg" alt="PageVM — featured on Origin Tech" width="200" height="44"></a>

**English** | [简体中文](README_CN.md) | [Website](https://yichen11818.github.io/pagevm/)

<br/>

<img src="docs/assets/demo.gif" alt="PageVM real terminal demo: index 3,276 docs to 38.6%, delete originals, search in microseconds, verify quote, restore 100% losslessly" width="100%" />

<sub>Real <code>pagevm v0.2.0</code> output on <code>hello-algo</code> (3,276 files, 8.44 MiB): compressed to <b>3.26 MiB (38.6%)</b>, originals deleted, searched across English &amp; unsegmented CJK in microseconds, and restored byte-for-byte with <b>3,276/3,276 SHA-256</b> verification.</sub>

</div>

**One-line install** (prebuilt single binary — no Rust toolchain required, SHA-256 verified):

```bash
# Homebrew (macOS Apple Silicon / Intel & Linux x86_64)
brew install yichen11818/tap/pagevm

# Cargo (crates.io — add `--features tree-sitter` for optional AST & call-graph parsing)
cargo install pagevm

# Python SDK (PyPI — zero external dependencies)
pip install pagevm

# macOS / Linux shell installer
curl -fsSL https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.sh | sh
```

```powershell
# Windows (x86_64 PowerShell)
irm https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.ps1 | iex
```

```bash
# Official OCI / Docker image (non-root stdio MCP server)
docker run -i --rm -v "$PWD:/data:ro" -v pagevm-store:/store ghcr.io/yichen11818/pagevm
```

---

## Why PageVM?

Traditional RAG tries to bolt external memory onto LLMs using three destructive compromises:

1. **Arbitrary chunking destroys logic** — slicing documents every 512 tokens severs headings, tables, cross-references, and code scopes, then tries to glue them back with overlap hacks.
2. **Dense embeddings are lossy & blind** — compressing code identifiers, error codes (`ERR_REFRESH_REUSE_4019`), exact dates, negations, and numbers into a fixed float vector loses exactness while inflating disk usage **10×–30×**.
3. **One-shot open-loop retrieval accumulates noise** — retrieved chunks pile up inside the prompt without tracking what is already proven, what is still missing, or whether a cited quote actually exists.

**PageVM treats external knowledge like an OS Virtual Memory subsystem:**

- **Compressed Self-Index (`Disk Swap`)**: Pure-Rust linear-time `SA-IS` + Burrows-Wheeler Transform + parallel top-down Huffman Wavelet Tree with 2048-bit bidirectional SIMD (`AVX2`/`POPCNT`/`NEON`) & SWAR popcount superblocks + bit-packed sampled `SA`/`ISA` + demand-paged 64-doc deflate Page Table (`PVM1` v5, 8-byte-aligned for zero-copy `--mmap` in **`1.8–2.8 ms`**, backward-compatible with v3/v4). **No raw text copy is stored on disk** — `.pvm` files shrink to **39.2–45.7% of raw size** (`38.6%` in v3/v4, `34.4–41.4%` FM-Index core) while reconstructing every byte **100% losslessly** (`pagevm export`) and answering exact substring counts in **`O(|pattern|)` microseconds**.
- **Native Structural Page Table (`MMU`)**: Parses Markdown heading trees (with YAML frontmatter & code-fence safety), source code symbols (Rust, Python, TS/JS incl. arrow functions, Go, Java, C/C++, C#), JSON, SQL DDL, TOML/YAML/HTML, and cross-document backlinks in milliseconds — **zero LLM API calls to ingest**. Need deeper AST nesting & call-graph edges? Opt in with `cargo build --release --features tree-sitter` (default build stays 100% zero-C-toolchain).
- **Working-Memory Pager & Context GC (`RAM`)**: Mount intact pages (`doc.md#p4`) under a strict token budget with `pin` and automatic LRU eviction. Implements the **MemR³ Evidence-Gap State Machine** (`retrieve → page_in → record_evidence → evict → answer`), masking digested pages into 1-line stubs while retaining verified evidence IDs.
- **Verbatim Citation Proofs**: Every recorded quote is checked directly against the compressed FM-Index — fabricated citations are immediately flagged `UNVERIFIED`.
- **Programmable RLM Runtime**: Run safe multi-step query scripts (`pagevm eval`) or recursive `sub_query()` fan-outs in Python / autonomous `pagevm ask`.
- **Sleep-Time Consolidation (`VACUUM`)**: Offline maintenance compacts LSM delta segments straight from compressed BWT (even if source files were deleted), finds **exact repeated blocks across docs via Kasai LCP (zero embeddings)**, flags frontmatter `supersedes` / `deprecated` / title collisions, exports an **Obsidian-compatible Living Wiki**, and optionally caches 1-sentence LLM page summaries.

<p align="center">
  <img src="docs/assets/architecture.svg" alt="PageVM Architecture" width="100%" />
</p>

---

## Measured Benchmarks

All numbers below were measured directly with `pagevm bench` (`v0.3.0` Rust release binary `6.64 MiB`, `PVM1` v3, `std::thread::scope` parallel ingestion, single-threaded queries, zero LLM calls, zero embedding models) on real open-source repositories (Windows 11, AMD Ryzen 7 7800X3D):

| Real-World Corpus | Docs | Pages | Raw Size | `.pvm` Total (incl. Page Table) | FM-Index Core | Build Time | Cold Load | Lossless SHA-256 | `count()` p50 | `search_pages()` p50 | Linear Scan p50 | **Speedup** |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | ---: | ---: | ---: | ---: |
| `pagevm` (self, `SA/32`) | 54 | 557 | 582.6 KiB | **358.7 KiB (61.6%)** | 334.2 KiB (57.4%) | **46 ms** (12.5 MiB/s) | 1.4 ms | 54 / 54 | **2.2 µs** | **277.6 µs** | 181.7 µs | **82.6×** |
| `hello-algo` (`SA/32`, default) | 3,276 | 9,140 | 8.44 MiB | **3.86 MiB (45.7%)** | 3.50 MiB (41.4%) | **1.09 s** (7.74 MiB/s) | 10.4 ms | 3,276 / 3,276 | **3.3 µs** | **456.6 µs** | 2,481.5 µs | **752.0×** |
| `hello-algo` (`SA/64`, `ISA/128`) | 3,276 | 9,140 | 8.44 MiB | **3.26 MiB (38.6%)** | **2.90 MiB (34.4%)** | **1.14 s** (7.39 MiB/s) | 12.1 ms | 3,276 / 3,276 | **3.4 µs** | **507.1 µs** | 2,471.4 µs | **726.9×** |
| `new-api` (`SA/64`, 1 seg) | 2,802 | 23,824 | 28.05 MiB | **11.72 MiB (41.8%)** | **10.78 MiB (38.4%)** | **3.67 s** (7.65 MiB/s) | 27.9 ms | **2,802 / 2,802** | **5.2 µs** | **1,031.0 µs** | 10,440.7 µs | **2,007.8×** |
| `new-api` (`SA/64`, 8 seg*) | 2,802 | 23,824 | 28.05 MiB | **12.20 MiB (43.5%)** | 11.26 MiB (40.1%) | **0.81 s (34.5 MiB/s)** | **9.0 ms** | **2,802 / 2,802** | 47.9 µs | 1,454.0 µs | 10,586.8 µs | 221.0× |

> *\*With `--max-segment-mb 4`, `SA-IS` shards across CPU cores (**0.89 s / 31.6 MiB/s**, or **0.72 s / 38.8 MiB/s** with `--no-dupes`) and cold-loads in **8.4 ms**; run `pagevm sleep` offline anytime to compact back to 1 segment for single-digit microsecond `count()`.*
> Across a **57×** jump in corpus size (`502 KiB → 28.05 MiB`), full linear scan latency grew **69×** (`150 µs → 10,302 µs`), while single-segment FM-Index `count()` stayed in **single-digit microseconds (`2.0 µs → 5.9 µs`)**. Reproduce on any folder with `pagevm bench <path>`.

### Head-to-Head vs SQLite FTS5 & `ripgrep` (Same Exact Files)

Reproducible via `python scripts/bench_compare.py <dir>` (`20` whole identifiers + `20` interior substrings + `20` unsegmented 3-char CJK phrases; SQLite `3.50.4`, PageVM `SA/64 ISA/128`):

| Corpus | Self-Contained Engine | Total Disk | `% Raw` | Build | Warm In-RAM `p50` | Whole | Mid-Word | CJK |
| :--- | :--- | ---: | ---: | ---: | ---: | :---: | :---: | :---: |
| `hello-algo` (`8.44 MiB`) | **PageVM `.pvm` (1 seg)** | **3.26 MiB** | **38.6%** | 1.20 s *(0.52 s sharded)* | **3.4 µs** | **20/20** | **20/20** | **20/20** |
| `hello-algo` (`8.44 MiB`) | SQLite FTS5 (`unicode61`) | 16.15 MiB | 191.3% (5.0×) | **0.19 s** | 171.8 µs | 18/20 | 0/20 | 1/20 |
| `hello-algo` (`8.44 MiB`) | SQLite FTS5 (`trigram`) | 35.14 MiB | 416.3% (**10.8×**) | 1.14 s | 240.1 µs (**70×**) | 20/20 | 20/20 | 20/20 |
| `hello-algo` (`8.44 MiB`) | `ripgrep` (`rg -F -c`) | 8.44 MiB | 100.0% (2.6×) | **0 s** | *168.5 ms CLI* | exact | exact | exact |
| `new-api` (`28.05 MiB`) | **PageVM `.pvm` (1 seg)** | **11.72 MiB** | **41.8%** | 3.44 s *(0.85 s sharded)* | **5.5 µs** | **20/20** | **20/20** | **20/20** |
| `new-api` (`28.05 MiB`) | SQLite FTS5 (`unicode61`) | 42.75 MiB | 152.4% (3.6×) | **0.61 s** | 206.8 µs | 7/20 | 0/20 | 1/20 |
| `new-api` (`28.05 MiB`) | SQLite FTS5 (`trigram`) | 98.25 MiB | 350.2% (**8.4×**) | 4.00 s | 675.7 µs (**123×**) | 20/20 | 20/20 | 20/20 |
| `new-api` (`28.05 MiB`) | `ripgrep` (`rg -F -c`) | 28.05 MiB | 100.0% (2.4×) | **0 s** | *180.8 ms CLI* | exact | exact | exact |

<sub>See <a href="docs/BENCHMARKS.md">docs/BENCHMARKS.md</a> for <code>v0.4.0</code> zero-copy <code>--mmap</code> (<code>0.35–0.67 ms</code> FM-only open, <code>-44.5%</code> single-shot CLI <code>count</code>), SIMD popcount findings, full per-phase build profiler numbers, <code>unicode61</code> tokenization caveats, and where <code>ripgrep</code> / FTS5 win.</sub>

### Structural Integrity & Citation Proof vs Fixed-Chunk RAG

Reproducible via `python scripts/bench_rag_eval.py <dir> --queries 30` (zero API keys; drives PageVM over its real `pagevm --mmap mcp` stdio server against overlapping chunked SQLite FTS5 baselines on the exact same `.gitignore`-filtered files):

| Corpus | Engine / Chunking | Disk (`% Raw`) | Symbol / Mid / CJK@5 | **Full Block Intact** | **Severed `` ``` `` Fence** | Broken-Fence Chunks in DB |
| :--- | :--- | ---: | :---: | :---: | :---: | ---: |
| `hello-algo` (`8.44 MiB`) | **PageVM intact pages (`.pvm` v4)** | **3.26 MiB (38.6%)** | **100% / 100% / 100%** | **26/30 (87%)** | **0/30 (0%)** | **0 (zero-chunk)** |
| `hello-algo` (`8.44 MiB`) | FTS5 `unicode61` (`512-tok`, 256B ovlp) | 20.46 MiB (242.4%) | 97% / 7% / 23% | 20/27 (74%) | 23/27 (**85%**) | 205 / 5,482 |
| `hello-algo` (`8.44 MiB`) | FTS5 `trigram` (`512-tok`, 256B ovlp) | 43.39 MiB (514.0%) | 100% / 100% / 100% | 18/26 (69%) | 22/26 (**85%**) | 205 / 5,482 |
| `hello-algo` (`8.44 MiB`) | FTS5 `trigram` (`128-tok`, 64B ovlp) | 46.30 MiB (548.5%) | 100% / 100% / 100% | 2/19 (11%) | 7/19 (37%) | 397 / 18,144 |
| `new-api` (`28.05 MiB`) | **PageVM intact pages (`.pvm` v4)** | **11.72 MiB (41.8%)** | **100% / 100% / 100%** | **6/6 (100%)** | **0/6 (0%)** | **0 (zero-chunk)** |
| `new-api` (`28.05 MiB`) | FTS5 `trigram` (`512-tok`, 256B ovlp) | 158.30 MiB (**564.2%**) | 100% / 100% / 100% | 5/7 (71%) | 1/7 (14%) | 31 / 16,897 |

<sub>Verbatim quote verification (<code>vm_verify_quote</code>): <b>30/30 (100%)</b> real quotes verified and <b>0/30 (0%)</b> false positives on mutated quotes across both repos. MemR³ session GC avoided <b>80,545</b> / <b>54,000</b> full-doc tokens while reclaiming <b>30,969</b> / <b>8,683</b> tokens on eviction. Trade-off: intact pages average larger per-hit mounts (<code>1,480–2,085</code> tokens vs <code>155–672</code> for fixed chunks). Full details in <a href="docs/BENCHMARKS.md">docs/BENCHMARKS.md</a>.</sub>

---

## How PageVM Compares

| Capability | Naive Vector RAG | GraphRAG | PageIndex | Raw RLM Scaffolds | **PageVM** |
| :--- | :---: | :---: | :---: | :---: | :---: |
| Zero destructive chunking | No | No | Yes | Partial | **Yes** |
| Zero embedding model / vector DB | No | No | Yes | Yes | **Yes** |
| Zero LLM calls at ingest | Yes | No (expensive) | No (per-doc LLM) | Yes | **Yes** |
| Index smaller than raw text | No (~10–30× larger) | No | No | No index | **Yes (~39–46%)** |
| `O(\|pattern\|)` exact symbol / CJK search | No | No | No | No (`O(N)` scan) | **Yes** |
| Incremental LSM updates + CRC32 | Varies | Hard | Re-index doc | N/A | **Yes** |
| Working-memory RAM budget & Context GC | No | No | No | Partial | **Yes (MemR³)** |
| Verbatim quote hallucination check | No | No | No | Manual | **Yes (FM-Index)** |
| Offline duplicate & version-override scan | No | Partial | No | No | **Yes (LCP + Meta)** |
| Built-in MCP Server + Web Inspector | Varies | No | External | No | **Yes (1 binary)** |

### When to Use PageVM (and When Not To)

- **Best fit (where PageVM beats both `ripgrep` and Vector RAG)**:
  - **Structured docs, codebases, RFCs, legal/compliance specs & manuals (`~1 MiB – 2 GiB/seg`)** where code blocks, tables, and section context must never be severed.
  - **MCP / Coding / Research Agents** needing token-budgeted page mounting (`vm_page_in` / `vm_evict`), microsecond exact symbol/error-code/unsegmented CJK lookup, and verbatim anti-hallucination citation proofs (`vm_verify_quote`).
  - **Offline / edge / container knowledge packs**: ship a self-contained `.pvm` store smaller than raw text (`~39–46%`, including extracted `.docx`/`.pdf`) with zero vector DB, zero embedding model, and zero external services.
- **Not a drop-in replacement for**:
  - **Single-shot colloquial / paraphrase / implicit-subtext recall** (e.g. player/NPC dialogue memory, support FAQs where user intent shares no keywords with stored text): keep dense embeddings (e.g. ONNX/vector search) — or pair both in **Hybrid (RRF)** mode so embeddings handle fuzzy intent while PageVM handles exact lore/rules and verbatim verification.
  - **Tiny, unstructured, high-write-churn snippets** (e.g. per-turn chat logs or `< 50 KiB` notes): no document hierarchy to mount, and frequent single-record writes fit SQLite or an in-memory store better than LSM FM-Index segments.
  - **Ad-hoc one-shot search over small live local directories**: `ripgrep` requires zero index build step and reads live files directly.
  - **Distributed multi-TB clusters or multimodal (image/audio) search**: use dedicated distributed search / vector databases.

---

## Research Foundations

PageVM synthesizes four recent papers into one cohesive, model-agnostic systems engine ([details in docs/PAPERS.md](docs/PAPERS.md)):

- **Infini-gram mini** ([arXiv:2506.12229](https://arxiv.org/abs/2506.12229)) — Compressed FM-Index self-index for exact `O(|pattern|)` substring & continuation queries.
- **MemR³** ([arXiv:2512.20237](https://arxiv.org/abs/2512.20237)) — Closed-loop memory retrieval with explicit evidence-gap tracking and masked context GC.
- **Recursive Language Models** ([arXiv:2512.24601](https://arxiv.org/abs/2512.24601)) — External addressable corpus environment with programmable inspection and recursive `sub_query()` fan-outs.
- **Sleep-time Compute** ([arXiv:2504.13171](https://arxiv.org/abs/2504.13171)) — Offline idle-time compaction, conflict analysis, living wiki compilation, and optional pre-summarization.

---

## 30-Second Quick Start

### Install / Build

**Prebuilt binaries (recommended, SHA-256 verified):**

```bash
# macOS (arm64 / x86_64) & Linux (x86_64)
curl -fsSL https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.sh | sh
```

```powershell
# Windows (x86_64 PowerShell)
irm https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.ps1 | iex
```

Or download archives directly from [GitHub Releases](https://github.com/yichen11818/pagevm/releases/latest), or build from source:

```bash
git clone https://github.com/yichen11818/pagevm.git
cd pagevm
cargo install --path .
```

### Run on the Included Multi-Language Sample Knowledge Base

```bash
# 1. Index (zero LLM calls, multi-core, respects .gitignore automatically)
pagevm index ./examples/sample_kb
# Add `--extract-docs` to also ingest `.docx` headings/tables (built-in) & `.pdf` (via `pdftotext` if on PATH)
# For large repos, shard SA-IS across CPU cores (up to ~39 MiB/s; compact later with `pagevm sleep`):
# pagevm index /path/to/large-repo --sa-rate 64 --isa-rate 128 --max-segment-mb 4 --no-dupes

# 2. Inspect compression ratio & FM-Index breakdown
pagevm stat

# 3. Browse the zero-chunk hierarchical Page Table
pagevm tree

# 4. Rank intact structural pages (zero vectors)
pagevm search "Ed25519 access token TTL"

# 5. Exact O(|pattern|) substring, CJK, regex & infini-gram continuation queries
# Pass `--mmap` (or `PAGEVM_MMAP=1`) for zero-copy OS-mapped segments (+ `--verify` for CRC32)
pagevm --mmap count "ERR_RATE_LIMIT_4291"
pagevm search "15 分钟" --exact
pagevm search "ERR_[A-Z_]+_[0-9]+" --regex
pagevm search "ERR_" --next

# 6. Losslessly reconstruct a page — or restore the ENTIRE corpus with SHA-256 verification!
pagevm read "rfc_002_auth_v2.md#p4"
pagevm export ./restored_kb

# 7. Verify a verbatim quote (exit code 0 = VERIFIED, 2 = UNVERIFIED)
pagevm verify "15 minutes"

# 8. Run Sleep-time compaction, LCP duplicate scan, conflict check & Living Wiki export
pagevm sleep --min-dupe-len 100
pagevm dupes

# 9. Run a programmable RLM script
pagevm eval 'count("ERR_REFRESH_REUSE_4019"); links("rfc_001_auth_v1.md"); dupes(3)'

# 10. Ask with deterministic offline evidence pack (no API key needed)
pagevm ask "What changed in auth v2 token TTL?" --no-llm --budget 4096

# 11. Or ask with full autonomous MemR³ + RLM closed-loop agent (any OpenAI-compatible API / Ollama)
export OPENAI_API_KEY="sk-..."
pagevm ask "Compare auth v1 and v2 token lifetime and cite exact error codes" --budget 8192
# Works with DeepSeek, Gemini OpenAI endpoint, vLLM, LM Studio, Ollama:
# pagevm ask "..." --base-url http://localhost:11434/v1 --model qwen2.5:14b

# 12. Launch the embedded monochrome Web Inspector & REST API (optional `--watch` auto-reindexes on save)
pagevm serve --port 7420 --watch .
# Open http://127.0.0.1:7420
```

---

## Embedded Web Inspector (`pagevm serve`)

Single-binary monochrome inspector (zero Node/npm runtime): `search` (`/` focus), `tree`, `eval`, `dupes`, `view`, `working memory` pager (`mount` / `evict` / `verify`), and session token-savings telemetry.

<p align="center">
  <img src="docs/assets/web-inspector.png" alt="PageVM monochrome Web Inspector UI" width="100%" />
</p>

---

## Drop-In MCP Server

PageVM ships a **native JSON-RPC 2.0 MCP stdio server** exposing **17 virtual memory tools** (`vm_stat`, `vm_tree`, `vm_count`, `vm_locate`, `vm_search_pages`, `vm_regex`, `vm_page_in`, `vm_read_lines`, `vm_evict`, `vm_record_evidence`, `vm_verify_quote`, `vm_add_gap`, `vm_resolve_gap`, `vm_state`, `vm_links`, `vm_dupes`, `vm_next`). Pass `--watch <dir>` to auto-create the store and incrementally re-index edited files in the background.

**One-command setup** (safely merges into existing JSON with `.bak` backup; supports `claude-code`, `cursor`, `vscode`, `claude-desktop`, `windsurf`, `antigravity`, and `generic`):

```bash
pagevm setup claude-code --dry-run   # preview first
pagevm setup claude-code             # writes .mcp.json (with --mmap --watch .)
pagevm setup cursor                  # writes .cursor/mcp.json
pagevm setup vscode                  # writes .vscode/mcp.json (`servers` + `stdio`)
pagevm doctor                        # verify SIMD kernel, PVM1 version, mmap & MCP configs
```

Or configure manually (**Claude Desktop / Claude Code**, `examples/mcp_claude_desktop.json`):

```json
{
  "mcpServers": {
    "pagevm": {
      "command": "pagevm",
      "args": ["--store", "/path/to/your/repo/.pagevm", "mcp", "--watch", "/path/to/your/repo", "--budget", "16384"]
    }
  }
}
```

**Cursor** (`.cursor/mcp.json`, see `examples/mcp_cursor.json`):

```json
{
  "mcpServers": {
    "pagevm": {
      "command": "pagevm",
      "args": ["--store", "${workspaceFolder}/.pagevm", "mcp", "--watch", "${workspaceFolder}", "--budget", "16384"]
    }
  }
}
```

### Glama MCP Directory

PageVM is listed on [Glama MCP Servers](https://glama.ai/mcp/servers/@yichen11818/pagevm) — browse all 17 annotated tools, check its quality score, or test the server using [Glama MCP Inspector](https://glama.ai/mcp/inspector):

<a href="https://glama.ai/mcp/servers/@yichen11818/pagevm">
  <img width="380" height="200" src="https://glama.ai/mcp/servers/@yichen11818/pagevm/badges/card.svg" alt="PageVM MCP server on Glama" />
</a>

---

## Python SDK & RLM `RecursiveWorkspace`

Zero third-party dependencies (pure Python 3.9+ standard library):

```bash
pip install -e ./python
```

```python
from pagevm import PageVM, RecursiveWorkspace, openai_compatible_llm

vm = PageVM(store=".pagevm")
vm.index("./examples/sample_kb")

hits = vm.search_pages("Ed25519 access token TTL", limit=5)

ws = RecursiveWorkspace(vm, budget_tokens=8192)
ws.page_in(hits[0]["page_addr"])

# Automatic FM-Index verbatim proof
claim = ws.record_claim("v2 TTL is 15 minutes", "15 minutes")
assert claim.verified

# Context GC: release raw page, retain compact stub
ws.evict(hits[0]["page_addr"], digest="TTL verified as 15m")

# Optional recursive RLM fan-out over arbitrary page sets
# ws.llm_fn = openai_compatible_llm(model="gpt-4o-mini")
# answer = ws.sub_query([h["page_addr"] for h in hits], "Summarize auth requirements")
```

Run the ready-made script: `python examples/python_rlm_demo.py`.

---

## Honest Trade-Offs & Limitations

Every retrieval design makes trade-offs. Here is where PageVM is **not** magic:

- **Pure paraphrase / colloquial subtext queries without shared vocabulary**: Searching `"automobile"` will not hit a doc that only says `"car"` in a single lexical call (nor will keyword-less conversational subtext). Pair PageVM with an LLM reasoning loop (`pagevm ask` or MCP agent) that browses `vm_tree` and tries alternate terms — or combine with dense embeddings (Hybrid / RRF) when single-shot semantic recall is required.
- **Larger per-hit mounts (intact pages vs fixed chunks)**: Preserving complete sections/code blocks means average mounted pages are larger (`1,480–2,085` tokens vs `155–672` for fixed chunks). Use `vm_read_lines` for targeted slices and `vm_evict` to reclaim context budget.
- **Read-heavy, single-node scope & tiny corpora**: Fixed Huffman Wavelet Tree & `C[]` headers (~10 KiB) make `.pvm` larger than raw text below `~50 KiB`; LSM segment builds suit read-heavy document stores rather than high-frequency single-record chat appends. Current `.pvm` segments use `u32` internal coordinates (safe up to ~2 GiB per segment, multi-segment stores can hold more); distributed multi-TB sharding and multimodal search are outside the current single-binary scope.
- **Binary document formats (DOCX / PDF)**: Pass `--extract-docs` to extract headings, lists, and GFM tables natively from `.docx` files (pure Rust, zero new crates, stored as `<file>.docx.md`) and text from `.pdf` files when `pdftotext` is on `PATH`. Complex scanned PDFs still benefit from OCR/layout tools such as `marker` or `docling`.

---

## Roadmap

- [x] `mmap`-backed `.pvm` segment reader & demand-paged `PMV2` lazy Page Table (`v0.4.0` / `v0.6.0`, `--mmap` / `--verify`, `PVM1` v5, `1.8–2.8 ms` full open)
- [x] Optional SIMD / AVX2 / NEON popcount rank kernel in `CompactBitVec` (`v0.4.0`, runtime-detected, zero external crates)
- [x] Optional `tree-sitter` parser feature (`--features tree-sitter`, `v0.8.0`) for deeper AST symbol boundaries & call-graph `CrossRef` edges (Rust, Python, TS/TSX, JS, Go; default build stays zero-C)
- [x] Built-in DOCX layout-preserving extractor & optional `pdftotext` PDF bridge (`v0.6.0`, `--extract-docs`, zero new crates)
- [x] Homebrew tap (`brew install yichen11818/tap/pagevm`), GHCR OCI image & Official MCP Registry (`io.github.yichen11818/pagevm`, `v0.7.0`)
- [x] Native `crates.io` (`cargo install pagevm`) & PyPI (`pip install pagevm`) packages (`v0.8.0`, automated OIDC publishing via `.github/workflows/publish-packages.yml`)
- [x] Standardized Multi-Hop QA & Repository QA evaluation harness (`v0.5.0`, `scripts/bench_rag_eval.py`)

---

## Documentation

- [Architecture Deep Dive](docs/ARCHITECTURE.md)
- [Benchmarks & Methodology](docs/BENCHMARKS.md)
- [Research Foundations](docs/PAPERS.md)
- [Contributing Guide](CONTRIBUTING.md)
- [Changelog](CHANGELOG.md)

## Community & Acknowledgments

- [GitHub Discussions](https://github.com/yichen11818/pagevm/discussions) & [Issues](https://github.com/yichen11818/pagevm/issues)
- [LINUX DO](https://linux.do) — community discussion & feedback

## License

MIT © 2026 [yichen11818](https://github.com/yichen11818)
