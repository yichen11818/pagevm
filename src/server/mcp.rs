use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::engine::VirtualMemorySession;
use crate::error::Result;
use crate::mmu::VmStore;
use crate::server::watcher::{sync_if_changed, WatchStatus, WatcherHandle};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Run the native Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
/// Compatible with Claude Desktop, Claude Code, Cursor, Windsurf, Cline, and Antigravity.
pub fn run_stdio_server(store: VmStore, budget_tokens: u32) -> Result<()> {
    run_stdio_server_with_watch(store, budget_tokens, None, Duration::from_secs(2))
}

/// Same as [`run_stdio_server`], with optional live `--watch <dir>` incremental re-indexing.
/// All watcher logs are emitted strictly to `stderr` so `stdout` stays clean JSON-RPC 2.0.
pub fn run_stdio_server_with_watch(
    mut store: VmStore,
    budget_tokens: u32,
    watch_dir: Option<PathBuf>,
    watch_interval: Duration,
) -> Result<()> {
    let mut initial_fp = None;
    let initial_status = if let Some(ref dir) = watch_dir {
        let mut st = WatchStatus::new(dir, watch_interval.as_millis() as u64);
        if let Ok(Some(rep)) = sync_if_changed(&mut store, dir, &mut initial_fp, &mut st) {
            eprintln!(
                "[pagevm watch] initial sync in {:.1} ms (+{} ~{} -{})",
                rep.elapsed_ms, rep.added, rep.updated, rep.pruned
            );
        }
        Some(st)
    } else {
        None
    };

    let store_dir = store.root_dir().to_path_buf();
    let store_arc = Arc::new(Mutex::new(store));
    let _watcher = match (watch_dir, initial_status) {
        (Some(dir), Some(st)) => {
            let s_ref = Arc::clone(&store_arc);
            Some(WatcherHandle::spawn(
                dir,
                store_dir,
                watch_interval,
                initial_fp,
                st,
                move |f| {
                    let mut guard = s_ref.lock().unwrap();
                    f(&mut guard);
                },
            ))
        }
        _ => None,
    };

    let mut session = VirtualMemorySession::new(budget_tokens);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                writeln!(out, "{err_resp}")?;
                out.flush()?;
                continue;
            }
        };

        let resp = {
            let mut guard = store_arc.lock().unwrap();
            handle_jsonrpc_message(&mut guard, &mut session, &msg)
        };
        if let Some(resp) = resp {
            writeln!(out, "{resp}")?;
            out.flush()?;
        }
    }

    Ok(())
}

/// Pure JSON-RPC 2.0 message handler (exposed for deterministic unit/integration testing).
pub fn handle_jsonrpc_message(
    store: &mut VmStore,
    session: &mut VirtualMemorySession,
    msg: &Value,
) -> Option<Value> {
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = msg.get("id").cloned();

    // JSON-RPC notifications omit `id` and expect no reply.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "pagevm",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "PageVM provides OS-style Virtual Memory over a compressed zero-chunk, zero-vector FM-Index. Workflow: inspect via vm_tree/vm_search_pages/vm_locate -> mount intact sections with vm_page_in -> record verbatim quotes via vm_record_evidence (auto-verified by FM-Index) -> release digested pages via vm_evict (Context GC)."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(dispatch_tool(store, session, name, &args))
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    match result {
        Ok(res) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": res
        })),
        Err((code, message)) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        })),
    }
}

