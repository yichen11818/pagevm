# `pagevm` Python SDK

Zero-dependency Python SDK and **Recursive Language Model (RLM)** workspace backed by the `pagevm` Rust binary (compressed FM-Index + native structural Page Table + MemR³ Evidence-Gap GC).

## Install

```bash
pip install pagevm
```

Install the companion `pagevm` Rust binary (`brew install yichen11818/tap/pagevm`, `cargo install pagevm`, or prebuilt release binary from [GitHub Releases](https://github.com/yichen11818/pagevm/releases/latest)) and make sure it is on your `PATH` (or pass `binary="/path/to/pagevm"`).

## Quick Start

```python
from pagevm import PageVM, RecursiveWorkspace

vm = PageVM(store=".pagevm")
vm.index("./examples/sample_kb")

print(vm.stat())
print(vm.count("ERR_RATE_LIMIT_4291"))
hits = vm.search_pages("token TTL refresh rotation")
page = vm.read_page(hits[0]["page_addr"])
print(vm.verify_quote("15 minutes"))

# RLM-style programmatic workspace with optional recursive sub-LLM fan-out
ws = RecursiveWorkspace(vm, budget_tokens=8192)
pack = ws.build_context("Compare auth v1 and v2 token TTL")
print(pack["mounted_pages"])
```
