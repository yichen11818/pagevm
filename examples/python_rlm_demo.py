"""Quick end-to-end demo of PageVM + Python RLM RecursiveWorkspace (no API key needed)."""

from pathlib import Path
from pagevm import PageVM, RecursiveWorkspace

ROOT = Path(__file__).resolve().parent
SAMPLE_KB = ROOT / "sample_kb"
STORE = ROOT / ".demo_pagevm"


def main() -> None:
    vm = PageVM(store=STORE)
    report = vm.index(SAMPLE_KB)
    stats = report["stats"]

    print("=== 1. Zero-Chunk / Zero-Vector FM-Index Built ===")
    print(f"Docs: {stats['live_docs']} | Pages: {stats['total_pages']}")
    print(
        f"Raw: {stats['live_raw_bytes']} B -> .pvm: {stats['total_pvm_bytes']} B "
        f"({stats['compression_ratio'] * 100:.1f}% of raw, zero raw text copy)"
    )

    print("\n=== 2. Exact O(|pattern|) Substring & CJK Lookups ===")
    for pat in ("ERR_REFRESH_REUSE_4019", "ERR_RATE_LIMIT_4291", "15 分钟"):
        print(f"  count({pat!r}) = {vm.count(pat)}")

    print("\n=== 3. Zero-Vector Structural Page Ranking ===")
    hits = vm.search_pages("Ed25519 access token TTL", limit=3)
    for h in hits:
        print(f"  [{h['score']}] {h['page_addr']} ({h['title']}) L{h['line_start']}-L{h['line_end']}")

    print("\n=== 4. MemR3 Working Memory + Verbatim FM-Index Quote Proof ===")
    ws = RecursiveWorkspace(vm, budget_tokens=2048)
    ws.page_in(hits[0]["page_addr"])
    ok = ws.record_claim("v2 TTL is 15 minutes", "15 minutes")
    fake = ws.record_claim("v2 TTL is 99 minutes", "99 minutes")
    print(f"  Real quote verified?       {ok.verified}")
    print(f"  Hallucinated quote valid?  {fake.verified}")
    ws.evict(hits[0]["page_addr"], digest="TTL recorded")
    print(f"  RAM after Context GC:      {ws.used_tokens()} tokens | stubs: {ws.evicted_stubs}")

    print("\n=== 5. Sleep-Time Compaction, LCP Dupes & Living Wiki ===")
    sleep_rep = vm.sleep(min_dupe_len=100, wiki=True)
    print(
        f"  Dupes: {sleep_rep['duplicate_blocks_found']} | "
        f"Conflicts/overrides: {sleep_rep['conflicts_detected']} | "
        f"Wiki files: {sleep_rep['wiki_files_written']}"
    )


if __name__ == "__main__":
    main()