fn dispatch_tool(
    store: &mut VmStore,
    session: &mut VirtualMemorySession,
    name: &str,
    args: &Value,
) -> Value {
    let res: std::result::Result<Value, String> = match name {
        "vm_stat" => {
            let (touched_doc_tokens, doc_tokens_avoided, tokens_reclaimed_by_gc) =
                session.token_savings();
            Ok(json!({
                "store": store.stats(),
                "ram": {
                    "used_tokens": session.used_tokens(),
                    "budget_tokens": session.budget_tokens(),
                    "evidence_count": session.evidence().len(),
                    "open_gaps": session.open_gap_count(),
                    "touched_doc_tokens": touched_doc_tokens,
                    "doc_tokens_avoided": doc_tokens_avoided,
                    "tokens_reclaimed_by_gc": tokens_reclaimed_by_gc
                }
            }))
        }
        "vm_tree" => {
            let filter = args["filter"].as_str().unwrap_or("");
            let max_depth = args["max_depth"].as_u64().unwrap_or(2) as u8;
            let docs: Vec<Value> = store
                .live_docs()
                .into_iter()
                .filter(|d| filter.is_empty() || d.path.contains(filter))
                .map(|d| {
                    let pages: Vec<Value> = d
                        .pages
                        .iter()
                        .filter(|p| p.depth <= max_depth)
                        .map(|p| {
                            json!({
                                "addr": p.addr,
                                "kind": p.kind.as_str(),
                                "depth": p.depth,
                                "title": p.title,
                                "line_start": p.line_start,
                                "line_end": p.line_end,
                                "est_tokens": p.est_tokens,
                                "summary": store.sleep_state().page_summaries.get(&p.addr),
                            })
                        })
                        .collect();
                    json!({
                        "path": d.path,
                        "language": d.language,
                        "est_tokens": d.est_tokens,
                        "metadata": d.metadata,
                        "pages": pages
                    })
                })
                .collect();
            Ok(json!({ "docs": docs }))
        }
        "vm_count" => {
            let pat = args["pattern"].as_str().unwrap_or("");
            let ci = args["case_insensitive"].as_bool().unwrap_or(false);
            Ok(json!({ "pattern": pat, "case_insensitive": ci, "count": store.count(pat, ci) }))
        }
        "vm_locate" => {
            let pat = args["pattern"].as_str().unwrap_or("");
            let ci = args["case_insensitive"].as_bool().unwrap_or(false);
            let limit = args["limit"].as_u64().unwrap_or(15).min(100) as usize;
            let ctx = args["context_bytes"].as_u64().unwrap_or(80).min(400) as u32;
            let (total, hits) = store.locate(pat, ci, limit, ctx);
            Ok(json!({ "pattern": pat, "total": total, "returned": hits.len(), "hits": hits }))
        }
        "vm_search_pages" => {
            let q = args["query"].as_str().unwrap_or("");
            let ci = args["case_insensitive"].as_bool().unwrap_or(true);
            let limit = args["limit"].as_u64().unwrap_or(10).min(50) as usize;
            let hits = store.search_pages(q, ci, limit);
            Ok(json!({ "query": q, "hits": hits }))
        }
        "vm_regex" => {
            let pat = args["pattern"].as_str().unwrap_or("");
            let limit = args["limit"].as_u64().unwrap_or(15).min(100) as usize;
            store
                .regex_search(pat, limit, 80)
                .map(|hits| json!({ "pattern": pat, "hits": hits }))
                .map_err(|e| e.to_string())
        }
        "vm_page_in" => {
            let addr = args["addr"].as_str().unwrap_or("");
            let pin = args["pin"].as_bool().unwrap_or(false);
            session
                .page_in(store, addr, pin)
                .map(|o| serde_json::to_value(o).unwrap())
                .map_err(|e| e.to_string())
        }
        "vm_read_lines" => {
            let doc = args["doc"].as_str().unwrap_or("");
            let start = args["start"].as_u64().unwrap_or(1) as u32;
            let end = args["end"].as_u64().unwrap_or(start as u64 + 60) as u32;
            store
                .read_lines(doc, start, end)
                .map(
                    |content| json!({ "doc": doc, "start": start, "end": end, "content": content }),
                )
                .map_err(|e| e.to_string())
        }
        "vm_evict" => {
            let addr = args["addr"].as_str().unwrap_or("");
            let digest = args["digest"].as_str().map(|s| s.to_string());
            match session.evict(addr, digest) {
                Some(stub) => Ok(json!({
                    "evicted": stub,
                    "ram_used_tokens": session.used_tokens(),
                    "ram_budget_tokens": session.budget_tokens()
                })),
                None => Err(format!("page `{addr}` is not currently resident in RAM")),
            }
        }
        "vm_record_evidence" => {
            let claim = args["claim"].as_str().unwrap_or("").to_string();
            let quote = args["quote"].as_str().unwrap_or("").to_string();
            let doc = args["doc"].as_str();
            let atom = session.record_evidence(store, claim, quote, doc);
            Ok(serde_json::to_value(atom).unwrap())
        }
        "vm_verify_quote" => {
            let quote = args["quote"].as_str().unwrap_or("");
            let doc = args["doc"].as_str();
            Ok(serde_json::to_value(store.verify_quote(quote, doc)).unwrap())
        }
        "vm_add_gap" => {
            let q = args["question"].as_str().unwrap_or("").to_string();
            Ok(serde_json::to_value(session.add_gap(q)).unwrap())
        }
        "vm_resolve_gap" => {
            let id = args["id"].as_u64().unwrap_or(0) as u32;
            let resolution = args["resolution"].as_str().unwrap_or("").to_string();
            let eids: Vec<u32> = args["evidence_ids"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_u64().map(|u| u as u32))
                        .collect()
                })
                .unwrap_or_default();
            let unans = args["unanswerable"].as_bool().unwrap_or(false);
            session
                .resolve_gap(id, resolution, eids, unans)
                .map(|g| serde_json::to_value(g).unwrap())
                .ok_or_else(|| format!("gap #{id} not found"))
        }
        "vm_state" => Ok(serde_json::to_value(session.snapshot()).unwrap()),
        "vm_links" => {
            let doc = args["doc"].as_str().unwrap_or("");
            store
                .links(doc)
                .map(|l| serde_json::to_value(l).unwrap())
                .map_err(|e| e.to_string())
        }
        "vm_dupes" => {
            let limit = args["limit"].as_u64().unwrap_or(15).min(64) as usize;
            Ok(json!({ "duplicates": store.duplicates(limit) }))
        }
        "vm_next" => {
            let prefix = args["prefix"].as_str().unwrap_or("");
            let span = args["span_bytes"].as_u64().unwrap_or(32).min(128) as usize;
            let top_k = args["top_k"].as_u64().unwrap_or(10).min(50) as usize;
            let (total, conts) = store.next_continuations(prefix, span, top_k);
            Ok(json!({ "prefix": prefix, "total": total, "continuations": conts }))
        }
        other => Err(format!("unknown tool: {other}")),
    };

    match res {
        Ok(val) => json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&val).unwrap_or_default()
            }],
            "isError": false
        }),
        Err(msg) => json!({
            "content": [{
                "type": "text",
                "text": msg
            }],
            "isError": true
        }),
    }
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "vm_stat",
            "description": "Inspect PageVM store statistics (raw size vs compressed .pvm self-index ratio, segments, docs, structural pages) and active working-memory RAM utilization.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "vm_tree",
            "description": "Browse the zero-chunk hierarchical Page Table (documents, headings, functions, classes, config sections) with token estimates and optional sleep-time summaries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filter": { "type": "string", "description": "Optional substring filter on document path." },
                    "max_depth": { "type": "integer", "default": 2, "description": "Maximum tree depth to return." }
                }
            }
        },
        {
            "name": "vm_count",
            "description": "Exact O(|pattern|) substring occurrence count via FM-Index backward search (supports English, code identifiers, error codes, and CJK).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "case_insensitive": { "type": "boolean", "default": false }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "vm_locate",
            "description": "Locate exact occurrences of any substring via FM-Index, mapped to enclosing structural page address (doc#pN), line, column, and snippet.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "case_insensitive": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "default": 15 },
                    "context_bytes": { "type": "integer", "default": 80 }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "vm_search_pages",
            "description": "Zero-vector, zero-chunk structural page search ranking intact sections/symbols using FM-Index IDF, term coverage, proximity, exact quoted phrases, and title bonuses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "case_insensitive": { "type": "boolean", "default": true },
                    "limit": { "type": "integer", "default": 10 }
                },
                "required": ["query"]
            }
        },
        {
            "name": "vm_regex",
            "description": "Run a regular expression search accelerated by FM-Index literal-anchor pre-filtering.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "limit": { "type": "integer", "default": 15 }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "vm_page_in",
            "description": "Mount an intact structural page (e.g. `docs/spec.md#p3`) from the compressed self-index into working-memory RAM. Automatically LRU-evicts unpinned pages if over budget.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": "string", "description": "Virtual page address (`doc#pN` or `doc`)." },
                    "pin": { "type": "boolean", "default": false, "description": "Prevent automatic LRU eviction." }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "vm_read_lines",
            "description": "Losslessly reconstruct an exact 1-indexed inclusive line range directly from the compressed .pvm self-index.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "start": { "type": "integer", "default": 1 },
                    "end": { "type": "integer", "default": 60 }
                },
                "required": ["doc", "start", "end"]
            }
        },
        {
            "name": "vm_evict",
            "description": "Context GC (MemR³): release a digested page from RAM and replace it with a compact masked stub while retaining verified evidence IDs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": "string" },
                    "digest": { "type": "string", "description": "Short 1-line summary for the masked stub." }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "vm_record_evidence",
            "description": "Record a grounded Evidence Atom (`claim` + verbatim `quote`). Automatically verified against the compressed FM-Index to catch hallucinated citations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "claim": { "type": "string" },
                    "quote": { "type": "string", "description": "Exact verbatim substring from the document." },
                    "doc": { "type": "string", "description": "Optional document path hint." }
                },
                "required": ["claim", "quote"]
            }
        },
        {
            "name": "vm_verify_quote",
            "description": "Cryptographically check via FM-Index whether a quote exists verbatim in the corpus, returning exact doc/page/line coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "quote": { "type": "string" },
                    "doc": { "type": "string" }
                },
                "required": ["quote"]
            }
        },
        {
            "name": "vm_add_gap",
            "description": "Register an open information gap in the MemR³ Evidence-Gap State Machine.",
            "inputSchema": {
                "type": "object",
                "properties": { "question": { "type": "string" } },
                "required": ["question"]
            }
        },
        {
            "name": "vm_resolve_gap",
            "description": "Mark an open information gap as resolved (or unanswerable) linked to verified evidence IDs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "resolution": { "type": "string" },
                    "evidence_ids": { "type": "array", "items": { "type": "integer" } },
                    "unanswerable": { "type": "boolean", "default": false }
                },
                "required": ["id", "resolution"]
            }
        },
        {
            "name": "vm_state",
            "description": "Return the full MemR³ working memory snapshot (RAM gauge, faults/hits/evictions, resident pages, masked stubs, verified evidence, open/resolved gaps).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "vm_links",
            "description": "List outgoing links/imports and incoming backlinks for a document.",
            "inputSchema": {
                "type": "object",
                "properties": { "doc": { "type": "string" } },
                "required": ["doc"]
            }
        },
        {
            "name": "vm_dupes",
            "description": "List exact repeated text blocks discovered across documents via BWT/LCP (zero embeddings).",
            "inputSchema": {
                "type": "object",
                "properties": { "limit": { "type": "integer", "default": 15 } }
            }
        },
        {
            "name": "vm_next",
            "description": "Infini-gram style continuation frequency lookup for any exact prefix string.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": { "type": "string" },
                    "span_bytes": { "type": "integer", "default": 32 },
                    "top_k": { "type": "integer", "default": 10 }
                },
                "required": ["prefix"]
            }
        }
    ])
}
