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
            let limit = args["limit"].as_u64().unwrap_or(40).clamp(1, 200) as usize;
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            let (total_docs, slice) = store.live_docs_page(filter, offset, limit);
            let docs: Vec<Value> = slice
                .into_iter()
                .map(|d| {
                    let pages: Vec<Value> = d
                        .pages
                        .iter()
                        .filter(|p| p.depth <= max_depth)
                        .map(|p| {
                            let mut obj = serde_json::Map::new();
                            obj.insert("addr".into(), json!(p.addr));
                            obj.insert("kind".into(), json!(p.kind.as_str()));
                            obj.insert("depth".into(), json!(p.depth));
                            obj.insert("title".into(), json!(p.title));
                            obj.insert("line_start".into(), json!(p.line_start));
                            obj.insert("line_end".into(), json!(p.line_end));
                            obj.insert("est_tokens".into(), json!(p.est_tokens));
                            if let Some(s) = store.sleep_state().page_summaries.get(&p.addr) {
                                obj.insert("summary".into(), json!(s));
                            }
                            Value::Object(obj)
                        })
                        .collect();
                    let mut doc_obj = serde_json::Map::new();
                    doc_obj.insert("path".into(), json!(d.path));
                    doc_obj.insert("language".into(), json!(d.language));
                    doc_obj.insert("est_tokens".into(), json!(d.est_tokens));
                    if !d.metadata.is_empty() {
                        doc_obj.insert("metadata".into(), json!(d.metadata));
                    }
                    doc_obj.insert("pages".into(), Value::Array(pages));
                    Value::Object(doc_obj)
                })
                .collect();
            let returned_docs = docs.len();
            let truncated = offset.saturating_add(returned_docs) < total_docs;
            let mut out = json!({
                "total_docs": total_docs,
                "returned_docs": returned_docs,
                "offset": offset,
                "truncated": truncated,
                "docs": docs
            });
            if truncated {
                out["next_offset"] = json!(offset + returned_docs);
                out["hint"] = json!(
                    "Tree output was paginated to protect context budget. Pass `filter` (e.g. a directory prefix) or `offset`/`limit` to browse more documents."
                );
            }
            Ok(out)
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
            let path_filter = args["path_filter"].as_str();
            let (total, hits) = store.locate_filtered(pat, ci, limit, ctx, path_filter);
            Ok(json!({ "pattern": pat, "total": total, "returned": hits.len(), "hits": hits }))
        }
        "vm_search_pages" => {
            let q = args["query"].as_str().unwrap_or("");
            let ci = args["case_insensitive"].as_bool().unwrap_or(true);
            let limit = args["limit"].as_u64().unwrap_or(10).min(50) as usize;
            let path_filter = args["path_filter"].as_str();
            let hits = store.search_pages_filtered(q, ci, limit, path_filter);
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
                "text": serde_json::to_string(&val).unwrap_or_default()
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
            "description": "Inspect PageVM store statistics (raw size vs compressed .pvm self-index ratio, segments, docs, structural pages) and active working-memory RAM utilization, including token savings avoided and reclaimed by Context GC. Call first to check corpus size and RAM budget.",
            "annotations": {
                "title": "Store & RAM Statistics",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "vm_tree",
            "description": "Browse the zero-chunk hierarchical Page Table (documents, Markdown headings, code functions/classes/structs, config sections) with token estimates and optional sleep-time summaries. Paginated by default (`limit: 40`) to protect context budget on large repos; pass `filter` or `offset` to narrow results before calling `vm_page_in`.",
            "annotations": {
                "title": "Browse Structural Page Table",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filter": { "type": "string", "description": "Optional case-sensitive substring filter on document relative path (e.g. `src/auth` or `README`)." },
                    "max_depth": { "type": "integer", "minimum": 0, "maximum": 16, "default": 2, "description": "Maximum structural heading/symbol nesting depth to return." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 40, "description": "Maximum number of documents to return per page (default 40, capped at 200)." },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "0-based document offset for paginating through large repositories." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "vm_count",
            "description": "Exact O(|pattern|) substring occurrence count via compressed FM-Index backward search. Supports English, code identifiers, error codes, interior substrings, and unsegmented CJK with zero tokenization blind spots. Use before vm_locate to check hit cardinality.",
            "annotations": {
                "title": "Exact Substring Count",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Exact literal substring to count across live documents." },
                    "case_insensitive": { "type": "boolean", "default": false, "description": "Fold ASCII letter case when counting occurrences." }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_locate",
            "description": "Locate exact occurrences of any literal substring via FM-Index backward search, mapped to enclosing structural page address (`doc#pN`), 1-indexed line, column, and surrounding context snippet. Use when you know a specific identifier, flag, error code, or phrase; pass `path_filter` to scope to a subdirectory.",
            "annotations": {
                "title": "Locate Exact Substring",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Exact literal substring to locate across live documents." },
                    "case_insensitive": { "type": "boolean", "default": false, "description": "Fold ASCII letter case when locating occurrences." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 15, "description": "Maximum number of hit coordinates to return (capped at 100)." },
                    "context_bytes": { "type": "integer", "minimum": 0, "maximum": 400, "default": 80, "description": "Bytes of surrounding snippet context on each side of a match (capped at 400)." },
                    "path_filter": { "type": "string", "description": "Optional substring filter on document relative path (e.g. `src/` or `.md`) to narrow matches." }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_search_pages",
            "description": "Zero-vector, zero-chunk structural page search ranking intact sections and code symbols using FM-Index IDF, term coverage, proximity, exact quoted phrases, stem/CJK fallbacks, filename match, and title bonuses. Preferred entry point for multi-word queries; pass `path_filter` to scope to a subdirectory and mount top hits with `vm_page_in`.",
            "annotations": {
                "title": "Search Structural Pages",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query terms; wrap exact multi-word phrases in double quotes." },
                    "case_insensitive": { "type": "boolean", "default": true, "description": "Fold ASCII letter case during page scoring." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10, "description": "Maximum ranked structural pages to return (capped at 50)." },
                    "path_filter": { "type": "string", "description": "Optional substring filter on document relative path (e.g. `src/` or `docs/`) to restrict ranked pages." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_regex",
            "description": "Run a Rust regular expression search accelerated by FM-Index literal-anchor pre-filtering, returning enclosing page addresses, lines, and snippets. Prefer vm_locate for plain literals.",
            "annotations": {
                "title": "Anchored Regex Search",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Rust `regex` syntax pattern to match across live documents." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 15, "description": "Maximum regex matches to return (capped at 100)." }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_page_in",
            "description": "Mount an intact structural page (e.g. `docs/spec.md#p3`) from the compressed self-index into session working-memory RAM without breaking code fences or scopes. Automatically LRU-evicts unpinned pages if over budget. Does not modify files on disk.",
            "annotations": {
                "title": "Mount Page Into RAM",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": "string", "description": "Virtual page address (`doc#pN` from vm_tree/vm_search_pages/vm_locate, or bare `doc`)." },
                    "pin": { "type": "boolean", "default": false, "description": "If true, protect this page from automatic LRU eviction until explicitly evicted." }
                },
                "required": ["addr"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_read_lines",
            "description": "Losslessly reconstruct an exact 1-indexed inclusive line range directly from the compressed .pvm self-index without altering session working-memory RAM.",
            "annotations": {
                "title": "Read Exact Line Range",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string", "description": "Document relative path inside the PageVM store." },
                    "start": { "type": "integer", "minimum": 1, "default": 1, "description": "1-indexed starting line number (inclusive)." },
                    "end": { "type": "integer", "minimum": 1, "default": 60, "description": "1-indexed ending line number (inclusive)." }
                },
                "required": ["doc", "start", "end"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_evict",
            "description": "Context GC (MemR³): release a digested page from session working-memory RAM and replace it with a compact 1-line masked stub while retaining all recorded evidence atoms. Does not delete indexed data on disk.",
            "annotations": {
                "title": "Evict Page From RAM",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": "string", "description": "Virtual page address currently resident in session RAM." },
                    "digest": { "type": "string", "description": "Optional short 1-line summary retained inside the masked stub." }
                },
                "required": ["addr"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_record_evidence",
            "description": "Record a grounded Evidence Atom (`claim` + verbatim `quote`) into the MemR³ session state. Automatically verified against the compressed FM-Index so fabricated or altered quotes are flagged `verified: false`.",
            "annotations": {
                "title": "Record Verified Evidence",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "claim": { "type": "string", "description": "Concise factual claim supported by the verbatim quote." },
                    "quote": { "type": "string", "description": "Exact verbatim substring copied from a live indexed document." },
                    "doc": { "type": "string", "description": "Optional document relative path filter to verify the quote against." }
                },
                "required": ["claim", "quote"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_verify_quote",
            "description": "Check directly against the compressed FM-Index whether a quote exists verbatim in the corpus, returning exact doc/page/line coordinates (or `verified: false` if mutated or absent). Read-only alternative to vm_record_evidence.",
            "annotations": {
                "title": "Verify Verbatim Quote",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "quote": { "type": "string", "description": "Exact verbatim text span to verify against the corpus." },
                    "doc": { "type": "string", "description": "Optional document relative path substring filter." }
                },
                "required": ["quote"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_add_gap",
            "description": "Register an open information gap (sub-question) in the session's MemR³ Evidence-Gap State Machine for multi-hop investigation. In-memory session state only.",
            "annotations": {
                "title": "Add Evidence Gap",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "Specific unanswered sub-question to track until resolved." }
                },
                "required": ["question"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_resolve_gap",
            "description": "Mark an open MemR³ information gap as resolved (or explicitly unanswerable) and link it to verified evidence IDs from vm_record_evidence. In-memory session state only.",
            "annotations": {
                "title": "Resolve Evidence Gap",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "minimum": 1, "description": "Numeric gap ID returned by vm_add_gap." },
                    "resolution": { "type": "string", "description": "Concise conclusion answering the gap or explaining why it is unanswerable." },
                    "evidence_ids": { "type": "array", "items": { "type": "integer" }, "description": "IDs of supporting evidence atoms returned by vm_record_evidence." },
                    "unanswerable": { "type": "boolean", "default": false, "description": "Set true if the corpus lacks evidence to answer this gap." }
                },
                "required": ["id", "resolution"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_state",
            "description": "Return the complete MemR³ working-memory session snapshot: RAM gauge, page faults/hits/evictions, resident pages, masked stubs, verified evidence atoms, and open/resolved gaps.",
            "annotations": {
                "title": "Inspect Session Memory State",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "vm_links",
            "description": "List outgoing links/imports and incoming backlinks for an indexed document.",
            "annotations": {
                "title": "Document Links & Backlinks",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string", "description": "Document relative path inside the PageVM store." }
                },
                "required": ["doc"],
                "additionalProperties": false
            }
        },
        {
            "name": "vm_dupes",
            "description": "List exact repeated text or code blocks discovered across documents via Kasai BWT/LCP intervals (zero embeddings), returning block length, occurrence count, preview snippet, and all matching `doc#pN` locations. Use when auditing copy-pasted logic, duplicated policies, or redundant boilerplate across a repository (populated during initial index or `pagevm sleep`).",
            "annotations": {
                "title": "List Exact Repeated Blocks",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 64, "default": 15, "description": "Maximum number of repeated-block groups to return, sorted by length and frequency (default 15, capped at 64)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "vm_next",
            "description": "Infini-gram style prefix continuation frequency lookup returning the total match count and top-k most common exact byte spans immediately following a literal prefix across the corpus. Use to enumerate all error codes, config keys, enum variants, or API routes sharing a common prefix (e.g. `ERR_`, `PAGEVM_`, `/api/v1/`) without running regex or scanning full files.",
            "annotations": {
                "title": "Prefix Continuation Frequencies",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": { "type": "string", "description": "Exact case-sensitive literal prefix to inspect right-hand continuations for (e.g. `ERR_` or `pub fn `)." },
                    "span_bytes": { "type": "integer", "minimum": 1, "maximum": 128, "default": 32, "description": "Number of UTF-8 bytes extracted immediately after each prefix occurrence (default 32, capped at 128)." },
                    "top_k": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10, "description": "Maximum distinct continuation strings to return, ordered by descending frequency (default 10, capped at 50)." }
                },
                "required": ["prefix"],
                "additionalProperties": false
            }
        }
    ])
}
