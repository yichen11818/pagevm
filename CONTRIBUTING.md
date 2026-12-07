# Contributing to PageVM

Contributions are very welcome! Whether it's a faster rank kernel, a new language structural parser, MCP tool improvements, Python SDK integrations, or benchmark suites, please open an issue or PR.

## Local Development

```bash
# Run Rust tests
cargo test

# Lint and format
cargo fmt --all
cargo clippy --all-targets -- -D warnings

# Build optimized release binary
cargo build --release

# Run Python SDK tests
PAGEVM_BIN=./target/release/pagevm PYTHONPATH=./python python3 -m unittest discover -s python/tests -v
```

## Good First Areas

- Additional structural parsers in `src/mmu/parser.rs` (PDF text layout, Org-mode, LaTeX, SQL schemas, tree-sitter optional feature)
- Optional SIMD / AVX2 popcount acceleration in `src/index/bitvec.rs`
- `mmap`-backed `.pvm` segment loading for multi-gigabyte corpora
- Additional integrations in `python/pagevm/` (OpenAI Agents SDK, Anthropic SDK, LangGraph, CrewAI)
- End-to-end retrieval evaluation harnesses (Multi-hop QA, needle-in-a-haystack, repository code QA)

## Guidelines

- Keep core dependencies minimal and compilation fast.
- Preserve **100% lossless byte-exact roundtrip** guarantees on `.pvm` segments.
- Never claim synthetic/estimated numbers as measured benchmarks.
- Include unit or integration tests covering edge cases (empty inputs, UTF-8/CJK boundaries, tombstones, CRC errors).
