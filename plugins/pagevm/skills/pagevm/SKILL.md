---
name: pagevm
description: Navigate large repositories and document sets with PageVM's zero-chunk FM-Index MCP tools using the MemR3 virtual-memory loop (search -> mount intact page -> record verified evidence -> evict digested page).
---

# PageVM Virtual Memory Workflow

Use PageVM's 17 native MCP tools whenever searching, reading, auditing, or citing from large codebases, specs, or documentation stores without blowing up the context window or slicing code blocks in half.

## Prerequisite

Ensure the `pagevm` binary is on `PATH`:
- macOS / Linux (Homebrew): `brew install yichen11818/tap/pagevm`
- macOS / Linux (curl): `curl -fsSL https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.sh | sh`
- Windows (PowerShell): `irm https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.ps1 | iex`

## Recommended Tool Loop

1. **Orient cheaply (`vm_stat` / `vm_tree`)**:
   - Call `vm_stat` to inspect store size and working-memory budget.
   - Call `vm_tree` with a `filter` (e.g. `src/auth`) or default pagination (`limit: 40`) to inspect document headings and symbols without loading full files.
2. **Search without chunking (`vm_search_pages` / `vm_locate` / `vm_count` / `vm_next`)**:
   - Use `vm_search_pages` for multi-term or Chinese/English natural queries; pass `path_filter` (e.g. `src/` or `docs/`) to restrict scope on monorepos.
   - Use `vm_count` + `vm_locate` for exact identifiers, error codes (`ERR_...`), or interior substrings.
   - Use `vm_next` to enumerate all symbols, flags, or routes sharing a literal prefix (e.g. `ERR_`, `PAGEVM_`).
3. **Mount intact structural pages (`vm_page_in`)**:
   - Mount only the highest-signal `doc#pN` pages returned by search. Code blocks and functions stay intact (0% severed fences).
   - Pin foundational specs (`pin: true`) when investigating across multiple hops.
4. **Verify quotes & run Context GC (`vm_record_evidence` / `vm_verify_quote` / `vm_evict`)**:
   - Record key claims with verbatim quotes via `vm_record_evidence` (automatically verified against the compressed FM-Index).
   - Release digested pages with `vm_evict(addr, digest)` to reclaim working-memory tokens while keeping compact masked stubs and verified evidence IDs.
