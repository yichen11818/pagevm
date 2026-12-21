use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use pagevm::engine::agent::build_offline_pack;
use pagevm::engine::rlm::eval_script;
use pagevm::engine::sleep::{run_sleep, SleepOptions};
use pagevm::engine::{GapStatus, VirtualMemorySession};
use pagevm::mmu::{IndexOptions, VmStore};
use pagevm::server::mcp::handle_jsonrpc_message;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("pagevm_it_{}_{}_{}", tag, std::process::id(), id));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_store_incremental_lsm_compact_and_lossless_reconstruction() {
    let src = temp_dir("src");
    let store_dir = temp_dir("store");

    let shared_license = "// Copyright 2026 PageVM Contributors. Licensed under the MIT License.\n// Permission is hereby granted, free of charge, to any person obtaining a copy of this software.\n";

    let policy_v1 = "---\ntitle: Expense Policy\nversion: 1.0\ndate: 2024-01-15\nstatus: deprecated\ntags: [finance, policy]\n---\n\n# Expense Policy\n\n## Meals\nDaily meal cap is $50.\n\n## Travel\nEconomy flights only.\n".to_string();
    let policy_v2 = "---\ntitle: Expense Policy\nversion: 2.0\ndate: 2026-03-01\nsupersedes: policy_v1.md\ntags: [finance, policy]\n---\n\n# Expense Policy\n\nSee older record in [v1](policy_v1.md).\n\n## Meals\nDaily meal cap is $85 effective 2026.\n\n## 中文说明\n差旅报销需要在返回后 14 个工作日内提交发票。\n".to_string();
    let code_rs = format!(
        "{shared_license}\npub struct Pager {{\n    pub budget: u32,\n}}\n\nimpl Pager {{\n    pub fn evict_lru(&mut self) -> bool {{\n        true\n    }}\n}}\n"
    );
    let code2_rs = format!(
        "{shared_license}\npub fn boot_kernel() -> &'static str {{\n    \"PAGEVM_OK\"\n}}\n"
    );

    fs::write(src.join("policy_v1.md"), &policy_v1).unwrap();
    fs::write(src.join("policy_v2.md"), &policy_v2).unwrap();
    fs::write(src.join("pager.rs"), &code_rs).unwrap();
    fs::write(src.join("boot.rs"), &code2_rs).unwrap();
    // Write a binary file to verify skipping
    fs::write(src.join("blob.bin"), [0u8, 159, 146, 150, 0, 255]).unwrap();

    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();
    let rep = store.index_path(&src, &IndexOptions::default()).unwrap();
    assert_eq!(rep.added, 4);
    assert_eq!(rep.skipped_binary, 1);

    // Re-index unchanged -> 0 new segments
    let rep2 = store.index_path(&src, &IndexOptions::default()).unwrap();
    assert_eq!(rep2.unchanged, 4);
    assert_eq!(rep2.added, 0);
    assert_eq!(store.stats().segment_count, 1);

    // Update one file -> delta segment + 1 tombstone
    let policy_v2_upd = policy_v2.replace("$85", "$95");
    fs::write(src.join("policy_v2.md"), &policy_v2_upd).unwrap();
    let rep3 = store.index_path(&src, &IndexOptions::default()).unwrap();
    assert_eq!(rep3.updated, 1);
    assert_eq!(store.stats().segment_count, 2);
    assert_eq!(store.stats().tombstoned_docs, 1);
    assert_eq!(store.count("$85", false), 0); // old version tombstoned!
    assert_eq!(store.count("$95", false), 1);

    // Delete original source dir to PROVE compaction reconstructs straight from compressed .pvm!
    fs::remove_dir_all(&src).unwrap();

    let sleep_rep = run_sleep(
        &mut store,
        &SleepOptions {
            compact: true,
            min_dupe_len: 80,
            export_wiki: true,
            summarize_with_llm: false,
            max_llm_pages: 0,
        },
        None,
    )
    .unwrap();
    assert_eq!(sleep_rep.compacted_segments, 2);
    assert_eq!(store.stats().segment_count, 1);
    assert_eq!(store.stats().tombstoned_docs, 0);
    assert!(
        sleep_rep.duplicate_blocks_found >= 1,
        "should detect shared license header via LCP"
    );
    assert!(
        sleep_rep.conflicts_detected >= 2,
        "should detect supersedes, deprecated, title collision"
    );
    assert!(store_dir.join("wiki/INDEX.md").exists());

    // Exact lossless doc read after compaction
    assert_eq!(store.read_doc("policy_v2.md").unwrap(), policy_v2_upd);
    assert_eq!(store.read_doc("pager.rs").unwrap(), code_rs);

    // CJK structural page search
    let cjk_hits = store.search_pages("差旅报销 发票", true, 5);
    assert!(!cjk_hits.is_empty());
    assert_eq!(cjk_hits[0].doc_path, "policy_v2.md");
    assert_eq!(cjk_hits[0].title, "中文说明");

    // Backlinks
    let links = store.links("policy_v1.md").unwrap();
    assert!(links
        .incoming
        .iter()
        .any(|r| r.source_doc == "policy_v2.md"));

    // Regex search with literal anchor pre-filtering
    let re_hits = store.regex_search(r"evict_[a-z]+\(", 10, 40).unwrap();
    assert_eq!(re_hits.len(), 1);
    assert_eq!(re_hits[0].doc_path, "pager.rs");

    // Offline evidence pack
    let pack = build_offline_pack(&store, "Daily meal cap effective 2026", 4096);
    assert!(!pack.mounted_pages.is_empty());
    assert!(pack.rendered_context.contains("$95"));

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_memr3_pager_gc_quote_verification_rlm_and_mcp() {
    let store_dir = temp_dir("memr3");
    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();

    let big_sec_a = format!(
        "# Section A\n{}\nKEY_FACT_ALPHA = 42\n",
        "alpha detail line ".repeat(60)
    );
    let big_sec_b = format!(
        "# Section B\n{}\nKEY_FACT_BETA = 99\n",
        "beta detail line ".repeat(60)
    );
    store.upsert_document("a.md", big_sec_a.as_bytes()).unwrap();
    store.upsert_document("b.md", big_sec_b.as_bytes()).unwrap();

    // Small RAM budget forces LRU eviction when paging in b.md after a.md
    let mut vm = VirtualMemorySession::new(350);
    let g = vm.add_gap("What are alpha and beta?".into());
    assert_eq!(g.status, GapStatus::Open);

    let o1 = vm.page_in(&store, "a.md#p0", false).unwrap();
    assert!(!o1.already_resident);

    // Record real verbatim quote -> VERIFIED
    let e_ok = vm.record_evidence(
        &store,
        "Alpha is 42".into(),
        "KEY_FACT_ALPHA = 42".into(),
        Some("a.md"),
    );
    assert!(e_ok.verified_by_fm);

    // Record hallucinated quote -> UNVERIFIED
    let e_bad = vm.record_evidence(
        &store,
        "Alpha is 999".into(),
        "KEY_FACT_ALPHA = 999".into(),
        Some("a.md"),
    );
    assert!(!e_bad.verified_by_fm);

    // Page in b.md -> auto-evicts a.md via LRU keeping retained evidence ID!
    let o2 = vm.page_in(&store, "b.md#p0", false).unwrap();
    assert_eq!(o2.auto_evicted, vec!["a.md#p0".to_string()]);
    let snap = vm.snapshot();
    assert_eq!(snap.evicted_stubs.len(), 1);
    assert!(snap.evicted_stubs[0]
        .retained_evidence_ids
        .contains(&e_ok.id));

    vm.resolve_gap(g.id, "Alpha=42, Beta=99".into(), vec![e_ok.id], false);
    assert_eq!(vm.open_gap_count(), 0);

    // RLM sandboxed script evaluation
    let steps = eval_script(
        &store,
        "count(\"KEY_FACT_ALPHA\"); verify(\"KEY_FACT_BETA = 99\"); search(\"beta detail\", 3)",
    )
    .unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0].result["count"], 1);
    assert_eq!(steps[1].result["verified"], true);

    // MCP JSON-RPC 2.0 handshake + tools/list + tools/call
    let init = handle_jsonrpc_message(
        &mut store,
        &mut vm,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
        }),
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "pagevm");

    // Notification returns None
    let notif = handle_jsonrpc_message(
        &mut store,
        &mut vm,
        &json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }),
    );
    assert!(notif.is_none());

    let list = handle_jsonrpc_message(
        &mut store,
        &mut vm,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/list"
        }),
    )
    .unwrap();
    assert!(list["result"]["tools"].as_array().unwrap().len() >= 15);

    let call = handle_jsonrpc_message(
        &mut store,
        &mut vm,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "vm_verify_quote", "arguments": { "quote": "KEY_FACT_ALPHA = 42" } }
        }),
    )
    .unwrap();
    assert_eq!(call["result"]["isError"], false);
    let verified_payload: serde_json::Value =
        serde_json::from_str(call["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(verified_payload["verified"], true);

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_corrupt_pvm_crc_detected() {
    let store_dir = temp_dir("crc");
    {
        let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();
        store
            .upsert_document("hello.md", b"# Hello\nworld\n")
            .unwrap();
    }
    let seg_path = store_dir.join("seg_000000.pvm");
    let mut bytes = fs::read(&seg_path).unwrap();
    bytes[12] ^= 0xFF; // flip a bit inside payload
    fs::write(&seg_path, &bytes).unwrap();

    let err = VmStore::open(&store_dir)
        .err()
        .expect("expected CRC mismatch");
    assert!(err.to_string().contains("checksum mismatch"), "got: {err}");

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_json_sql_ts_parsers_camelcase_and_parent_rollup() {
    let store_dir = temp_dir("parsers_search");
    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();

    let pkg_json = "{\n  \"name\": \"demo\",\n  \"scripts\": {\n    \"build\": \"vite build\"\n  },\n  \"dependencies\": {\n    \"react\": \"^19.0.0\"\n  }\n}\n";
    let schema_sql = "CREATE TABLE IF NOT EXISTS users (\n  id BIGINT PRIMARY KEY\n);\n\nCREATE OR REPLACE VIEW active_users AS\n  SELECT id FROM users;\n";
    let api_ts = "export const fetchQuota = async (id: string) => {\n  return id;\n};\n\nexport class RateLimiterService {\n  check() { return true; }\n}\n";
    let guide_md = "# Gateway Guide\n\n## Token Signing\nUses Ed25519 asymmetric signatures.\n\n## Replay Protection\nRevokes family_id chain within 500ms.\n";

    store
        .upsert_document("package.json", pkg_json.as_bytes())
        .unwrap();
    store
        .upsert_document("db/schema.sql", schema_sql.as_bytes())
        .unwrap();
    store
        .upsert_document("web/rate_client.ts", api_ts.as_bytes())
        .unwrap();
    store
        .upsert_document("guide.md", guide_md.as_bytes())
        .unwrap();

    let docs = store.live_docs();
    let json_doc = docs.iter().find(|d| d.path == "package.json").unwrap();
    assert!(json_doc.pages.iter().any(|p| p.title == "\"scripts\""));
    assert!(json_doc.pages.iter().any(|p| p.title == "\"dependencies\""));

    let sql_doc = docs.iter().find(|d| d.path == "db/schema.sql").unwrap();
    assert!(sql_doc.pages.iter().any(|p| p.title == "TABLE users"));
    assert!(sql_doc.pages.iter().any(|p| p.title == "VIEW active_users"));

    let ts_doc = docs
        .iter()
        .find(|d| d.path == "web/rate_client.ts")
        .unwrap();
    assert!(ts_doc.pages.iter().any(|p| p.title == "fn fetchQuota"));
    assert!(ts_doc
        .pages
        .iter()
        .any(|p| p.title == "class RateLimiterService"));

    let terms = pagevm::mmu::store::extract_query_terms("RateLimiterService");
    assert!(terms.iter().any(|(t, _, _)| t == "Rate"));
    assert!(terms.iter().any(|(t, _, _)| t == "Limiter"));
    assert!(terms.iter().any(|(t, _, _)| t == "Service"));

    let path_hits = store.search_pages("rate_client", true, 5);
    assert!(path_hits.iter().any(|h| h.doc_path == "web/rate_client.ts"));

    let rollup_hits = store.search_pages("Ed25519 family_id", true, 5);
    assert!(
        rollup_hits
            .iter()
            .any(|h| h.page_addr == "guide.md#p1" && h.matched_terms.len() >= 2),
        "expected parent section guide.md#p1 to aggregate sibling hits: {rollup_hits:?}"
    );

    // Lossless export roundtrip straight from compressed .pvm self-index
    let export_dir = temp_dir("exported");
    let exp = store.export_all(&export_dir, true).unwrap();
    assert_eq!(exp.docs_exported, 4);
    assert_eq!(exp.sha256_verified, 4);
    assert_eq!(exp.sha256_mismatches, 0);
    assert_eq!(
        fs::read_to_string(export_dir.join("db/schema.sql")).unwrap(),
        schema_sql
    );
    assert_eq!(
        fs::read_to_string(export_dir.join("package.json")).unwrap(),
        pkg_json
    );
    let _ = fs::remove_dir_all(&export_dir);

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_parallel_sharded_segments_no_dupes_export_and_compact() {
    let src = temp_dir("shard_src");
    let store_dir = temp_dir("shard_store");
    let export_dir = temp_dir("shard_export");

    let mut originals = Vec::new();
    for i in 0..24 {
        let name = format!("doc_{i:02}.md");
        let body = format!(
            "# Document {i}\n\n## Details\nSHARED_MARKER_TOKEN appears here for doc {i}.\n{}\nUNIQUE_TAG_{i:02}\n",
            format!("Payload line for document {i} testing parallel sharded SA-IS indexing.\n").repeat(20)
        );
        fs::write(src.join(&name), &body).unwrap();
        originals.push((name, body));
    }

    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();
    let opts = IndexOptions {
        sa_rate: 16,
        isa_rate: 32,
        max_segment_bytes: 8 * 1024, // force multiple parallel shards
        detect_dupes_min_len: None,  // --no-dupes mode
        ..IndexOptions::default()
    };
    let rep = store.index_path(&src, &opts).unwrap();
    assert_eq!(rep.added, 24);
    assert!(
        rep.segments_written >= 3,
        "expected >= 3 parallel shards, got {}",
        rep.segments_written
    );
    assert_eq!(store.stats().segment_count, rep.segments_written);
    assert_eq!(store.stats().repeated_blocks, 0);

    // Parallel cold reload from disk
    let mut reloaded = VmStore::open(&store_dir).unwrap();
    assert_eq!(reloaded.stats().segment_count, rep.segments_written);
    assert_eq!(reloaded.count("SHARED_MARKER_TOKEN", false), 24);
    assert_eq!(reloaded.count("UNIQUE_TAG_17", false), 1);

    // Lossless export roundtrip across all shards
    let exp = reloaded.export_all(&export_dir, true).unwrap();
    assert_eq!(exp.docs_exported, 24);
    assert_eq!(exp.sha256_verified, 24);
    assert_eq!(exp.sha256_mismatches, 0);
    for (name, body) in &originals {
        assert_eq!(&fs::read_to_string(export_dir.join(name)).unwrap(), body);
    }

    // Parallel compact merges all shards into 1 lossless segment
    let (old_segs, _, new_bytes) = reloaded.compact(120).unwrap();
    assert_eq!(old_segs, rep.segments_written);
    assert!(new_bytes > 0);
    assert_eq!(reloaded.stats().segment_count, 1);
    assert_eq!(reloaded.count("SHARED_MARKER_TOKEN", false), 24);
    assert_eq!(reloaded.read_doc("doc_05.md").unwrap(), originals[5].1);

    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
    let _ = fs::remove_dir_all(&export_dir);
}

#[test]
fn test_session_token_savings_telemetry_is_honest_and_clamped() {
    let store_dir = temp_dir("savings");
    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();
    let long_doc = format!(
        "# Spec\n\n## Intro\n{}\n\n## Target\nShort key section.\n\n## Appendix\n{}\n",
        "background context sentence ".repeat(60),
        "appendix verbose table row ".repeat(80),
    );
    store
        .upsert_document("spec.md", long_doc.as_bytes())
        .unwrap();
    let full_tok = store.doc_est_tokens("spec.md").unwrap() as u64;
    let doc = store
        .live_docs()
        .into_iter()
        .find(|d| d.path == "spec.md")
        .unwrap()
        .clone();
    let target_page = doc.pages.iter().find(|p| p.title == "Target").unwrap();

    let mut vm = VirtualMemorySession::new(4096);
    vm.page_in(&store, &target_page.addr, false).unwrap();
    let snap1 = vm.snapshot();
    assert_eq!(snap1.touched_doc_tokens, full_tok);
    assert_eq!(snap1.unique_pages_mounted, 1);
    assert_eq!(
        snap1.doc_tokens_avoided,
        full_tok - target_page.est_tokens as u64
    );
    assert!(snap1.doc_tokens_avoided > 200);
    assert_eq!(snap1.tokens_reclaimed_by_gc, 0);

    // Evicting the page records GC reclaimed tokens accurately.
    vm.evict(&target_page.addr, Some("done".into())).unwrap();
    assert_eq!(
        vm.snapshot().tokens_reclaimed_by_gc,
        target_page.est_tokens as u64
    );

    // Mounting full document `#p0` clamps per-doc savings to 0 (no inflation from nested pages).
    vm.page_in(&store, "spec.md#p0", false).unwrap();
    let snap2 = vm.snapshot();
    assert_eq!(snap2.doc_tokens_avoided, 0);
    assert_eq!(snap2.touched_doc_tokens, full_tok);

    // Reset clears telemetry cleanly.
    vm.reset();
    let snap3 = vm.snapshot();
    assert_eq!(snap3.touched_doc_tokens, 0);
    assert_eq!(snap3.doc_tokens_avoided, 0);
    assert_eq!(snap3.tokens_reclaimed_by_gc, 0);

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_watcher_sync_add_modify_and_prune() {
    use pagevm::server::watcher::{sync_if_changed, WatchStatus};

    let src = temp_dir("watch_src");
    let store_dir = temp_dir("watch_store");
    fs::write(src.join("alpha.md"), "# Alpha\nWATCH_TOKEN_V1\n").unwrap();

    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();
    let mut fp = None;
    let mut status = WatchStatus::new(&src, 500);

    let r1 = sync_if_changed(&mut store, &src, &mut fp, &mut status)
        .unwrap()
        .expect("initial sync should report changes");
    assert_eq!(r1.added, 1);
    assert_eq!(status.sync_runs, 1);
    assert_eq!(store.count("WATCH_TOKEN_V1", false), 1);

    // Unchanged directory -> no-op
    let r2 = sync_if_changed(&mut store, &src, &mut fp, &mut status).unwrap();
    assert!(r2.is_none());
    assert_eq!(status.sync_runs, 1);

    // Add beta.md and modify alpha.md (length delta guarantees change even on coarse mtime FS)
    fs::write(
        src.join("alpha.md"),
        "# Alpha\nWATCH_TOKEN_V2_UPDATED_LONGER\n",
    )
    .unwrap();
    fs::write(src.join("beta.md"), "# Beta\nBETA_LIVE_SIGNAL\n").unwrap();
    let r3 = sync_if_changed(&mut store, &src, &mut fp, &mut status)
        .unwrap()
        .expect("modify + add should sync");
    assert_eq!(r3.added, 1);
    assert_eq!(r3.updated, 1);
    assert_eq!(store.count("WATCH_TOKEN_V1", false), 0);
    assert_eq!(store.count("WATCH_TOKEN_V2_UPDATED_LONGER", false), 1);
    assert_eq!(store.count("BETA_LIVE_SIGNAL", false), 1);

    // Delete beta.md -> automatically pruned
    fs::remove_file(src.join("beta.md")).unwrap();
    let r4 = sync_if_changed(&mut store, &src, &mut fp, &mut status)
        .unwrap()
        .expect("delete should prune");
    assert_eq!(r4.pruned, 1);
    assert_eq!(store.count("BETA_LIVE_SIGNAL", false), 0);
    assert_eq!(status.sync_runs, 3);
    assert_eq!(status.files_added, 2);
    assert_eq!(status.files_updated, 1);
    assert_eq!(status.files_pruned, 1);

    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_bidirectional_line_anchors_exact_line_and_col() {
    let store_dir = temp_dir("bidir_lines");
    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();

    // 55 lines spanning 4 sparse 16-line anchor blocks, mixing short lines, long lines (>80 B),
    // CRLF, and CJK UTF-8 so both forward and backward anchor paths and long-line col fallback run.
    let mut body = String::new();
    for line_no in 1..=55u32 {
        let pad = if line_no % 7 == 0 {
            "x".repeat(95)
        } else if line_no % 5 == 0 {
            "中文前缀_".to_string()
        } else {
            "pad_".repeat((line_no % 6) as usize)
        };
        let eol = if line_no % 2 == 0 { "\r\n" } else { "\n" };
        body.push_str(&format!("{pad}MARKER_L{line_no:02}_END{eol}"));
    }
    store.upsert_document("lines.txt", body.as_bytes()).unwrap();

    for line_no in 1..=55u32 {
        let needle = format!("MARKER_L{line_no:02}_END");
        let byte_pos = body.find(&needle).unwrap();
        let expected_col = match body[..byte_pos].rfind('\n') {
            Some(nl) => (byte_pos - nl) as u32,
            None => (byte_pos + 1) as u32,
        };
        let (cnt, hits) = store.locate(&needle, false, 4, 24);
        assert_eq!(cnt, 1, "needle {needle}");
        assert_eq!(hits[0].line, line_no, "line mismatch for {needle}");
        assert_eq!(hits[0].col, expected_col, "col mismatch for {needle}");
    }

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_mmap_zero_copy_v4_compat_v3_verify_and_compact() {
    use pagevm::error::PageVmError;
    use pagevm::mmu::page_table::Segment;
    use pagevm::mmu::OpenOptions;

    let src = temp_dir("mmap_src");
    let store_dir = temp_dir("mmap_store");
    let export_dir = temp_dir("mmap_export");

    let doc_a = format!(
        "# Alpha\n\n## Core\n{}ERR_MMAP_9001 快速排序为什么快\n",
        "virtual memory paging over compressed fm-index self-index\n".repeat(45)
    );
    let doc_b = format!(
        "pub fn verify_mmap() -> usize {{\n    // {}\n    42\n}}\n",
        "rust_zero_copy_marker ".repeat(60)
    );
    fs::write(src.join("alpha.md"), &doc_a).unwrap();
    fs::write(src.join("beta.rs"), &doc_b).unwrap();

    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();
    let opts = IndexOptions {
        sa_rate: 16,
        isa_rate: 32,
        max_segment_bytes: 1500, // force 2 segments
        detect_dupes_min_len: None,
        ..IndexOptions::default()
    };
    let rep = store.index_path(&src, &opts).unwrap();
    assert_eq!(rep.added, 2);
    let seg_file = store_dir.join(&store.manifest().segments[0]);
    drop(store);

    // 1. Open via zero-copy mmap (no CRC) and verify exact query + lossless export parity.
    let mm = VmStore::open_mmap(&store_dir, false).unwrap();
    #[cfg(target_endian = "little")]
    assert!(
        mm.is_mmap_backed(),
        "PVM1 v4 segment should be zero-copy mmap-backed on little-endian hosts"
    );
    assert_eq!(mm.count("ERR_MMAP_9001", false), 1);
    assert_eq!(mm.count("快速排序为什么快", false), 1);
    assert_eq!(mm.count("rust_zero_copy_marker", false), 60);
    assert_eq!(mm.read_doc("alpha.md").unwrap(), doc_a);
    assert_eq!(mm.read_doc("beta.rs").unwrap(), doc_b);
    let exp = mm.export_all(&export_dir, true).unwrap();
    assert_eq!(exp.sha256_verified, 2);
    assert_eq!(exp.sha256_mismatches, 0);
    drop(mm);

    // 2. Fast FM-only count path matches both without and with tombstones.
    assert_eq!(
        VmStore::count_fast(&store_dir, "ERR_MMAP_9001", false, OpenOptions::mmap(false)).unwrap(),
        1
    );
    assert_eq!(
        VmStore::count_fast(&store_dir, "err_mmap_9001", true, OpenOptions::mmap(true)).unwrap(),
        1
    );

    // 3. Legacy PVM1 v3 & v4 files read cleanly via BOTH read_pvm and open_mmap.
    let heap_seg = Segment::read_pvm(fs::File::open(&seg_file).unwrap()).unwrap();
    let heap_meta = heap_seg.materialize_meta();
    let v3_path = store_dir.join("legacy_v3.pvm");
    {
        let mut f = fs::File::create(&v3_path).unwrap();
        Segment::write_pvm_v3(&heap_meta, &heap_seg.fm, &mut f).unwrap();
    }
    let v3_heap = Segment::read_pvm(fs::File::open(&v3_path).unwrap()).unwrap();
    let v3_mm = Segment::open_mmap(&v3_path, true).unwrap();
    assert_eq!(v3_heap.fm.total_len(), v3_mm.fm.total_len());
    assert_eq!(
        v3_heap.fm.extract_range(0, heap_meta.docs[0].byte_len),
        v3_mm.fm.extract_range(0, heap_meta.docs[0].byte_len)
    );
    let v4_path = store_dir.join("legacy_v4.pvm");
    {
        let mut f = fs::File::create(&v4_path).unwrap();
        Segment::write_pvm_v4(&heap_meta, &heap_seg.fm, &mut f).unwrap();
    }
    let v4_mm = Segment::open_mmap(&v4_path, true).unwrap();
    assert_eq!(v4_mm.doc_count(), heap_meta.docs.len());
    assert!(!v4_mm.is_meta_lazy());
    drop(v4_mm);
    drop(v3_mm);
    fs::remove_file(&v3_path).unwrap();

    // 4. Optional trailing CRC32 catches bit flips when verify_crc=true.
    let corrupt_path = store_dir.join("corrupt_crc.pvm");
    let mut raw = fs::read(&seg_file).unwrap();
    let last_body = raw.len() - 5;
    raw[last_body] ^= 0x01;
    fs::write(&corrupt_path, &raw).unwrap();
    let err = Segment::open_mmap(&corrupt_path, true).unwrap_err();
    assert!(matches!(err, PageVmError::ChecksumMismatch { .. }));
    fs::remove_file(&corrupt_path).unwrap();

    // 5. Compact on an mmap-opened store unmaps old segments before deleting files (Windows safe).
    let mut mm_mut = VmStore::open_mmap(&store_dir, true).unwrap();
    let old_names = mm_mut.manifest().segments.clone();
    mm_mut.delete_document("beta.rs").unwrap();
    assert_eq!(
        VmStore::count_fast(
            &store_dir,
            "rust_zero_copy_marker",
            false,
            OpenOptions::mmap(false)
        )
        .unwrap(),
        0
    );
    mm_mut.compact(120).unwrap();
    assert_eq!(mm_mut.stats().segment_count, 1);
    assert_eq!(mm_mut.read_doc("alpha.md").unwrap(), doc_a);
    for old in &old_names {
        assert!(
            !store_dir.join(old).exists(),
            "old mmap segment {old} should be unmapped and removed on compact"
        );
    }
    drop(mm_mut);

    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
    let _ = fs::remove_dir_all(&export_dir);
}

#[test]
fn test_mmap_rejects_corrupt_bitvec_tag_0b11() {
    use pagevm::mmu::page_table::{Segment, PVM_MAGIC};

    let dir = temp_dir("mmap_bad_tag");
    let mut store = VmStore::open_or_create(&dir, 16, 32).unwrap();
    let doc = "alpha beta gamma delta epsilon zeta eta theta ".repeat(120);
    store.upsert_document("d.txt", doc.as_bytes()).unwrap();
    let seg_path = dir.join(&store.manifest().segments[0]);
    drop(store);

    let mut raw = fs::read(&seg_path).unwrap();
    assert_eq!(&raw[0..4], PVM_MAGIC);
    let meta_len = u64::from_le_bytes(raw[28..36].try_into().unwrap()) as usize;
    let fm_start = (44 + meta_len + 7) & !7;
    // FM hdr (12 + 259*4 = 1048) + WT hdr (8) + first node hdr (8) + bitvec hdr (16) = +1080
    // Walk nodes until we find a non-uniform node (num_sb > 0), then corrupt its first tag to 0b11.
    let mut cur = fm_start + 12 + 259 * 4 + 8;
    let mut corrupted = false;
    while cur + 24 < raw.len() - 4 {
        let num_sb = u32::from_le_bytes(raw[cur + 16..cur + 20].try_into().unwrap()) as usize;
        let num_p = u32::from_le_bytes(raw[cur + 20..cur + 24].try_into().unwrap()) as usize;
        if num_sb > 0 {
            // SuperBlock layout: rank_base(4) + payload_base(4) + tags(8)
            raw[cur + 24 + 8] |= 0x03; // inject illegal 0b11 tag
            corrupted = true;
            break;
        }
        cur += 24 + num_p * 8;
    }
    assert!(corrupted, "expected at least one non-uniform wavelet node");
    let bad_path = dir.join("bad_tag.pvm");
    fs::write(&bad_path, &raw).unwrap();
    // Even with verify_crc=false, strict structural validation MUST reject 0b11 tag!
    let res = Segment::open_mmap(&bad_path, false);
    assert!(res.is_err(), "expected 0b11 tag rejection in mmap open");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_setup_merge_backup_vscode_remove_and_doctor() {
    use pagevm::server::setup::{apply_setup, run_doctor, McpClient, SetupOptions};
    use serde_json::Value;

    let root = temp_dir("setup_doctor");
    let proj = root.join("repo");
    let store_dir = proj.join(".pagevm");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("guide.md"),
        "# Guide\n\n## Auth\nToken TTL is 15 minutes (`ERR_AUTH_401`).\n",
    )
    .unwrap();

    // 1. Seed existing Cursor config with an unrelated server and top-level key; verify preservation + .bak.
    let cursor_cfg = proj.join(".cursor").join("mcp.json");
    fs::create_dir_all(cursor_cfg.parent().unwrap()).unwrap();
    let seed =
        r#"{"customFlag": true, "mcpServers": {"other": {"command": "node", "args": ["srv.js"]}}}"#;
    fs::write(&cursor_cfg, seed).unwrap();

    // Dry-run must NOT modify disk or create a backup.
    let dry = apply_setup(&SetupOptions {
        client: McpClient::Cursor,
        project_dir: proj.clone(),
        store_path: None,
        binary: Some("pagevm".into()),
        server_name: "pagevm".into(),
        budget: 16384,
        use_mmap: true,
        watch: true,
        config_path: None,
        dry_run: true,
        remove: false,
    })
    .unwrap();
    assert!(!dry.written);
    assert_eq!(dry.action, "added");
    assert_eq!(fs::read_to_string(&cursor_cfg).unwrap(), seed);

    // Real write merges cleanly and creates .bak.
    let rep = apply_setup(&SetupOptions {
        client: McpClient::Cursor,
        project_dir: proj.clone(),
        store_path: None,
        binary: Some("pagevm".into()),
        server_name: "pagevm".into(),
        budget: 12000,
        use_mmap: true,
        watch: true,
        config_path: None,
        dry_run: false,
        remove: false,
    })
    .unwrap();
    assert!(rep.written);
    assert_eq!(rep.action, "added");
    let bak_path = rep.backup_path.as_deref().expect("backup path expected");
    assert_eq!(fs::read_to_string(bak_path).unwrap(), seed);

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&cursor_cfg).unwrap()).unwrap();
    assert_eq!(parsed["customFlag"], true);
    assert_eq!(parsed["mcpServers"]["other"]["command"], "node");
    assert_eq!(parsed["mcpServers"]["pagevm"]["command"], "pagevm");
    let args = parsed["mcpServers"]["pagevm"]["args"].as_array().unwrap();
    assert!(args.iter().any(|v| v == "--mmap"));
    assert!(args.iter().any(|v| v == "--watch"));
    assert!(args.iter().any(|v| v == "12000"));

    // Idempotent re-run reports unchanged and skips rewrite.
    let rep2 = apply_setup(&SetupOptions {
        client: McpClient::Cursor,
        project_dir: proj.clone(),
        store_path: None,
        binary: Some("pagevm".into()),
        server_name: "pagevm".into(),
        budget: 12000,
        use_mmap: true,
        watch: true,
        config_path: None,
        dry_run: false,
        remove: false,
    })
    .unwrap();
    assert!(!rep2.written);
    assert_eq!(rep2.action, "unchanged");

    // 2. VS Code uses top-level `servers` and `"type": "stdio"`.
    let vsc = apply_setup(&SetupOptions {
        client: McpClient::Vscode,
        project_dir: proj.clone(),
        store_path: None,
        binary: Some("pagevm".into()),
        server_name: "pagevm".into(),
        budget: 8192,
        use_mmap: false,
        watch: false,
        config_path: None,
        dry_run: false,
        remove: false,
    })
    .unwrap();
    assert!(vsc.written);
    let vsc_json: Value =
        serde_json::from_str(&fs::read_to_string(proj.join(".vscode").join("mcp.json")).unwrap())
            .unwrap();
    assert_eq!(vsc_json["servers"]["pagevm"]["type"], "stdio");
    let vsc_args = vsc_json["servers"]["pagevm"]["args"].as_array().unwrap();
    assert!(!vsc_args.iter().any(|v| v == "--mmap"));
    assert!(!vsc_args.iter().any(|v| v == "--watch"));

    // 3. Corrupt JSON file must be rejected instead of overwritten.
    let bad_cfg = root.join("broken.json");
    fs::write(&bad_cfg, "{ // comment breaks strict json\n").unwrap();
    let bad_res = apply_setup(&SetupOptions {
        client: McpClient::ClaudeCode,
        project_dir: proj.clone(),
        store_path: None,
        binary: Some("pagevm".into()),
        server_name: "pagevm".into(),
        budget: 16384,
        use_mmap: true,
        watch: true,
        config_path: Some(bad_cfg.clone()),
        dry_run: false,
        remove: false,
    });
    assert!(bad_res.is_err());

    // 4. Doctor inspects initialized v4 store and detects Cursor + VS Code configs.
    {
        let mut store = VmStore::open_or_create(&store_dir, 32, 64).unwrap();
        store.index_path(&proj, &IndexOptions::default()).unwrap();
    }
    let doc_rep = run_doctor(&store_dir, &proj, true);
    assert!(doc_rep.store.exists);
    assert!(doc_rep.store.healthy);
    assert!(doc_rep.store.crc_verified);
    assert_eq!(doc_rep.store.segment_versions.get("v5").copied(), Some(1));
    assert!(doc_rep
        .mcp_clients
        .iter()
        .any(|c| c.client == "cursor" && c.status == "configured"));
    assert!(doc_rep
        .mcp_clients
        .iter()
        .any(|c| c.client == "vscode" && c.status == "configured"));

    // 5. Remove leaves sibling MCP server untouched.
    let rm = apply_setup(&SetupOptions {
        client: McpClient::Cursor,
        project_dir: proj.clone(),
        store_path: None,
        binary: Some("pagevm".into()),
        server_name: "pagevm".into(),
        budget: 12000,
        use_mmap: true,
        watch: true,
        config_path: None,
        dry_run: false,
        remove: true,
    })
    .unwrap();
    assert!(rm.written);
    assert_eq!(rm.action, "removed");
    let after_rm: Value = serde_json::from_str(&fs::read_to_string(&cursor_cfg).unwrap()).unwrap();
    assert!(after_rm["mcpServers"].get("pagevm").is_none());
    assert_eq!(after_rm["mcpServers"]["other"]["command"], "node");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn test_markdown_subdivide_keeps_fences_intact_and_verify_quote_high_freq_doc_filter() {
    let src = temp_dir("fence_and_quote_src");
    let store_dir = temp_dir("fence_and_quote_store");

    // 1. Oversized single-heading Markdown leaf (> 14 KiB) with multi-language fenced code blocks
    // containing internal blank lines that used to get sliced mid-fence.
    let mut md = String::from("# Big Algorithm Page\n\nIntro paragraph before code blocks.\n\n");
    for i in 0..12 {
        md.push_str(&format!(
            "Block {i} explanation text.\n\n```python\ndef algo_variant_{i}(arr):\n"
        ));
        for j in 0..28 {
            md.push_str(&format!(
                "    step_{j} = arr[0] + {i} + {j}  # keep this code line intact\n"
            ));
            if j == 13 {
                md.push('\n'); // internal blank line inside the code fence!
            }
        }
        md.push_str("    return step_27\n```\n\n");
    }
    assert!(md.len() > 14 * 1024);
    fs::write(src.join("big.md"), &md).unwrap();

    // 2. High-frequency shared line across 24 files (> 16 global locate cap).
    let shared_line = "const SHARED_AUTH_HEADER = 'X-PageVM-Token';";
    for i in 0..24 {
        fs::write(
            src.join(format!("mod_{i:02}.ts")),
            format!("{shared_line}\nexport const MOD_ID_{i} = {i};\n"),
        )
        .unwrap();
    }

    let mut store = VmStore::open_or_create(&store_dir, 32, 64).unwrap();
    store.index_path(&src, &IndexOptions::default()).unwrap();

    // Every generated child page of `big.md` MUST have balanced triple-backtick fences.
    let live = store.live_docs();
    let big_doc = live
        .iter()
        .find(|d| d.path == "big.md")
        .expect("big.md indexed");
    let child_pages: Vec<_> = big_doc.pages.iter().filter(|p| p.local_id > 0).collect();
    assert!(
        child_pages.len() >= 2,
        "expected oversized markdown leaf to subdivide into child pages, got {}",
        child_pages.len()
    );
    for p in child_pages {
        let (_, content) = store.read_page(&p.addr).unwrap();
        let fence_count = content
            .lines()
            .filter(|ln| ln.trim_start().starts_with("```"))
            .count();
        assert_eq!(
            fence_count % 2,
            0,
            "page {} has unbalanced code fence count ({fence_count})",
            p.addr
        );
    }

    // Every single one of the 24 docs (including #23 past the 16-hit cap!) must verify as true.
    for i in 0..24 {
        let doc_name = format!("mod_{i:02}.ts");
        let v = store.verify_quote(shared_line, Some(&doc_name));
        assert!(v.verified, "expected shared line verified in {doc_name}");
        assert_eq!(v.exact_match_count, 1);
    }
    // And a fabricated quote with doc_filter must still fail cleanly.
    let bad = store.verify_quote("const SHARED_AUTH_HEADER = 'X-Fake';", Some("mod_23.ts"));
    assert!(!bad.verified);

    drop(store);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_pvm_v5_lazy_paged_meta_zero_inflate_on_open_and_single_block_read() {
    // 140 docs -> 3 independent 64-doc PMV2 blocks (64 + 64 + 12).
    let src = temp_dir("lazy_meta_src");
    let store_dir = temp_dir("lazy_meta_store");

    for i in 0..140usize {
        fs::write(
            src.join(format!("doc_{i:03}.md")),
            format!(
                "# Document {i}\n\n## Details\nUnique token NEEDLE_LAZY_{i:03} ZQX{i:03}UNIQ for paged Page Table test.\n"
            ),
        )
        .unwrap();
    }

    {
        let mut store = VmStore::open_or_create(&store_dir, 32, 64).unwrap();
        let rep = store
            .index_path(
                &src,
                &IndexOptions {
                    detect_dupes_min_len: None,
                    ..IndexOptions::default()
                },
            )
            .unwrap();
        assert_eq!(rep.added, 140);
    }

    // Open via mmap: MUST keep 0 of 3 Page Table blocks inflated!
    let mm = VmStore::open_mmap(&store_dir, true).unwrap();
    assert!(mm.is_meta_lazy(), "expected PVM1 v5 lazy Page Table");
    assert_eq!(mm.loaded_meta_blocks(), (0, 3));

    // O(1) stats() and exact count() MUST still inflate 0 blocks!
    let st = mm.stats();
    assert_eq!(st.live_docs, 140);
    assert!(st.total_pages >= 140 * 3);
    assert_eq!(mm.count("NEEDLE_LAZY_135", false), 1);
    assert_eq!(mm.loaded_meta_blocks(), (0, 3));

    // Reading doc #135 inflates ONLY block #2 (1 of 3 blocks)!
    let content = mm.read_doc("doc_135.md").unwrap();
    assert!(content.contains("NEEDLE_LAZY_135"));
    assert_eq!(mm.loaded_meta_blocks(), (1, 3));

    // Searching for a unique token (without shared snake_case sub-tokens) keeps untouched blocks cold!
    let hits = mm.search_pages("ZQX135UNIQ", false, 5);
    assert_eq!(hits[0].doc_path, "doc_135.md");
    assert_eq!(mm.loaded_meta_blocks(), (1, 3));

    // Locating inside doc #002 inflates block #0 (2 of 3 blocks; block #1 stays cold!).
    let (cnt, locs) = mm.locate("NEEDLE_LAZY_002", false, 5, 24);
    assert_eq!(cnt, 1);
    assert_eq!(locs[0].doc_path, "doc_002.md");
    assert_eq!(mm.loaded_meta_blocks(), (2, 3));

    // Full live_docs() preloads all 3 blocks cleanly.
    assert_eq!(mm.live_docs().len(), 140);
    assert_eq!(mm.loaded_meta_blocks(), (3, 3));

    // Verify heap VmStore::open() matches stats identically.
    let heap = VmStore::open(&store_dir).unwrap();
    let hst = heap.stats();
    assert_eq!(hst.live_docs, st.live_docs);
    assert_eq!(hst.total_pages, st.total_pages);
    assert_eq!(hst.total_lines, st.total_lines);
    assert_eq!(hst.live_raw_bytes, st.live_raw_bytes);

    drop(mm);
    drop(heap);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_docx_zero_dep_zip_heading_table_extraction_and_index() {
    use crc32fast::Hasher as Crc32;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use pagevm::mmu::docx::{extract_docx_to_markdown, extract_zip_entry};
    use std::io::Write;

    fn build_single_file_zip(name: &str, payload: &[u8], deflate: bool) -> Vec<u8> {
        let mut crc_h = Crc32::new();
        crc_h.update(payload);
        let crc = crc_h.finalize();
        let (method, comp): (u16, Vec<u8>) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, payload.to_vec())
        };
        let nb = name.as_bytes();
        let mut out = Vec::new();
        // Local file header
        out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&comp);

        let cd_off = out.len() as u32;
        // Central directory entry
        out.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // local_off = 0
        out.extend_from_slice(nb);
        let cd_size = out.len() as u32 - cd_off;

        // End of central directory
        out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>Auth &amp; Billing Spec</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>令牌策略 &#x1F680;</w:t></w:r></w:p>
    <w:p><w:r><w:t>Access TTL is 15 minutes (</w:t></w:r><w:del><w:delText>OLD_60_MIN</w:delText></w:del><w:r><w:t>ERR_DOCX_4019).</w:t></w:r></w:p>
    <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>Rotate keys &lt;every 30d&gt;</w:t></w:r></w:p>
    <w:tbl>
      <w:tr><w:tc><w:p><w:r><w:t>Tier</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Rate</w:t></w:r></w:p></w:tc></w:tr>
      <w:tr><w:tc><w:p><w:r><w:t>Pro|Max</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>1000/s</w:t></w:r></w:p></w:tc></w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;

    let docx_bytes = build_single_file_zip("word/document.xml", xml.as_bytes(), true);
    let md = extract_docx_to_markdown(&docx_bytes).unwrap();
    assert!(md.contains("# Auth & Billing Spec"));
    assert!(md.contains("## 令牌策略 🚀"));
    assert!(md.contains("ERR_DOCX_4019"));
    assert!(
        !md.contains("OLD_60_MIN"),
        "tracked deletions must be skipped"
    );
    assert!(md.contains("- Rotate keys <every 30d>"));
    assert!(md.contains("| Tier | Rate |"));
    assert!(md.contains("| Pro\\|Max | 1000/s |"));

    // Zip-bomb uncompressed cap must reject oversized entries cleanly.
    assert!(extract_zip_entry(&docx_bytes, "word/document.xml", 32).is_err());

    // End-to-end indexing: skipped by default, extracted cleanly with `extract_docs: true`.
    let src = temp_dir("docx_src");
    let store_dir = temp_dir("docx_store");
    let export_dir = temp_dir("docx_export");
    fs::write(src.join("spec.docx"), &docx_bytes).unwrap();

    let mut store = VmStore::open_or_create(&store_dir, 32, 64).unwrap();
    let r_default = store.index_path(&src, &IndexOptions::default()).unwrap();
    assert_eq!(r_default.added, 0);
    assert_eq!(r_default.skipped_binary, 1);

    let r_ext = store
        .index_path(
            &src,
            &IndexOptions {
                extract_docs: true,
                ..IndexOptions::default()
            },
        )
        .unwrap();
    assert_eq!(r_ext.added, 1);
    assert_eq!(store.count("ERR_DOCX_4019", false), 1);
    assert_eq!(store.count("令牌策略", false), 1);
    let live = store.live_docs();
    assert_eq!(live[0].path, "spec.docx.md");
    assert!(
        live[0].pages.len() >= 3,
        "expected native Markdown heading pages parsed from .docx, got {}",
        live[0].pages.len()
    );
    let exp = store.export_all(&export_dir, true).unwrap();
    assert_eq!(exp.sha256_verified, 1);
    assert_eq!(exp.sha256_mismatches, 0);

    drop(store);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
    let _ = fs::remove_dir_all(&export_dir);
}

#[test]
fn test_v07_lazy_tree_pagination_path_filter_stems_cjk_and_default_dir_skip() {
    let src = temp_dir("v07_src");
    let store_dir = temp_dir("v07_store");

    // Create default-ignored directories WITHOUT any .gitignore present.
    fs::create_dir_all(src.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(src.join("target/debug")).unwrap();
    fs::create_dir_all(src.join("src")).unwrap();
    fs::create_dir_all(src.join("docs")).unwrap();
    fs::write(
        src.join("node_modules/pkg/index.js"),
        "export const IGNORED_NODE_MOD = 1;\n",
    )
    .unwrap();
    fs::write(src.join("target/debug/junk.txt"), "IGNORED_TARGET_DIR\n").unwrap();

    fs::write(
        src.join("src/loader.rs"),
        "pub fn load_lazy_page() -> bool { true }\npub fn retry_fetch() -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        src.join("docs/guide_cn.md"),
        "# 架构说明\n\n## 代码块截断修复\n针对多服务器配置与代码块截断问题，采用原生结构页表懒加载。\n",
    )
    .unwrap();
    // Add 70 extra docs across 2 PVM1 v5 metadata blocks (META_BLOCK_DOCS = 64).
    for i in 0..70 {
        fs::write(
            src.join(format!("docs/note_{i:03}.md")),
            format!("# Note {i}\nBody content for note {i}.\n"),
        )
        .unwrap();
    }

    let mut store = VmStore::open_or_create(&store_dir, 32, 64).unwrap();
    let rep = store.index_path(&src, &IndexOptions::default()).unwrap();
    assert_eq!(rep.added, 72, "node_modules and target must be skipped");
    assert_eq!(store.count("IGNORED_NODE_MOD", false), 0);
    assert_eq!(store.count("IGNORED_TARGET_DIR", false), 0);
    drop(store);

    // Reopen with lazy mmap and test paginated vm_tree inflates only the needed block(s).
    let mut mmap_store = VmStore::open_with_options(
        &store_dir,
        pagevm::mmu::OpenOptions {
            mmap: true,
            verify_crc: false,
        },
    )
    .unwrap();
    assert_eq!(mmap_store.loaded_meta_blocks(), (0, 2));

    let mut session = VirtualMemorySession::new(4096);
    let tree_resp = handle_jsonrpc_message(
        &mut mmap_store,
        &mut session,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "vm_tree", "arguments": { "limit": 10, "offset": 0 } }
        }),
    )
    .unwrap();
    let tree_text = tree_resp["result"]["content"][0]["text"].as_str().unwrap();
    // Compact JSON (no pretty newlines) keeps MCP payloads lean.
    assert!(!tree_text.contains('\n'));
    let tree_val: serde_json::Value = serde_json::from_str(tree_text).unwrap();
    assert_eq!(tree_val["total_docs"].as_u64(), Some(72));
    assert_eq!(tree_val["returned_docs"].as_u64(), Some(10));
    assert_eq!(tree_val["truncated"].as_bool(), Some(true));
    assert_eq!(tree_val["next_offset"].as_u64(), Some(10));
    assert_eq!(
        mmap_store.loaded_meta_blocks().0,
        1,
        "paginated vm_tree should only inflate the single metadata block containing docs 0..10"
    );

    // English stem fallback: "loading" -> "load", "retries" -> "retry".
    let stem_hits = mmap_store.search_pages_filtered("loading retries", true, 5, Some("src/"));
    assert!(
        stem_hits.iter().any(|h| h.doc_path == "src/loader.rs"),
        "expected stem fallback to hit src/loader.rs, got {stem_hits:?}"
    );
    // Scoped path_filter must exclude docs/.
    assert!(stem_hits.iter().all(|h| h.doc_path.contains("src/")));

    // Scoped locate_filtered.
    let (loc_total, loc_hits) =
        mmap_store.locate_filtered("Note", false, 5, 32, Some("docs/note_005"));
    assert_eq!(loc_total, 1);
    assert_eq!(loc_hits[0].doc_path, "docs/note_005.md");

    // CJK particle splitting: natural Chinese query hits docs/guide_cn.md without particle-bridge noise.
    let cjk_terms = pagevm::mmu::store::extract_query_terms("代码块的截断是怎么修的");
    assert!(cjk_terms.iter().any(|(t, _, _)| t == "代码块"));
    assert!(cjk_terms.iter().any(|(t, _, _)| t == "截断"));
    assert!(!cjk_terms.iter().any(|(t, _, _)| t.contains('的')));
    let cjk_hits = mmap_store.search_pages_filtered("代码块的截断是怎么修的", true, 5, None);
    assert!(
        cjk_hits.iter().any(|h| h.doc_path == "docs/guide_cn.md"),
        "expected CJK clause query to hit docs/guide_cn.md, got {cjk_hits:?}"
    );

    drop(mmap_store);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn test_mcp_all_17_tools_end_to_end_and_annotations() {
    let store_dir = temp_dir("mcp_all_17");
    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();

    let repeated_block = "SHARED_SECURITY_INVARIANT: rotate_signing_keys_every_30_days_and_revoke_leaked_tokens_immediately_without_grace_period.\n";
    let auth_doc = format!(
        "# Auth Spec\n\n## Error Codes\nERR_TOKEN_EXPIRED_4001 happens after 15m.\nERR_TOKEN_REUSED_4019 revokes family.\nSee [Billing](billing.md) for quota enforcement.\n\n## Policy\n{repeated_block}"
    );
    let billing_doc = format!(
        "# Billing Spec\n\n## Quota\nQuota resets hourly with ERR_TOKEN_EXPIRED_4001 guard.\n\n## Policy\n{repeated_block}"
    );

    store
        .upsert_document("auth.md", auth_doc.as_bytes())
        .unwrap();
    store
        .upsert_document("billing.md", billing_doc.as_bytes())
        .unwrap();
    store.compact(64).unwrap();

    let mut session = VirtualMemorySession::new(4096);
    let mut next_id = 1u64;
    let mut call_tool = |store: &mut VmStore,
                         session: &mut VirtualMemorySession,
                         name: &str,
                         args: serde_json::Value| {
        let id = next_id;
        next_id += 1;
        let resp = handle_jsonrpc_message(
            store,
            session,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }),
        )
        .expect("expected JSON-RPC response");
        assert_eq!(
            resp["result"]["isError"].as_bool(),
            Some(false),
            "tool `{name}` returned error: {resp}"
        );
        let txt = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str::<serde_json::Value>(txt).unwrap()
    };

    // 0. Protocol handshake + tools/list verification (all 17 tools + 4 boolean hints each).
    let init = handle_jsonrpc_message(
        &mut store,
        &mut session,
        &json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {} }),
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "pagevm");

    let list_resp = handle_jsonrpc_message(
        &mut store,
        &mut session,
        &json!({ "jsonrpc": "2.0", "id": 999, "method": "tools/list", "params": {} }),
    )
    .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 17);
    for tool in tools {
        let ann = &tool["annotations"];
        assert!(
            ann["readOnlyHint"].is_boolean(),
            "missing readOnlyHint on {tool}"
        );
        assert!(
            ann["destructiveHint"].is_boolean(),
            "missing destructiveHint on {tool}"
        );
        assert!(
            ann["idempotentHint"].is_boolean(),
            "missing idempotentHint on {tool}"
        );
        assert!(
            ann["openWorldHint"].is_boolean(),
            "missing openWorldHint on {tool}"
        );
    }

    // 1. vm_stat
    let stat = call_tool(&mut store, &mut session, "vm_stat", json!({}));
    assert_eq!(stat["store"]["live_docs"].as_u64(), Some(2));

    // 2. vm_tree
    let tree = call_tool(
        &mut store,
        &mut session,
        "vm_tree",
        json!({ "filter": "auth", "max_depth": 3, "limit": 10, "offset": 0 }),
    );
    assert_eq!(tree["returned_docs"].as_u64(), Some(1));

    // 3. vm_count
    let cnt = call_tool(
        &mut store,
        &mut session,
        "vm_count",
        json!({ "pattern": "ERR_TOKEN_EXPIRED_4001", "case_insensitive": false }),
    );
    assert_eq!(cnt["count"].as_u64(), Some(2));

    // 4. vm_locate
    let loc = call_tool(
        &mut store,
        &mut session,
        "vm_locate",
        json!({ "pattern": "ERR_TOKEN_REUSED_4019", "path_filter": "auth.md", "limit": 5 }),
    );
    assert_eq!(loc["total"].as_u64(), Some(1));
    let page_addr = loc["hits"][0]["page_addr"].as_str().unwrap().to_string();

    // 5. vm_search_pages
    let search = call_tool(
        &mut store,
        &mut session,
        "vm_search_pages",
        json!({ "query": "ERR_TOKEN_REUSED_4019 family", "limit": 5 }),
    );
    assert!(!search["hits"].as_array().unwrap().is_empty());

    // 6. vm_regex
    let rx = call_tool(
        &mut store,
        &mut session,
        "vm_regex",
        json!({ "pattern": "ERR_TOKEN_[A-Z]+_\\d{4}", "limit": 10 }),
    );
    assert_eq!(rx["hits"].as_array().unwrap().len(), 3);

    // 7. vm_page_in
    let paged = call_tool(
        &mut store,
        &mut session,
        "vm_page_in",
        json!({ "addr": page_addr, "pin": false }),
    );
    assert!(paged["content"]
        .as_str()
        .unwrap()
        .contains("ERR_TOKEN_REUSED_4019"));

    // 8. vm_read_lines
    let lines = call_tool(
        &mut store,
        &mut session,
        "vm_read_lines",
        json!({ "doc": "auth.md", "start": 1, "end": 6 }),
    );
    assert!(lines["content"].as_str().unwrap().contains("Auth Spec"));

    // 9. vm_verify_quote
    let vq = call_tool(
        &mut store,
        &mut session,
        "vm_verify_quote",
        json!({ "quote": "ERR_TOKEN_REUSED_4019 revokes family.", "doc": "auth.md" }),
    );
    assert_eq!(vq["verified"].as_bool(), Some(true));

    // 10. vm_record_evidence
    let ev = call_tool(
        &mut store,
        &mut session,
        "vm_record_evidence",
        json!({
            "claim": "Reused refresh tokens revoke the entire token family",
            "quote": "ERR_TOKEN_REUSED_4019 revokes family.",
            "doc": "auth.md"
        }),
    );
    assert_eq!(ev["verified_by_fm"].as_bool(), Some(true));
    let ev_id = ev["id"].as_u64().unwrap();

    // 11. vm_add_gap
    let gap = call_tool(
        &mut store,
        &mut session,
        "vm_add_gap",
        json!({ "question": "What happens on ERR_TOKEN_REUSED_4019?" }),
    );
    let gap_id = gap["id"].as_u64().unwrap();

    // 12. vm_resolve_gap
    let resolved = call_tool(
        &mut store,
        &mut session,
        "vm_resolve_gap",
        json!({
            "id": gap_id,
            "resolution": "Revokes the token family immediately",
            "evidence_ids": [ev_id],
            "unanswerable": false
        }),
    );
    assert_eq!(resolved["status"], "resolved");

    // 13. vm_evict
    let evict = call_tool(
        &mut store,
        &mut session,
        "vm_evict",
        json!({ "addr": page_addr, "digest": "Checked token reuse policy" }),
    );
    assert_eq!(evict["evicted"]["addr"], page_addr);

    // 14. vm_state
    let state = call_tool(&mut store, &mut session, "vm_state", json!({}));
    assert_eq!(state["evidence"].as_array().unwrap().len(), 1);
    assert_eq!(state["evicted_stubs"].as_array().unwrap().len(), 1);

    // 15. vm_links
    let links = call_tool(
        &mut store,
        &mut session,
        "vm_links",
        json!({ "doc": "auth.md" }),
    );
    assert!(links["outgoing"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["target"].as_str() == Some("billing.md")));

    // 16. vm_dupes
    let dupes = call_tool(&mut store, &mut session, "vm_dupes", json!({ "limit": 10 }));
    assert!(!dupes["duplicates"].as_array().unwrap().is_empty());

    // 17. vm_next
    let next = call_tool(
        &mut store,
        &mut session,
        "vm_next",
        json!({ "prefix": "ERR_TOKEN_", "span_bytes": 16, "top_k": 5 }),
    );
    assert_eq!(next["total"].as_u64(), Some(3));
    assert!(!next["continuations"].as_array().unwrap().is_empty());

    drop(store);
    let _ = fs::remove_dir_all(&store_dir);
}

