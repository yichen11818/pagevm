<div align="center">

# PageVM

**Virtual Memory for LLMs — Zero-Chunk, Zero-Vector Knowledge Engine**

*Stop shredding documents into 512-token chunks and bloated embeddings.*
*Mount intact structural pages straight from a compressed FM-Index smaller than your raw text.*

[![CI](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml/badge.svg)](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-34d399.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-Single%20Binary%20(~6.2%20MiB)-38bdf8.svg)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-17%20Native%20Tools-fbbf24.svg)](#drop-in-mcp-server)

**English** | [简体中文](README_CN.md)

</div>

---

## Why PageVM?

Traditional RAG tries to bolt external memory onto LLMs using three destructive compromises:

1. **Arbitrary chunking destroys logic** — slicing documents every 512 tokens severs headings, tables, cross-references, and code scopes, then tries to glue them back with overlap hacks.
2. **Dense embeddings are lossy & blind** — compressing code identifiers, error codes (`ERR_REFRESH_REUSE_4019`), exact dates, negations, and numbers into a fixed float vector loses exactness while inflating disk usage **10×–30×**.
3. **One-shot open-loop retrieval accumulates noise** — retrieved chunks pile up inside the prompt without tracking what is already proven, what is still missing, or whether a cited quote actually exists.

**PageVM treats external knowledge like an OS Virtual Memory subsystem:**

- **Compressed Self-Index (`Disk Swap`)**: Pure-Rust linear-time `SA-IS` + Burrows-Wheeler Transform + Huffman-shaped Wavelet Tree with uniform-word elision + bit-packed sampled `SA`/`ISA`. **No raw text copy is stored on disk** — `.pvm` files shrink to **~42–50% of raw size** while reconstructing every byte **100% losslessly** and answering exact substring counts in **`O(|pattern|)` microseconds**.
- **Native Structural Page Table (`MMU`)**: Parses Markdown heading trees (with YAML frontmatter & code-fence safety), source code symbols (Rust, Python, TS/JS, Go, Java, C/C++, C#), TOML/YAML/HTML, and cross-document backlinks in milliseconds — **zero LLM API calls to ingest**.
- **Working-Memory Pager & Context GC (`RAM`)**: Mount intact pages (`doc.md#p4`) under a strict token budget with `pin` and automatic LRU eviction. Implements the **MemR³ Evidence-Gap State Machine** (`retrieve → page_in → record_evidence → evict → answer`), masking digested pages into 1-line stubs while retaining verified evidence IDs.
- **Verbatim Citation Proofs**: Every recorded quote is checked directly against the compressed FM-Index — fabricated citations are immediately flagged `UNVERIFIED`.
- **Programmable RLM Runtime**: Run safe multi-step query scripts (`pagevm eval`) or recursive `sub_query()` fan-outs in Python / autonomous `pagevm ask`.
- **Sleep-Time Consolidation (`VACUUM`)**: Offline maintenance compacts LSM delta segments straight from compressed BWT (even if source files were deleted), finds **exact repeated blocks across docs via Kasai LCP (zero embeddings)**, flags frontmatter `supersedes` / `deprecated` / title collisions, exports an **Obsidian-compatible Living Wiki**, and optionally caches 1-sentence LLM page summaries.

<p align="center">
  <img src="docs/assets/architecture.svg" alt="PageVM Architecture" width="100%" />
</p>

---

## Measured Benchmarks

All numbers below were measured directly with `pagevm bench` (single-threaded Rust release binary `6.16 MiB`, zero LLM calls, zero embedding models) on real open-source repositories (Windows 11, AMD Ryzen 7 7800X3D):

| Real-World Corpus | Docs | Pages | Raw Size | `.pvm` Total (incl. Page Table) | FM-Index Core | Build Time | Cold Load + CRC32 | Lossless SHA-256 | `count()` p50 | Linear Scan p50 | **Speedup** | Page Extract p50 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | ---: | ---: | ---: | ---: |
| `pagevm` (self, `SA/32`) | 47 | 408 | 384.0 KiB | **253.4 KiB (66.0%)** | 226.5 KiB (59.0%) | 73 ms | 1.8 ms | 47 / 47 | **2.0 µs** | 124.9 µs | **62.5×** | 32.2 µs |
| `hello-algo` (`SA/32`, default) | 3,276 | 9,128 | 8.44 MiB | **4.21 MiB (49.9%)** | 3.70 MiB (43.8%) | 3.30 s | 18.6 ms | 3,276 / 3,276 | **3.4 µs** | 2,326.8 µs | **684.4×** | 271.2 µs |
| `hello-algo` (`SA/64`, `ISA/128`) | 3,276 | 9,128 | 8.44 MiB | **3.62 MiB (42.9%)** | **3.10 MiB (36.7%)** | 3.29 s | 17.2 ms | 3,276 / 3,276 | **3.4 µs** | 2,447.3 µs | **719.8×** | 267.1 µs |
| `new-api` (`SA/64`, `ISA/128`) | 2,802 | 22,647 | 28.05 MiB | **12.77 MiB (45.5%)** | **11.39 MiB (40.6%)** | **5.98 s** | **47.0 ms** | **2,802 / 2,802** | **4.4 µs** | 9,960.9 µs | **2,263.8×** | 180.8 µs |

> Across a **75×** jump in corpus size (`384 KiB → 28.05 MiB`), full linear scan latency grew **79.8×** (`125 µs → 9,961 µs`), while PageVM's FM-Index `count()` stayed virtually flat (**`2.0 µs → 4.4 µs`**). Reproduce on any folder with `pagevm bench <path>`. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for full `p95`, `locate(10)`, and storage breakdown.

---

## How PageVM Compares

| Capability | Naive Vector RAG | GraphRAG | PageIndex | Raw RLM Scaffolds | **PageVM** |
| :--- | :---: | :---: | :---: | :---: | :---: |
| Zero destructive chunking | No | No | Yes | Partial | **Yes** |
| Zero embedding model / vector DB | No | No | Yes | Yes | **Yes** |
| Zero LLM calls at ingest | Yes | No (expensive) | No (per-doc LLM) | Yes | **Yes** |
| Index smaller than raw text | No (~10–30× larger) | No | No | No index | **Yes (~43–50%)** |
| `O(\|pattern\|)` exact symbol / CJK search | No | No | No | No (`O(N)` scan) | **Yes** |
| Incremental LSM updates + CRC32 | Varies | Hard | Re-index doc | N/A | **Yes** |
| Working-memory RAM budget & Context GC | No | No | No | Partial | **Yes (MemR³)** |
| Verbatim quote hallucination check | No | No | No | Manual | **Yes (FM-Index)** |
| Offline duplicate & version-override scan | No | Partial | No | No | **Yes (LCP + Meta)** |
| Built-in MCP Server + Web Inspector | Varies | No | External | No | **Yes (1 binary)** |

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

```bash
git clone https://github.com/yichen11818/pagevm.git
cd pagevm
cargo build --release
# Single standalone binary: ./target/release/pagevm (or pagevm.exe on Windows)
```

Or install globally via Cargo:

```bash
cargo install --path .
```

### Run on the Included Multi-Language Sample Knowledge Base

```bash
# 1. Index (zero LLM calls, respects .gitignore automatically)
pagevm index ./examples/sample_kb

# 2. Inspect compression ratio & FM-Index breakdown
pagevm stat

# 3. Browse the zero-chunk hierarchical Page Table
pagevm tree

# 4. Rank intact structural pages (zero vectors)
pagevm search "Ed25519 access token TTL"

# 5. Exact O(|pattern|) substring, CJK, regex & infini-gram continuation queries
pagevm count "ERR_RATE_LIMIT_4291"
pagevm search "15 分钟" --exact
pagevm search "ERR_[A-Z_]+_[0-9]+" --regex
pagevm search "ERR_" --next

# 6. Losslessly reconstruct a page straight from the compressed BWT
pagevm read "rfc_002_auth_v2.md#p4"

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

# 12. Launch the embedded dark-mode Web Inspector & REST API
pagevm serve --port 7420
# Open http://127.0.0.1:7420
```

---

## Drop-In MCP Server

PageVM ships a **native JSON-RPC 2.0 MCP stdio server** exposing **17 virtual memory tools** (`vm_stat`, `vm_tree`, `vm_count`, `vm_locate`, `vm_search_pages`, `vm_regex`, `vm_page_in`, `vm_read_lines`, `vm_evict`, `vm_record_evidence`, `vm_verify_quote`, `vm_add_gap`, `vm_resolve_gap`, `vm_state`, `vm_links`, `vm_dupes`, `vm_next`).

**Claude Desktop / Claude Code** (`examples/mcp_claude_desktop.json`):

```json
{
  "mcpServers": {
    "pagevm": {
      "command": "pagevm",
      "args": ["--store", "/path/to/your/repo/.pagevm", "mcp", "--budget", "16384"]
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
      "args": ["--store", "${workspaceFolder}/.pagevm", "mcp", "--budget", "16384"]
    }
  }
}
```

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

- **Tiny corpora (`< ~50 KiB`)**: Fixed Huffman Wavelet Tree & `C[]` table headers (~10 KiB) make `.pvm` larger than raw text on a handful of tiny notes. Sub-raw compression (`~42–50%`) kicks in once your corpus reaches hundreds of KiB / MiB.
- **Pure paraphrase queries without shared vocabulary**: Searching `"automobile"` will not directly hit a doc that only says `"car"` in a single lexical call. Pair PageVM with an LLM reasoning loop (`pagevm ask` or MCP agent) that navigates the `vm_tree` hierarchy and tries alternate terms — just like a human engineer reading docs.
- **Single-node segment sizing**: Current `.pvm` segments use `u32` internal coordinates (safe up to ~2 GiB per segment, multi-segment stores can hold more). Distributed multi-TB sharding and `mmap` loading are on the roadmap.
- **Binary document formats (PDF / DOCX)**: Convert PDFs/Office docs to Markdown or text first (e.g., via `pdftotext`, `marker`, or `docling`) so PageVM can preserve native heading layout.

---

## Roadmap

- [ ] `mmap`-backed `.pvm` segment reader for low-RAM multi-gigabyte corpora
- [ ] Optional SIMD / AVX2 popcount rank kernel in `CompactBitVec`
- [ ] Optional `tree-sitter` parser feature for deeper AST symbol & call-graph pages
- [ ] Built-in PDF / DOCX layout-preserving ingestion adapter
- [ ] Native PyO3 / `pip install pagevm` prebuilt wheels & Homebrew formula
- [ ] Standardized Multi-Hop QA & Repository QA evaluation harness

---

## Documentation

- [Architecture Deep Dive](docs/ARCHITECTURE.md)
- [Benchmarks & Methodology](docs/BENCHMARKS.md)
- [Research Foundations](docs/PAPERS.md)
- [Contributing Guide](CONTRIBUTING.md)
- [Changelog](CHANGELOG.md)

## License

MIT © 2026 [yichen11818](https://github.com/yichen11818)
