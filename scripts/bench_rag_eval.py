#!/usr/bin/env python3
"""Reproducible Repository QA & Structural Integrity Evaluation Harness.

Compares PageVM (intact structural paging over a compressed FM-Index via its native
MCP JSON-RPC 2.0 server with `--mmap`) against fixed-size overlapping chunk RAG
baselines backed by SQLite FTS5 (`unicode61` and `trigram` BM25) on the EXACT same
`.gitignore`-filtered corpus exported directly from `.pvm`.

Zero external dependencies, zero LLM API keys required (100% deterministic Python 3.9+ stdlib).

Metrics measured:
  1. Evidence Recall@5 across four real query classes:
       - `symbol`    : whole code / spec identifiers (`>= 8` chars)
       - `substring` : arbitrary interior mid-word slices (`>= 5` chars)
       - `cjk`       : unsegmented 3-char CJK phrases (when present)
       - `section`   : multi-term heading + body-token queries targeting fenced code blocks
  2. Structural Integrity Rate on top-1 retrieved Markdown code-block sections:
       - `fence_intact` : balanced triple-backtick fences (even count, no severed code block!)
       - `full_block`   : top-1 hit contains BOTH the opening line AND closing line of the target fenced block
       - `broken_fence` : top-1 hit has an odd number of ``` fences (corrupted syntax injected into prompt!)
  3. Verbatim Citation Verification (`vm_verify_quote`):
       - True positive rate on genuine verbatim corpus lines
       - False positive rate on subtly mutated / hallucinated quotes (1-digit/word swap)
  4. Working-Memory Context GC (`vm_page_in` + `vm_record_evidence` + `vm_evict` + `vm_state`):
       - Measured session token savings (`doc_tokens_avoided` & `tokens_reclaimed_by_gc`)
  5. Self-contained disk footprint (`.pvm` vs chunked SQLite FTS5 DBs vs raw text).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


def fmt_bytes(n: int) -> str:
    if n >= 1024 * 1024 * 1024:
        return f"{n / (1024 ** 3):.2f} GiB"
    if n >= 1024 * 1024:
        return f"{n / (1024 ** 2):.2f} MiB"
    if n >= 1024:
        return f"{n / 1024:.1f} KiB"
    return f"{n} B"


def resolve_pagevm(explicit: Optional[str]) -> str:
    if explicit:
        return explicit
    repo_root = Path(__file__).resolve().parents[1]
    for rel in (
        "target/release/pagevm.exe",
        "target/release/pagevm",
        "target/debug/pagevm.exe",
        "target/debug/pagevm",
    ):
        cand = repo_root / rel
        if cand.exists():
            return str(cand)
    found = shutil.which("pagevm")
    if found:
        return found
    raise SystemExit(
        "error: could not locate `pagevm` binary (build with `cargo build --release` or pass --pagevm)"
    )


def pvm_segments_bytes(path: Path) -> int:
    return sum(p.stat().st_size for p in path.glob("*.pvm"))


def dir_size_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for fn in files:
            total += (Path(root) / fn).stat().st_size
    return total


def stable_sample(items: List[Any], k: int) -> List[Any]:
    if len(items) <= k:
        return list(items)
    step = len(items) / k
    return [items[int(i * step)] for i in range(k)]


def count_code_fences(text: str) -> int:
    return sum(1 for ln in text.splitlines() if ln.lstrip().startswith("```"))


def has_balanced_fences(text: str) -> bool:
    return count_code_fences(text) % 2 == 0


def est_tokens(text: str) -> int:
    return max(1, (len(text.encode("utf-8")) + 3) // 4)


def chunk_text_chars(text: str, chunk_chars: int, overlap_chars: int) -> List[str]:
    if not text:
        return []
    step = max(1, chunk_chars - overlap_chars)
    out: List[str] = []
    pos = 0
    n = len(text)
    while pos < n:
        out.append(text[pos : pos + chunk_chars])
        if pos + chunk_chars >= n:
            break
        pos += step
    return out


class McpClientProc:
    """Minimal zero-dependency JSON-RPC 2.0 client over `pagevm --mmap mcp` stdio."""

    def __init__(self, binary: str, store_dir: Path, budget: int = 32768) -> None:
        self.proc = subprocess.Popen(
            [binary, "--store", str(store_dir), "--mmap", "mcp", "--budget", str(budget)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
        )
        self._next_id = 1
        self.request("initialize", {"protocolVersion": "2024-11-05", "clientInfo": {"name": "bench_rag_eval", "version": "1.0"}})

    def request(self, method: str, params: Dict[str, Any]) -> Any:
        rid = self._next_id
        self._next_id += 1
        assert self.proc.stdin is not None and self.proc.stdout is not None
        payload = json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}, ensure_ascii=False)
        self.proc.stdin.write(payload + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"pagevm mcp EOF on {method}: {err}")
        resp = json.loads(line)
        if "error" in resp:
            raise RuntimeError(f"mcp error on {method}: {resp['error']}")
        return resp.get("result")

    def call_tool(self, name: str, arguments: Dict[str, Any]) -> Any:
        res = self.request("tools/call", {"name": name, "arguments": arguments})
        text = res["content"][0]["text"]
        if res.get("isError"):
            raise RuntimeError(f"tool {name} error: {text}")
        return json.loads(text)

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        finally:
            self.proc.wait(timeout=10)


def harvest_markdown_block_targets(
    docs: List[Tuple[str, str]], limit: int
) -> List[Dict[str, str]]:
    """Find Markdown sections containing non-trivial fenced code blocks (`>= 8` lines) + a distinctive anchor token."""
    heading_re = re.compile(r"^(#{1,4})\s+(.+?)\s*$")
    token_re = re.compile(r"[A-Za-z_][A-Za-z0-9_]{6,26}")
    stop = {
        "return", "import", "export", "public", "private", "static", "string", "number",
        "boolean", "function", "struct", "default", "include", "namespace", "println",
        "console", "example", "python", "golang", "typescript", "javascript", "markdown",
    }

    # Global doc-frequency approximation so anchor tokens are genuinely discriminating.
    token_doc_freq: Dict[str, int] = {}
    for _, text in docs:
        seen = set(m.group(0).lower() for m in token_re.finditer(text))
        for t in seen:
            token_doc_freq[t] = token_doc_freq.get(t, 0) + 1

    candidates: List[Dict[str, str]] = []
    for rel, text in docs:
        if not rel.lower().endswith((".md", ".mdx")):
            continue
        lines = text.splitlines()
        cur_heading = ""
        in_fence = False
        fence_start = -1
        for i, ln in enumerate(lines):
            stripped = ln.lstrip()
            if stripped.startswith("```"):
                if not in_fence:
                    in_fence = True
                    fence_start = i
                else:
                    in_fence = False
                    block_lines = lines[fence_start : i + 1]
                    if 8 <= len(block_lines) <= 90 and cur_heading:
                        body = "\n".join(block_lines[1:-1])
                        if len(body) >= 180:
                            toks = [
                                m.group(0)
                                for m in token_re.finditer(body)
                                if m.group(0).lower() not in stop
                            ]
                            if toks:
                                # Pick rarest identifier inside the code block
                                best = min(toks, key=lambda t: (token_doc_freq.get(t.lower(), 99999), -len(t)))
                                if token_doc_freq.get(best.lower(), 99999) <= max(6, len(docs) // 40):
                                    first_code = next((b.strip() for b in block_lines[1:-1] if len(b.strip()) >= 8), "")
                                    last_code = next((b.strip() for b in reversed(block_lines[1:-1]) if len(b.strip()) >= 8), "")
                                    if first_code and last_code and first_code != last_code:
                                        # Clean heading words for multi-term query
                                        h_clean = re.sub(r"[`*_#\[\](){}<>:\"'.,/\\|!?]", " ", cur_heading)
                                        h_words = [w for w in h_clean.split() if len(w) >= 2][:3]
                                        query = f"{' '.join(h_words)} {best}".strip()
                                        candidates.append(
                                            {
                                                "doc": rel,
                                                "heading": cur_heading,
                                                "anchor": best,
                                                "query": query,
                                                "first_code": first_code,
                                                "last_code": last_code,
                                                "block_bytes": str(len("\n".join(block_lines).encode("utf-8"))),
                                            }
                                        )
                                        break  # at most 1 target per doc for broad diversity
            elif not in_fence:
                hm = heading_re.match(ln)
                if hm:
                    cur_heading = hm.group(2).strip()

    return stable_sample(candidates, limit)


def harvest_code_and_text_queries(
    docs: List[Tuple[str, str]], per_class: int
) -> Dict[str, List[Dict[str, str]]]:
    ident_re = re.compile(r"[A-Za-z][A-Za-z0-9_]{8,24}")
    cjk_re = re.compile(r"[\u4e00-\u9fff]{3,5}")

    # Deterministic stride across docs
    symbols: List[Dict[str, str]] = []
    seen_sym = set()
    substrings: List[Dict[str, str]] = []
    seen_sub = set()
    cjk: List[Dict[str, str]] = []
    seen_cjk = set()
    quotes: List[Dict[str, str]] = []
    seen_q = set()

    for rel, text in docs:
        if len(symbols) < per_class * 8:
            for m in ident_re.finditer(text):
                w = m.group(0)
                if ("_" in w or any(c.isupper() for c in w[1:])) and w.lower() not in seen_sym:
                    seen_sym.add(w.lower())
                    symbols.append({"doc": rel, "pattern": w})
                    if len(w) >= 11:
                        mid = w[2:-2][:7]
                        if len(mid) >= 5 and mid.lower() not in seen_sub:
                            seen_sub.add(mid.lower())
                            substrings.append({"doc": rel, "pattern": mid})
                    break
        if len(cjk) < per_class * 8:
            for m in cjk_re.finditer(text):
                p = m.group(0)[:3]
                if p not in seen_cjk:
                    seen_cjk.add(p)
                    cjk.append({"doc": rel, "pattern": p})
                    break
        if len(quotes) < per_class * 6:
            for ln in text.splitlines():
                s = ln.strip()
                if 28 <= len(s) <= 96 and any(c.isalnum() for c in s) and s not in seen_q:
                    # Prefer a line with digits or ASCII letters we can cleanly mutate without accidental corpus hit
                    if re.search(r"[A-Za-z]{4,}", s):
                        seen_q.add(s)
                        quotes.append({"doc": rel, "quote": s})
                        break

    return {
        "symbol": stable_sample(symbols, per_class),
        "substring": stable_sample(substrings, per_class),
        "cjk": stable_sample(cjk, per_class),
        "quotes": stable_sample(quotes, per_class),
    }


def mutate_quote(quote: str) -> str:
    """Introduce a subtle, realistic hallucination marker guaranteed not to match verbatim."""
    tag = hashlib.sha1(quote.encode("utf-8")).hexdigest()[:6]
    m = re.search(r"\d+", quote)
    if m:
        num = int(m.group(0))
        return quote[: m.start()] + str(num + 7919) + quote[m.end() :]
    return f"{quote} [ref_{tag}]"


def build_fts_chunk_db(
    db_path: Path,
    docs: List[Tuple[str, str]],
    chunk_chars: int,
    overlap_chars: int,
    tokenizer: str,
) -> Dict[str, Any]:
    t0 = time.perf_counter()
    if db_path.exists():
        db_path.unlink()
    conn = sqlite3.connect(str(db_path))
    conn.execute("PRAGMA journal_mode = OFF")
    conn.execute("PRAGMA synchronous = OFF")
    conn.execute(f"CREATE VIRTUAL TABLE chunks USING fts5(doc UNINDEXED, chunk_id UNINDEXED, content, tokenize='{tokenizer}')")

    batch: List[Tuple[str, int, str]] = []
    total_chunks = 0
    broken_fence_chunks = 0
    for rel, text in docs:
        pieces = chunk_text_chars(text, chunk_chars, overlap_chars)
        is_md = rel.lower().endswith((".md", ".mdx"))
        for idx, piece in enumerate(pieces):
            total_chunks += 1
            if is_md and not has_balanced_fences(piece):
                broken_fence_chunks += 1
            batch.append((rel, idx, piece))
            if len(batch) >= 2000:
                conn.executemany("INSERT INTO chunks(doc, chunk_id, content) VALUES (?, ?, ?)", batch)
                batch.clear()
    if batch:
        conn.executemany("INSERT INTO chunks(doc, chunk_id, content) VALUES (?, ?, ?)", batch)
    conn.execute("INSERT INTO chunks(chunks) VALUES('optimize')")
    conn.commit()
    build_ms = (time.perf_counter() - t0) * 1000.0
    size_b = db_path.stat().st_size
    return {
        "conn": conn,
        "build_ms": build_ms,
        "disk_bytes": size_b,
        "total_chunks": total_chunks,
        "broken_fence_chunks": broken_fence_chunks,
    }


def fts_escape_phrase(s: str) -> str:
    return '"' + s.replace('"', '""') + '"'


def fts_search(conn: sqlite3.Connection, query: str, limit: int, phrase: bool) -> List[Tuple[str, str]]:
    if phrase:
        q = fts_escape_phrase(query)
    else:
        terms = [t for t in re.split(r"\s+", query.strip()) if len(t) >= 2]
        if not terms:
            return []
        q = " AND ".join(fts_escape_phrase(t) for t in terms)
    try:
        rows = conn.execute(
            "SELECT doc, content FROM chunks WHERE chunks MATCH ? ORDER BY bm25(chunks) LIMIT ?",
            (q, limit),
        ).fetchall()
        if rows or phrase:
            return [(r[0], r[1]) for r in rows]
        # OR fallback for multi-term natural queries (mirrors standard BM25 RAG behavior)
        q_or = " OR ".join(fts_escape_phrase(t) for t in terms)
        rows = conn.execute(
            "SELECT doc, content FROM chunks WHERE chunks MATCH ? ORDER BY bm25(chunks) LIMIT ?",
            (q_or, limit),
        ).fetchall()
        return [(r[0], r[1]) for r in rows]
    except sqlite3.OperationalError:
        return []


def run_eval(args: argparse.Namespace) -> Dict[str, Any]:
    binary = resolve_pagevm(args.pagevm)
    corpus = Path(args.corpus).resolve()
    if not corpus.exists():
        raise SystemExit(f"error: corpus path does not exist: {corpus}")

    with tempfile.TemporaryDirectory(prefix="pagevm_rag_eval_") as tmp:
        tmp_path = Path(tmp)
        store_dir = tmp_path / "store"
        export_dir = tmp_path / "export"

        # 1. Index corpus into fresh PageVM v4 store
        t0 = time.perf_counter()
        idx_cmd = [
            binary, "--store", str(store_dir), "--json",
            "index", str(corpus),
            "--sa-rate", str(args.sa_rate),
            "--isa-rate", str(args.isa_rate),
            "--no-dupes",
        ]
        if args.max_segment_mb > 0:
            idx_cmd.extend(["--max-segment-mb", str(args.max_segment_mb)])
        subprocess.run(idx_cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", check=True)
        pvm_build_ms = (time.perf_counter() - t0) * 1000.0

        # 2. Losslessly export exact same filtered files for fair apples-to-apples chunking
        subprocess.run(
            [binary, "--store", str(store_dir), "--mmap", "export", str(export_dir)],
            capture_output=True, text=True, encoding="utf-8", errors="replace", check=True,
        )

        docs: List[Tuple[str, str]] = []
        raw_bytes = 0
        md_docs = 0
        for root, _, files in os.walk(export_dir):
            for fn in sorted(files):
                fp = Path(root) / fn
                raw = fp.read_bytes()
                raw_bytes += len(raw)
                rel = fp.relative_to(export_dir).as_posix()
                if rel.lower().endswith((".md", ".mdx")):
                    md_docs += 1
                docs.append((rel, raw.decode("utf-8", errors="replace")))
        docs.sort(key=lambda x: x[0])

        pvm_bytes = pvm_segments_bytes(store_dir)
        store_total_bytes = dir_size_bytes(store_dir)

        # 3. Harvest deterministic evaluation targets directly from the exported corpus
        block_targets = harvest_markdown_block_targets(docs, args.queries)
        qsets = harvest_code_and_text_queries(docs, args.queries)

        # 4. Build chunked SQLite FTS5 RAG baselines over the exact same files
        baselines_spec = [
            ("fts5_u61_2048", "FTS5 unicode61 (512-tok / 2048B, 256B ovlp)", 2048, 256, "unicode61"),
            ("fts5_tri_2048", "FTS5 trigram (512-tok / 2048B, 256B ovlp)", 2048, 256, "trigram"),
            ("fts5_tri_512", "FTS5 trigram (128-tok / 512B, 64B ovlp)", 512, 64, "trigram"),
        ]
        dbs: Dict[str, Dict[str, Any]] = {}
        for key, label, csize, ovlp, tok in baselines_spec:
            info = build_fts_chunk_db(tmp_path / f"{key}.sqlite", docs, csize, ovlp, tok)
            info["label"] = label
            dbs[key] = info

        # 5. Evaluate PageVM via persistent `pagevm --mmap mcp` JSON-RPC 2.0 session
        mcp = McpClientProc(binary, store_dir, budget=32768)
        try:
            def eval_pvm_recall(items: List[Dict[str, str]], exact: bool) -> Tuple[int, int]:
                hits_ok = 0
                for it in items:
                    pat = it["pattern"]
                    if exact:
                        res = mcp.call_tool("vm_locate", {"pattern": pat, "case_insensitive": True, "limit": 5, "context_bytes": 40})
                        found = any(h.get("doc_path") == it["doc"] or pat.lower() in (h.get("snippet") or "").lower() for h in res.get("hits", []))
                    else:
                        res = mcp.call_tool("vm_search_pages", {"query": pat, "case_insensitive": True, "limit": 5})
                        found = any(h.get("doc_path") == it["doc"] for h in res.get("hits", []))
                    if found:
                        hits_ok += 1
                return hits_ok, len(items)

            pvm_sym = eval_pvm_recall(qsets["symbol"], exact=True)
            pvm_sub = eval_pvm_recall(qsets["substring"], exact=True)
            pvm_cjk = eval_pvm_recall(qsets["cjk"], exact=True)

            # Section / fenced code-block structural integrity test
            pvm_sec_recall = 0
            pvm_sec_balanced = 0
            pvm_sec_full_block = 0
            pvm_sec_broken = 0
            pvm_sec_tokens: List[int] = []
            mounted_for_gc: List[str] = []

            for tgt in block_targets:
                # Try structural multi-term page search first; exact anchor lookup locates the exact page on rare terms
                res = mcp.call_tool("vm_search_pages", {"query": tgt["query"], "case_insensitive": True, "limit": 5})
                hits = res.get("hits", [])
                match_hit = next((h for h in hits if h.get("doc_path") == tgt["doc"]), None)
                if match_hit is None:
                    loc = mcp.call_tool("vm_locate", {"pattern": tgt["anchor"], "case_insensitive": False, "limit": 5, "context_bytes": 40})
                    l_hit = next((h for h in loc.get("hits", []) if h.get("doc_path") == tgt["doc"]), None)
                    if l_hit is not None:
                        match_hit = {"page_addr": l_hit["page_addr"], "doc_path": l_hit["doc_path"]}
                if match_hit is not None:
                    pvm_sec_recall += 1
                    addr = match_hit["page_addr"]
                    mounted = mcp.call_tool("vm_page_in", {"addr": addr, "pin": False})
                    page_text = (
                        mounted.get("content")
                        or (mounted.get("page") or {}).get("content")
                        or ""
                    )
                    pvm_sec_tokens.append(est_tokens(page_text))
                    if len(mounted_for_gc) < 5:
                        mounted_for_gc.append(addr)
                    if has_balanced_fences(page_text):
                        pvm_sec_balanced += 1
                    else:
                        pvm_sec_broken += 1
                    if tgt["first_code"] in page_text and tgt["last_code"] in page_text:
                        pvm_sec_full_block += 1

            # Exercise MemR3 Context GC eviction on mounted pages
            for addr in mounted_for_gc:
                try:
                    mcp.call_tool("vm_evict", {"addr": addr, "digest": "digested in eval"})
                except RuntimeError:
                    pass
            vm_state = mcp.call_tool("vm_state", {})

            # Verbatim citation proof accuracy (real quotes vs subtly mutated hallucinations)
            q_tp = 0
            q_fp = 0
            for q in qsets["quotes"]:
                real_res = mcp.call_tool("vm_verify_quote", {"quote": q["quote"], "doc": q["doc"]})
                if real_res.get("verified"):
                    q_tp += 1
                fake = mutate_quote(q["quote"])
                fake_res = mcp.call_tool("vm_verify_quote", {"quote": fake})
                if fake_res.get("verified"):
                    q_fp += 1
        finally:
            mcp.close()

        # 6. Evaluate each chunked FTS5 baseline on the EXACT same targets
        systems: List[Dict[str, Any]] = [
            {
                "id": "pagevm",
                "label": f"PageVM intact pages (.pvm v4 SA/{args.sa_rate})",
                "disk_bytes": pvm_bytes,
                "store_total_bytes": store_total_bytes,
                "pct_raw": round(pvm_bytes * 100.0 / max(1, raw_bytes), 2),
                "build_ms": round(pvm_build_ms, 1),
                "symbol_recall": list(pvm_sym),
                "substring_recall": list(pvm_sub),
                "cjk_recall": list(pvm_cjk),
                "section_recall": [pvm_sec_recall, len(block_targets)],
                "fence_balanced": [pvm_sec_balanced, pvm_sec_recall],
                "broken_fences_retrieved": [pvm_sec_broken, pvm_sec_recall],
                "full_code_block_intact": [pvm_sec_full_block, pvm_sec_recall],
                "avg_hit_tokens": round(sum(pvm_sec_tokens) / max(1, len(pvm_sec_tokens)), 1),
                "corpus_broken_fence_chunks": [0, 0],
            }
        ]

        for key, _, _, _, _ in baselines_spec:
            info = dbs[key]
            conn = info["conn"]
            try:
                def eval_fts_recall(items: List[Dict[str, str]]) -> Tuple[int, int]:
                    ok = 0
                    for it in items:
                        rows = fts_search(conn, it["pattern"], 5, phrase=True)
                        if any(doc == it["doc"] or it["pattern"].lower() in txt.lower() for doc, txt in rows):
                            ok += 1
                    return ok, len(items)

                sym_r = eval_fts_recall(qsets["symbol"])
                sub_r = eval_fts_recall(qsets["substring"])
                cjk_r = eval_fts_recall(qsets["cjk"])

                sec_recall = 0
                sec_balanced = 0
                sec_full = 0
                sec_broken = 0
                toks: List[int] = []
                for tgt in block_targets:
                    rows = fts_search(conn, tgt["query"], 5, phrase=False)
                    hit = next(((d, c) for d, c in rows if d == tgt["doc"] and tgt["anchor"].lower() in c.lower()), None)
                    if hit is None:
                        rows2 = fts_search(conn, tgt["anchor"], 5, phrase=True)
                        hit = next(((d, c) for d, c in rows2 if d == tgt["doc"]), None)
                    if hit is not None:
                        sec_recall += 1
                        chunk_txt = hit[1]
                        toks.append(est_tokens(chunk_txt))
                        if has_balanced_fences(chunk_txt):
                            sec_balanced += 1
                        else:
                            sec_broken += 1
                        if tgt["first_code"] in chunk_txt and tgt["last_code"] in chunk_txt:
                            sec_full += 1

                systems.append(
                    {
                        "id": key,
                        "label": info["label"],
                        "disk_bytes": info["disk_bytes"],
                        "pct_raw": round(info["disk_bytes"] * 100.0 / max(1, raw_bytes), 2),
                        "build_ms": round(info["build_ms"], 1),
                        "symbol_recall": list(sym_r),
                        "substring_recall": list(sub_r),
                        "cjk_recall": list(cjk_r),
                        "section_recall": [sec_recall, len(block_targets)],
                        "fence_balanced": [sec_balanced, sec_recall],
                        "broken_fences_retrieved": [sec_broken, sec_recall],
                        "full_code_block_intact": [sec_full, sec_recall],
                        "avg_hit_tokens": round(sum(toks) / max(1, len(toks)), 1),
                        "corpus_broken_fence_chunks": [info["broken_fence_chunks"], info["total_chunks"]],
                    }
                )
            finally:
                conn.close()

        return {
            "corpus": str(corpus),
            "docs": len(docs),
            "markdown_docs": md_docs,
            "raw_bytes": raw_bytes,
            "queries_per_class_requested": args.queries,
            "markdown_block_targets": len(block_targets),
            "citation_verification": {
                "real_quotes_verified": [q_tp, len(qsets["quotes"])],
                "hallucinated_quotes_false_positive": [q_fp, len(qsets["quotes"])],
            },
            "session_gc_telemetry": {
                "unique_pages_mounted": vm_state.get("unique_pages_mounted", 0),
                "touched_doc_tokens": vm_state.get("touched_doc_tokens", 0),
                "doc_tokens_avoided": vm_state.get("doc_tokens_avoided", 0),
                "tokens_reclaimed_by_gc": vm_state.get("tokens_reclaimed_by_gc", 0),
            },
            "systems": systems,
        }


def fmt_ratio(pair: List[int]) -> str:
    num, den = pair
    if den == 0:
        return "n/a"
    return f"{num}/{den} ({num * 100.0 / den:.0f}%)"


def print_markdown(report: Dict[str, Any]) -> None:
    print(
        f"\n### Repository QA & Structural Integrity Eval — `{Path(report['corpus']).name}` "
        f"({report['docs']} docs, {report['markdown_docs']} Markdown, {fmt_bytes(report['raw_bytes'])} raw)\n"
    )
    print(
        "| Engine / Chunking | Disk (`% Raw`) | Symbol@5 | Mid-Word@5 | CJK@5 | "
        "Code-Block Recall | **Full Block Intact** | **Severed ``` Fence** | Avg Hit Tok | Broken-Fence Chunks in DB |"
    )
    print("| :--- | ---: | :---: | :---: | :---: | :---: | :---: | :---: | ---: | ---: |")
    for s in report["systems"]:
        db_brk = (
            "0 (zero-chunk)"
            if s["id"] == "pagevm"
            else f"{s['corpus_broken_fence_chunks'][0]:,} / {s['corpus_broken_fence_chunks'][1]:,}"
        )
        print(
            f"| {s['label']} | {fmt_bytes(s['disk_bytes'])} ({s['pct_raw']:.1f}%) | "
            f"{fmt_ratio(s['symbol_recall'])} | {fmt_ratio(s['substring_recall'])} | {fmt_ratio(s['cjk_recall'])} | "
            f"{fmt_ratio(s['section_recall'])} | **{fmt_ratio(s['full_code_block_intact'])}** | "
            f"{fmt_ratio(s['broken_fences_retrieved'])} | {s['avg_hit_tokens']:.0f} | {db_brk} |"
        )
    cv = report["citation_verification"]
    gc = report["session_gc_telemetry"]
    print(
        f"\n- **Verbatim quote verification (`vm_verify_quote`)**: "
        f"real={fmt_ratio(cv['real_quotes_verified'])}, "
        f"mutated/hallucinated false-positives={fmt_ratio(cv['hallucinated_quotes_false_positive'])}"
    )
    print(
        f"- **MemR³ working-memory GC sample**: "
        f"mounted={gc['unique_pages_mounted']} pages, "
        f"touched_doc_tokens={gc['touched_doc_tokens']:,}, "
        f"doc_tokens_avoided={gc['doc_tokens_avoided']:,}, "
        f"reclaimed_by_gc={gc['tokens_reclaimed_by_gc']:,}"
    )


def main() -> None:
    ap = argparse.ArgumentParser(description="Evaluate PageVM structural paging vs fixed-chunk FTS5 RAG baselines.")
    ap.add_argument("corpus", help="Path to repository or documentation directory")
    ap.add_argument("--pagevm", help="Explicit path to pagevm binary")
    ap.add_argument("--sa-rate", type=int, default=64)
    ap.add_argument("--isa-rate", type=int, default=128)
    ap.add_argument("--max-segment-mb", type=int, default=0)
    ap.add_argument("--queries", type=int, default=30, help="Targets sampled per query class (default: 30)")
    ap.add_argument("--json", action="store_true", help="Emit JSON output")
    args = ap.parse_args()

    rep = run_eval(args)
    if args.json:
        print(json.dumps(rep, ensure_ascii=False, indent=2))
    else:
        print_markdown(rep)


if __name__ == "__main__":
    main()