#[cfg(feature = "tree-sitter")]
#[test]
fn test_tree_sitter_ast_symbols_nested_methods_decorators_and_call_graph() {
    assert!(pagevm::mmu::parser::active_parser_backend().contains("tree-sitter"));

    let store_dir = temp_dir("ts_ast");
    let mut store = VmStore::open_or_create(&store_dir, 16, 32).unwrap();

    // 1. Rust: leading #[derive]/#[inline], multi-line signature, impl Trait for Type + nested methods, macro_rules!, calls
    let auth_rs = r#"use std::collections::HashMap;
use crate::policy::{QuotaRule, check_quota};

#[derive(Debug)]
pub struct TokenVerifier {
    pub ttl_secs: u64,
}

macro_rules! audit_event {
    ($name:expr) => { $name };
}

impl TokenVerifier {
    #[inline]
    pub fn verify_refresh_chain(
        &self,
        family_id: &str,
        nonce: u64,
    ) -> bool {
        let _ = audit_event!("refresh");
        check_quota(family_id, nonce)
    }
}
"#;

    let policy_rs = r#"pub struct QuotaRule;

pub fn check_quota(family_id: &str, nonce: u64) -> bool {
    !family_id.is_empty() && nonce > 0
}
"#;

    // 2. Python: decorated class + decorated nested method + call
    let worker_py = r#"from auth_client import verify_refresh_chain

@dataclass
class SessionWorker:
    @staticmethod
    def dispatch_refresh(
        family_id: str,
        nonce: int,
    ) -> bool:
        return verify_refresh_chain(family_id, nonce)
"#;

    // 3. TypeScript: exported multi-line arrow function + exported class with nested method
    let client_ts = r#"import { TokenBox } from "./tokens";

export const refreshSession = async (
    familyId: string,
    retries: number,
): Promise<boolean> => {
    return verify_refresh_chain(familyId, retries);
};

export class GatewayClient {
    async revokeFamily(id: string): Promise<void> {
        await refreshSession(id, 1);
    }
}
"#;

    // 4. Go: struct + interface + method with pointer receiver + call
    let srv_go = r#"package gateway

import "context"

type GateServer struct {
    Addr string
}

type Verifier interface {
    Verify(id string) bool
}

func (s *GateServer) HandleRefresh(ctx context.Context, id string) bool {
    return check_quota(id, 1)
}
"#;

    // 5. Fallback language (SQL) must still parse cleanly via built-in parser.
    let schema_sql = "CREATE TABLE tokens (id BIGINT PRIMARY KEY);\n";

    store
        .upsert_document("src/auth.rs", auth_rs.as_bytes())
        .unwrap();
    store
        .upsert_document("src/policy.rs", policy_rs.as_bytes())
        .unwrap();
    store
        .upsert_document("scripts/worker.py", worker_py.as_bytes())
        .unwrap();
    store
        .upsert_document("web/client.ts", client_ts.as_bytes())
        .unwrap();
    store
        .upsert_document("go/srv.go", srv_go.as_bytes())
        .unwrap();
    store
        .upsert_document("db/schema.sql", schema_sql.as_bytes())
        .unwrap();

    let docs = store.live_docs();

    // Rust assertions
    let auth_doc = docs.iter().find(|d| d.path == "src/auth.rs").unwrap();
    let struct_page = auth_doc
        .pages
        .iter()
        .find(|p| p.title == "struct TokenVerifier")
        .expect("expected struct TokenVerifier");
    let (_, struct_text) = store.read_page(&struct_page.addr).unwrap();
    assert!(
        struct_text.contains("#[derive(Debug)]"),
        "expected leading #[derive] attribute included in struct page: {struct_text}"
    );
    assert!(auth_doc
        .pages
        .iter()
        .any(|p| p.title == "macro audit_event"));
    let impl_page = auth_doc
        .pages
        .iter()
        .find(|p| p.title == "impl TokenVerifier")
        .expect("expected impl TokenVerifier");
    let method_page = auth_doc
        .pages
        .iter()
        .find(|p| p.title == "fn verify_refresh_chain")
        .expect("expected nested method fn verify_refresh_chain");
    assert_eq!(method_page.parent, Some(impl_page.local_id));
    assert!(auth_doc
        .refs
        .iter()
        .any(|r| r.kind == "call" && r.target == "check_quota"));
    assert!(auth_doc
        .refs
        .iter()
        .any(|r| r.kind == "import" && r.target.contains("policy::check_quota")));

    // Cross-file call-graph incoming links on src/policy.rs!
    let policy_links = store.links("src/policy.rs").unwrap();
    assert!(
        policy_links
            .incoming
            .iter()
            .any(|r| r.source_doc == "src/auth.rs"
                && r.kind == "call"
                && r.target == "check_quota"),
        "expected incoming call from src/auth.rs -> check_quota, got {:?}",
        policy_links.incoming
    );
    assert!(
        policy_links
            .incoming
            .iter()
            .any(|r| r.source_doc == "go/srv.go" && r.kind == "call" && r.target == "check_quota"),
        "expected incoming call from go/srv.go -> check_quota"
    );

    // Python decorated class + nested decorated method assertions
    let py_doc = docs.iter().find(|d| d.path == "scripts/worker.py").unwrap();
    let py_cls = py_doc
        .pages
        .iter()
        .find(|p| p.title == "class SessionWorker")
        .expect("expected class SessionWorker");
    assert!(store
        .read_page(&py_cls.addr)
        .unwrap()
        .1
        .contains("@dataclass"));
    let py_meth = py_doc
        .pages
        .iter()
        .find(|p| p.title == "def dispatch_refresh")
        .expect("expected def dispatch_refresh");
    assert_eq!(py_meth.parent, Some(py_cls.local_id));
    assert!(store
        .read_page(&py_meth.addr)
        .unwrap()
        .1
        .contains("@staticmethod"));

    // TypeScript export multi-line arrow fn + class nested method assertions
    let ts_doc = docs.iter().find(|d| d.path == "web/client.ts").unwrap();
    assert!(ts_doc.pages.iter().any(|p| p.title == "fn refreshSession"));
    let ts_cls = ts_doc
        .pages
        .iter()
        .find(|p| p.title == "class GatewayClient")
        .expect("expected class GatewayClient");
    let ts_meth = ts_doc
        .pages
        .iter()
        .find(|p| p.title == "fn revokeFamily")
        .expect("expected nested method fn revokeFamily");
    assert_eq!(ts_meth.parent, Some(ts_cls.local_id));

    // Go struct + interface + receiver method assertions
    let go_doc = docs.iter().find(|d| d.path == "go/srv.go").unwrap();
    assert!(go_doc.pages.iter().any(|p| p.title == "struct GateServer"));
    assert!(go_doc.pages.iter().any(|p| p.title == "interface Verifier"));
    assert!(go_doc
        .pages
        .iter()
        .any(|p| p.title.contains("HandleRefresh")));

    // Non-tree-sitter fallback language (SQL) still intact
    let sql_doc = docs.iter().find(|d| d.path == "db/schema.sql").unwrap();
    assert!(sql_doc.pages.iter().any(|p| p.title == "TABLE tokens"));

    drop(store);
    let _ = fs::remove_dir_all(&store_dir);
}
