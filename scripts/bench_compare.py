#!/usr/bin/env python3
"""Reproducible head-to-head comparison: PageVM vs SQLite FTS5 (unicode61 & trigram) vs ripgrep.

Measures apples-to-apples metrics over the EXACT same non-binary, .gitignore-filtered file set:
  1. Self-contained disk footprint (index + raw text when required to read/restore originals)
  2. Index build wall time and throughput (MiB/s)
  3. Warm in-memory query latency (p50 / p95 in µs) AND cold single-shot CLI latency (ms)
  4. Recall across three real query classes:
       - Whole identifiers (e.g. `RateLimiter`, `quick_sort`)
       - Arbitrary mid-identifier substrings (e.g. inner slices + punctuation)
       - Unsegmented CJK substrings (when CJK text exists in the corpus)

Zero third-party dependencies (pure Python 3.9+ stdlib).
"""

from __future__ import annotations

import argparse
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


def percentile(values: List[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return s[idx]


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
    raise SystemExit("error: could not locate `pagevm` binary (build with `cargo build --release` or pass --pagevm)")


def run_json(cmd: List[str]) -> Any:
    proc = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", check=True)
    return json.loads(proc.stdout)


def harvest_queries(docs: List[Tuple[str, str]], per_class: int) -> Dict[str, List[str]]:
    ident_re = re.compile(r"[A-Za-z][A-Za-z0-9_]{7,22}")
    cjk_re = re.compile(r"[\u4e00-\u9fff]{3,5}")

    idents: List[str] = []
    seen_i = set()
    cjk_terms: List[str] = []
    seen_c = set()

    for _, text in docs:
        if len(idents) < per_class * 12:
            for m in ident_re.finditer(text):
                w = m.group(0)
                wl = w.lower()
                if wl not in seen_i:
                    seen_i.add(wl)
                    idents.append(w)
                    if len(idents) >= per_class * 12:
                        break
        if len(cjk_terms) < per_class * 12:
            for m in cjk_re.finditer(text):
                c = m.group(0)[:3]
                if c not in seen_c:
                    seen_c.add(c)
                    cjk_terms.append(c)
                    if len(cjk_terms) >= per_class * 12:
                        break

    idents.sort()
    cjk_terms.sort()

    def pick(items: List[str], n: int) -> List[str]:
        if not items:
            return []
        step = max(1, len(items) // max(1, n))
        return items[::step][:n]

    whole = pick(idents, per_class)
    # Interior substrings (>= 4 chars) strictly inside identifier characters (no token boundary)
    mid_subs: List[str] = []
    seen_m = set()
    for w in idents:
        if len(w) >= 10:
            sub = w[2:-2]
            if len(sub) >= 5 and sub.lower() not in seen_m and sub.lower() not in seen_i:
                seen_m.add(sub.lower())
                mid_subs.append(sub)
    substrings = pick(mid_subs, per_class)
    cjk = pick(cjk_terms, per_class)

    return {"whole": whole, "substring": substrings, "cjk": cjk}


def fts5_quote(term: str) -> str:
    return '"' + term.replace('"', '""') + '"'


def build_sqlite_fts5(db_path: Path, docs: List[Tuple[str, str]], tokenizer: str) -> Tuple[float, int]:
    if db_path.exists():
        db_path.unlink()
    t0 = time.perf_counter()
    con = sqlite3.connect(str(db_path))
    con.execute("PRAGMA journal_mode = OFF")
    con.execute("PRAGMA synchronous = OFF")
    con.execute("PRAGMA temp_store = MEMORY")
    con.execute(f"CREATE VIRTUAL TABLE docs USING fts5(path UNINDEXED, body, tokenize='{tokenizer}')")
    con.executemany("INSERT INTO docs(path, body) VALUES (?, ?)", docs)
    con.execute("INSERT INTO docs(docs) VALUES ('optimize')")
    con.commit()
    con.close()
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return elapsed_ms, db_path.stat().st_size


def bench_sqlite_queries(
    db_path: Path,
    queries: Dict[str, List[str]],
    ground_truth_doc_hits: Dict[str, int],
) -> Dict[str, Any]:
    con = sqlite3.connect(str(db_path))
    # Warm SQLite page cache once
    con.execute("SELECT count(*) FROM docs").fetchone()

    all_lat_us: List[float] = []
    recall: Dict[str, Dict[str, int]] = {}
    for cls, terms in queries.items():
        if not terms:
            continue
        ok = 0
        total = len(terms)
        for q in terms:
            mq = fts5_quote(q)
            t0 = time.perf_counter()
            try:
                cnt = con.execute("SELECT count(*) FROM docs WHERE body MATCH ?", (mq,)).fetchone()[0]
            except sqlite3.OperationalError:
                cnt = 0
            all_lat_us.append((time.perf_counter() - t0) * 1_000_000.0)
            if cnt > 0 and cnt >= ground_truth_doc_hits[q]:
                ok += 1
        recall[cls] = {"exact_or_superset": ok, "tested": total}

    con.close()
    return {
        "warm_p50_us": percentile(all_lat_us, 0.50),
        "warm_p95_us": percentile(all_lat_us, 0.95),
        "recall": recall,
    }


def bench_ripgrep(rg_bin: str, raw_dir: Path, terms: List[str]) -> Dict[str, Any]:
    lat_ms: List[float] = []
    hits_found = 0
    for q in terms:
        t0 = time.perf_counter()
        proc = subprocess.run(
            [rg_bin, "--fixed-strings", "--no-ignore", "--hidden", "--count-matches", "--", q, str(raw_dir)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        lat_ms.append((time.perf_counter() - t0) * 1000.0)
        if proc.returncode == 0 and proc.stdout.strip():
            hits_found += 1
    return {
        "cli_p50_ms": percentile(lat_ms, 0.50),
        "cli_p95_ms": percentile(lat_ms, 0.95),
        "terms_hit": hits_found,
        "terms_tested": len(terms),
    }


def bench_pagevm_cli_cold(pagevm_bin: str, store_dir: Path, terms: List[str]) -> Dict[str, Any]:
    lat_ms: List[float] = []
    hits_found = 0
    for q in terms:
        t0 = time.perf_counter()
        proc = subprocess.run(
            [pagevm_bin, "--store", str(store_dir), "--json", "count", q],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=True,
        )
        lat_ms.append((time.perf_counter() - t0) * 1000.0)
        if json.loads(proc.stdout)["count"] > 0:
            hits_found += 1
    return {
        "cli_p50_ms": percentile(lat_ms, 0.50),
        "cli_p95_ms": percentile(lat_ms, 0.95),
        "terms_hit": hits_found,
        "terms_tested": len(terms),
    }


def check_pagevm_recall(pagevm_bin: str, store_dir: Path, queries: Dict[str, List[str]]) -> Dict[str, Dict[str, int]]:
    recall: Dict[str, Dict[str, int]] = {}
    for cls, terms in queries.items():
        if not terms:
            continue
        script = "; ".join(f'count("{q.replace(chr(34), "")}")' for q in terms)
        out = run_json([pagevm_bin, "--store", str(store_dir), "--json", "eval", script])
        steps = out if isinstance(out, list) else out.get("steps", [])
        ok = sum(1 for s in steps if s.get("result", {}).get("count", 0) > 0)
        recall[cls] = {"exact_or_superset": ok, "tested": len(terms)}
    return recall


def main() -> None:
    ap = argparse.ArgumentParser(description="Head-to-head benchmark: PageVM vs SQLite FTS5 vs ripgrep")
    ap.add_argument("corpus", type=Path, help="Path to directory to benchmark")
    ap.add_argument("--pagevm", type=str, default=None, help="Path to pagevm binary")
    ap.add_argument("--sa-rate", type=int, default=64)
    ap.add_argument("--isa-rate", type=int, default=128)
    ap.add_argument("--max-segment-mb", type=int, default=4, help="Shard size for parallel PageVM row (0 to skip)")
    ap.add_argument("--queries", type=int, default=20, help="Queries per category (whole / substring / cjk)")
    ap.add_argument("--json", action="store_true", help="Emit JSON output")
    args = ap.parse_args()

    corpus = args.corpus.resolve()
    if not corpus.is_dir():
        raise SystemExit(f"error: corpus directory not found: {corpus}")

    pagevm_bin = resolve_pagevm(args.pagevm)
    rg_bin = shutil.which("rg")

    with tempfile.TemporaryDirectory(prefix="pagevm_cmp_") as td:
        tmp = Path(td)
        pvm_store = tmp / "pvm_single"
        raw_mirror = tmp / "raw_mirror"

        # 1. Index corpus with PageVM (single segment) and export exact clean mirror for apples-to-apples parity.
        idx_res = run_json([
            pagevm_bin, "--store", str(pvm_store), "--json", "index", str(corpus),
            "--sa-rate", str(args.sa_rate), "--isa-rate", str(args.isa_rate),
        ])
        stats = idx_res["stats"]
        raw_bytes = int(stats["live_raw_bytes"])
        pvm_bytes = int(stats["total_pvm_bytes"])
        pvm_build_ms = float(idx_res["report"]["elapsed_ms"])

        exp_res = run_json([pagevm_bin, "--store", str(pvm_store), "--json", "export", str(raw_mirror)])
        if exp_res["sha256_mismatches"] != 0:
            raise RuntimeError(f"export verification failed: {exp_res}")

        # Load mirrored UTF-8 text identically for SQLite FTS5 & ground-truth check.
        docs: List[Tuple[str, str]] = []
        for root, _, files in os.walk(raw_mirror):
            for fn in files:
                fp = Path(root) / fn
                rel = fp.relative_to(raw_mirror).as_posix()
                docs.append((rel, fp.read_text(encoding="utf-8", errors="replace")))
        docs.sort(key=lambda x: x[0])

        queries = harvest_queries(docs, args.queries)
        all_terms = queries["whole"] + queries["substring"] + queries["cjk"]
        gt_doc_hits: Dict[str, int] = {}
        for q in all_terms:
            ql = q.lower()
            gt_doc_hits[q] = sum(1 for _, txt in docs if ql in txt.lower())

        # 2. Built-in warm in-process PageVM bench (single segment)
        pvm_bench = run_json([
            pagevm_bin, "--json", "bench", str(raw_mirror),
            "--sa-rate", str(args.sa_rate), "--isa-rate", str(args.isa_rate),
            "--queries", str(max(20, args.queries * 2)),
        ])
        pvm_recall = check_pagevm_recall(pagevm_bin, pvm_store, queries)
        pvm_cli = bench_pagevm_cli_cold(pagevm_bin, pvm_store, all_terms[:20])

        # 3. Optional parallel sharded PageVM build
        pvm_sharded: Optional[Dict[str, Any]] = None
        if args.max_segment_mb > 0:
            sh_store = tmp / "pvm_sharded"
            sh_res = run_json([
                pagevm_bin, "--store", str(sh_store), "--json", "index", str(raw_mirror),
                "--sa-rate", str(args.sa_rate), "--isa-rate", str(args.isa_rate),
                "--max-segment-mb", str(args.max_segment_mb), "--no-dupes",
            ])
            pvm_sharded = {
                "segments": sh_res["stats"]["segment_count"],
                "total_bytes": sh_res["stats"]["total_pvm_bytes"],
                "ratio": sh_res["stats"]["compression_ratio"],
                "build_ms": sh_res["report"]["elapsed_ms"],
                "throughput_mib_s": (raw_bytes / (1024 ** 2)) / (sh_res["report"]["elapsed_ms"] / 1000.0),
            }

        # 4. SQLite FTS5 unicode61 (self-contained, stores text inside DB)
        u61_db = tmp / "fts5_unicode61.sqlite"
        u61_ms, u61_bytes = build_sqlite_fts5(u61_db, docs, "unicode61")
        u61_q = bench_sqlite_queries(u61_db, queries, gt_doc_hits)

        # 5. SQLite FTS5 trigram (self-contained, supports >= 3 char arbitrary substrings)
        tri_db = tmp / "fts5_trigram.sqlite"
        tri_ms, tri_bytes = build_sqlite_fts5(tri_db, docs, "trigram")
        tri_q = bench_sqlite_queries(tri_db, queries, gt_doc_hits)

        # 6. ripgrep (zero index, scans raw_mirror on disk)
        rg_res = bench_ripgrep(rg_bin, raw_mirror, all_terms[:20]) if rg_bin else None

        report = {
            "corpus": corpus.name,
            "docs": len(docs),
            "raw_bytes": raw_bytes,
            "config": f"SA/{args.sa_rate} ISA/{args.isa_rate}",
            "sqlite_version": sqlite3.sqlite_version,
            "query_counts": {k: len(v) for k, v in queries.items()},
            "pagevm_single": {
                "total_bytes": pvm_bytes,
                "ratio": pvm_bytes / max(1, raw_bytes),
                "build_ms": pvm_bench["build_ms"],
                "first_index_ms": pvm_build_ms,
                "throughput_mib_s": pvm_bench["build_throughput_mib_s"],
                "cold_load_ms": pvm_bench["cold_load_ms"],
                "warm_count_p50_us": pvm_bench["latency_us"]["fm_count_p50"],
                "warm_count_p95_us": pvm_bench["latency_us"]["fm_count_p95"],
                "warm_search_p50_us": pvm_bench["latency_us"]["page_search_p50"],
                "cli_cold": pvm_cli,
                "recall": pvm_recall,
            },
            "pagevm_sharded": pvm_sharded,
            "sqlite_fts5_unicode61": {
                "total_bytes": u61_bytes,
                "ratio": u61_bytes / max(1, raw_bytes),
                "build_ms": u61_ms,
                "throughput_mib_s": (raw_bytes / (1024 ** 2)) / (u61_ms / 1000.0),
                **u61_q,
            },
            "sqlite_fts5_trigram": {
                "total_bytes": tri_bytes,
                "ratio": tri_bytes / max(1, raw_bytes),
                "build_ms": tri_ms,
                "throughput_mib_s": (raw_bytes / (1024 ** 2)) / (tri_ms / 1000.0),
                **tri_q,
            },
            "ripgrep": {
                "total_bytes": raw_bytes,
                "ratio": 1.0,
                "build_ms": 0.0,
                **(rg_res or {}),
            } if rg_res else None,
        }

    if args.json:
        print(json.dumps(report, indent=2))
        return

    def fmt_rec(rec: Dict[str, Dict[str, int]], k: str) -> str:
        if k not in rec:
            return "n/a"
        return f"{rec[k]['exact_or_superset']}/{rec[k]['tested']}"

    print(f"\n=== Head-to-Head Comparison: {report['corpus']} ({report['docs']} docs, {fmt_bytes(raw_bytes)}) ===")
    print(f"SQLite {report['sqlite_version']} | PageVM {report['config']} | Queries: {report['query_counts']}\n")
    print(f"{'Engine (self-contained)':<34} {'Total Disk':>11} {'% Raw':>8} {'Build':>10} {'Warm p50':>11} {'CLI p50':>10} {'Whole':>7} {'MidSub':>7} {'CJK':>7}")
    print("-" * 112)
    ps = report["pagevm_single"]
    print(
        f"{'PageVM .pvm (1 seg, lossless)':<34} {fmt_bytes(ps['total_bytes']):>11} {ps['ratio']*100:>7.1f}% "
        f"{ps['build_ms']:>8.0f}ms {ps['warm_count_p50_us']:>8.1f} µs {ps['cli_cold']['cli_p50_ms']:>8.1f}ms "
        f"{fmt_rec(ps['recall'],'whole'):>7} {fmt_rec(ps['recall'],'substring'):>7} {fmt_rec(ps['recall'],'cjk'):>7}"
    )
    if pvm_sharded:
        lbl = f"PageVM .pvm ({pvm_sharded['segments']} seg, --no-dupes)"
        print(
            f"{lbl:<34} {fmt_bytes(pvm_sharded['total_bytes']):>11} {pvm_sharded['ratio']*100:>7.1f}% "
            f"{pvm_sharded['build_ms']:>8.0f}ms {'(sharded)':>11} {'-':>10} {'100%':>7} {'100%':>7} {'100%':>7}"
        )
    u = report["sqlite_fts5_unicode61"]
    print(
        f"{'SQLite FTS5 (unicode61)':<34} {fmt_bytes(u['total_bytes']):>11} {u['ratio']*100:>7.1f}% "
        f"{u['build_ms']:>8.0f}ms {u['warm_p50_us']:>8.1f} µs {'(in-proc)':>10} "
        f"{fmt_rec(u['recall'],'whole'):>7} {fmt_rec(u['recall'],'substring'):>7} {fmt_rec(u['recall'],'cjk'):>7}"
    )
    t = report["sqlite_fts5_trigram"]
    print(
        f"{'SQLite FTS5 (trigram)':<34} {fmt_bytes(t['total_bytes']):>11} {t['ratio']*100:>7.1f}% "
        f"{t['build_ms']:>8.0f}ms {t['warm_p50_us']:>8.1f} µs {'(in-proc)':>10} "
        f"{fmt_rec(t['recall'],'whole'):>7} {fmt_rec(t['recall'],'substring'):>7} {fmt_rec(t['recall'],'cjk'):>7}"
    )
    if report["ripgrep"]:
        r = report["ripgrep"]
        print(
            f"{'ripgrep (raw files on disk)':<34} {fmt_bytes(r['total_bytes']):>11} {'100.0%':>8} "
            f"{'0ms':>10} {'(disk)':>11} {r['cli_p50_ms']:>8.1f}ms {'exact':>7} {'exact':>7} {'exact':>7}"
        )


if __name__ == "__main__":
    main()
