use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::engine::agent::{build_offline_pack, run_ask, AskConfig};
use crate::engine::llm::{LlmClient, LlmConfig};
use crate::engine::rlm::eval_script;
use crate::engine::sleep::{run_sleep, SleepOptions};
use crate::engine::VirtualMemorySession;
use crate::error::{PageVmError, Result};
use crate::mmu::VmStore;
use crate::server::watcher::{sync_if_changed, WatchStatus, WatcherHandle};

const WEB_INDEX_HTML: &str = include_str!("../web/index.html");

struct AppState {
    store: VmStore,
    session: VirtualMemorySession,
}

/// Start the embedded REST API + zero-dependency Web Inspector UI server.
pub fn run_http_server(store: VmStore, host: &str, port: u16, budget_tokens: u32) -> Result<()> {
    run_http_server_with_watch(
        store,
        host,
        port,
        budget_tokens,
        None,
        Duration::from_secs(2),
    )
}

/// Same as [`run_http_server`], with optional live `--watch <dir>` auto-reindexing.
pub fn run_http_server_with_watch(
    mut store: VmStore,
    host: &str,
    port: u16,
    budget_tokens: u32,
    watch_dir: Option<PathBuf>,
    watch_interval: Duration,
) -> Result<()> {
    let mut initial_fp = None;
    let initial_status = if let Some(ref dir) = watch_dir {
        let mut st = WatchStatus::new(dir, watch_interval.as_millis() as u64);
        if let Ok(Some(rep)) = sync_if_changed(&mut store, dir, &mut initial_fp, &mut st) {
            println!(
                "  Watch initial sync: {:.1} ms (+{} ~{} -{})",
                rep.elapsed_ms, rep.added, rep.updated, rep.pruned
            );
        }
        Some(st)
    } else {
        None
    };

    let addr = format!("{host}:{port}");
    let server = Server::http(&addr)
        .map_err(|e| PageVmError::Format(format!("failed to bind {addr}: {e}")))?;

    println!("PageVM Web Inspector & REST API listening on http://{addr}");
    println!("  Store: {}", store.root_dir().display());
    if let Some(ref dir) = watch_dir {
        println!(
            "  Watch: {} (every {} ms)",
            dir.display(),
            watch_interval.as_millis()
        );
    }
    println!("  Press Ctrl+C to stop.");

    let store_dir = store.root_dir().to_path_buf();
    let state = Arc::new(Mutex::new(AppState {
        store,
        session: VirtualMemorySession::new(budget_tokens),
    }));

    let watcher = match (watch_dir, initial_status) {
        (Some(dir), Some(st)) => {
            let s_ref = Arc::clone(&state);
            Some(WatcherHandle::spawn(
                dir,
                store_dir,
                watch_interval,
                initial_fp,
                st,
                move |f| {
                    let mut guard = s_ref.lock().unwrap();
                    f(&mut guard.store);
                },
            ))
        }
        _ => None,
    };

    for req in server.incoming_requests() {
        let state_ref = Arc::clone(&state);
        handle_request(req, &state_ref, watcher.as_ref());
    }

    Ok(())
}

fn handle_request(mut req: Request, state: &Arc<Mutex<AppState>>, watcher: Option<&WatcherHandle>) {
    let url = req.url().to_string();
    let (path, query_str) = url.split_once('?').unwrap_or((&url, ""));
    let params = parse_query(query_str);
    let method = req.method().clone();

    if method == Method::Options {
        let resp = with_cors(Response::from_string("").with_status_code(StatusCode(204)));
        let _ = req.respond(resp);
        return;
    }

    if method == Method::Get && (path == "/" || path == "/index.html") {
        let hdr =
            Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
        let resp = Response::from_string(WEB_INDEX_HTML).with_header(hdr);
        let _ = req.respond(resp);
        return;
    }

    let mut body_str = String::new();
    if matches!(method, Method::Post | Method::Put | Method::Delete) {
        let _ = req.as_reader().read_to_string(&mut body_str);
    }
    let body_json: Value = if body_str.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}))
    };

    let t0 = Instant::now();
    let mut guard = state.lock().unwrap();
    let outcome: std::result::Result<Value, (u16, String)> = match (method, path) {
        (Method::Get, "/api/health") => {
            Ok(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
        }
        (Method::Get, "/api/stats") => Ok(json!({
            "stats": guard.store.stats(),
            "conflicts": guard.store.sleep_state().conflicts,
            "last_sleep_unix": guard.store.sleep_state().last_sleep_unix,
            "session": guard.session.snapshot(),
            "watch": watcher.map(|w| w.status()),
        })),
        (Method::Get, "/api/tree") => {
            let filter = params.get("filter").map(|s| s.as_str()).unwrap_or("");
            let max_depth = params
                .get("depth")
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(4);
            let docs: Vec<Value> = guard
                .store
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
                                "local_id": p.local_id,
                                "addr": p.addr,
                                "kind": p.kind.as_str(),
                                "depth": p.depth,
                                "title": p.title,
                                "line_start": p.line_start,
                                "line_end": p.line_end,
                                "est_tokens": p.est_tokens,
                                "head_hint": p.head_hint,
                                "summary": guard.store.sleep_state().page_summaries.get(&p.addr),
                            })
                        })
                        .collect();
                    json!({
                        "path": d.path,
                        "language": d.language,
                        "byte_len": d.byte_len,
                        "line_count": d.line_count,
                        "est_tokens": d.est_tokens,
                        "metadata": d.metadata,
                        "pages": pages,
                    })
                })
                .collect();
            Ok(json!({ "docs": docs }))
        }
        (Method::Get, "/api/search") => {
            let q = params.get("q").cloned().unwrap_or_default();
            let mode = params.get("mode").map(|s| s.as_str()).unwrap_or("pages");
            let ci = params
                .get("ci")
                .map(|s| s != "false" && s != "0")
                .unwrap_or(true);
            let limit = params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(15)
                .min(100);
            match mode {
                "exact" => {
                    let (total, hits) = guard.store.locate(&q, ci, limit, 90);
                    Ok(json!({
                        "mode": "exact",
                        "query": q,
                        "total": total,
                        "hits": hits,
                        "elapsed_us": t0.elapsed().as_micros() as u64,
                    }))
                }
                "regex" => guard
                    .store
                    .regex_search(&q, limit, 90)
                    .map(|hits| {
                        json!({
                            "mode": "regex",
                            "query": q,
                            "total": hits.len(),
                            "hits": hits,
                            "elapsed_us": t0.elapsed().as_micros() as u64,
                        })
                    })
                    .map_err(|e| (400, e.to_string())),
                "next" => {
                    let (total, conts) = guard.store.next_continuations(&q, 36, limit);
                    Ok(json!({
                        "mode": "next",
                        "query": q,
                        "total": total,
                        "continuations": conts,
                        "elapsed_us": t0.elapsed().as_micros() as u64,
                    }))
                }
                _ => {
                    let hits = guard.store.search_pages(&q, ci, limit);
                    Ok(json!({
                        "mode": "pages",
                        "query": q,
                        "total": hits.len(),
                        "hits": hits,
                        "elapsed_us": t0.elapsed().as_micros() as u64,
                    }))
                }
            }
        }
        (Method::Get, "/api/page") => {
            let addr = params.get("addr").cloned().unwrap_or_default();
            guard
                .store
                .read_page(&addr)
                .map(|(page, content)| {
                    json!({
                        "page": page,
                        "content": content,
                        "elapsed_us": t0.elapsed().as_micros() as u64,
                    })
                })
                .map_err(|e| (404, e.to_string()))
        }
        (Method::Get, "/api/links") => {
            let doc = params.get("doc").cloned().unwrap_or_default();
            guard
                .store
                .links(&doc)
                .map(|l| serde_json::to_value(l).unwrap())
                .map_err(|e| (404, e.to_string()))
        }
        (Method::Get, "/api/dupes") => Ok(json!({
            "duplicates": guard.store.duplicates(30),
            "conflicts": guard.store.sleep_state().conflicts,
        })),
        (Method::Get, "/api/vm/state") => {
            Ok(serde_json::to_value(guard.session.snapshot()).unwrap())
        }
        (Method::Post, "/api/vm/page_in") => {
            let addr = body_json["addr"].as_str().unwrap_or("").to_string();
            let pin = body_json["pin"].as_bool().unwrap_or(false);
            let AppState { store, session } = &mut *guard;
            session
                .page_in(store, &addr, pin)
                .map(|o| {
                    json!({
                        "outcome": o,
                        "session": session.snapshot(),
                    })
                })
                .map_err(|e| (400, e.to_string()))
        }
        (Method::Post, "/api/vm/evict") => {
            let addr = body_json["addr"].as_str().unwrap_or("");
            let digest = body_json["digest"].as_str().map(|s| s.to_string());
            guard.session.evict(addr, digest);
            Ok(json!({ "session": guard.session.snapshot() }))
        }
        (Method::Post, "/api/vm/evidence") => {
            let claim = body_json["claim"].as_str().unwrap_or("").to_string();
            let quote = body_json["quote"].as_str().unwrap_or("").to_string();
            let doc = body_json["doc"].as_str().map(|s| s.to_string());
            let AppState { store, session } = &mut *guard;
            let atom = session.record_evidence(store, claim, quote, doc.as_deref());
            Ok(json!({ "atom": atom, "session": session.snapshot() }))
        }
        (Method::Post, "/api/vm/verify") => {
            let quote = body_json["quote"].as_str().unwrap_or("");
            let doc = body_json["doc"].as_str();
            let check = guard.store.verify_quote(quote, doc);
            Ok(json!({
                "verification": check,
                "elapsed_us": t0.elapsed().as_micros() as u64,
            }))
        }
        (Method::Post, "/api/vm/gap") => {
            let q = body_json["question"].as_str().unwrap_or("").to_string();
            let g = guard.session.add_gap(q);
            Ok(json!({ "gap": g, "session": guard.session.snapshot() }))
        }
        (Method::Post, "/api/vm/reset") => {
            guard.session.reset();
            Ok(json!({ "session": guard.session.snapshot() }))
        }
        (Method::Post, "/api/eval") => {
            let script = body_json["script"].as_str().unwrap_or("");
            eval_script(&guard.store, script)
                .map(|steps| json!({ "steps": steps }))
                .map_err(|e| (400, e.to_string()))
        }
        (Method::Post, "/api/upsert") => {
            let doc_path = body_json["path"].as_str().unwrap_or("");
            let content = body_json["content"].as_str().unwrap_or("");
            if doc_path.is_empty() {
                Err((400, "missing `path`".into()))
            } else {
                guard
                    .store
                    .upsert_document(doc_path, content.as_bytes())
                    .map(|changed| json!({ "changed": changed, "stats": guard.store.stats() }))
                    .map_err(|e| (500, e.to_string()))
            }
        }
        (Method::Post, "/api/sleep") => {
            let opts = SleepOptions {
                compact: body_json["compact"].as_bool().unwrap_or(true),
                export_wiki: body_json["wiki"].as_bool().unwrap_or(true),
                summarize_with_llm: false,
                ..SleepOptions::default()
            };
            run_sleep(&mut guard.store, &opts, None)
                .map(|rep| json!({ "report": rep, "stats": guard.store.stats() }))
                .map_err(|e| (500, e.to_string()))
        }
        (Method::Post, "/api/ask") => {
            let q = body_json["question"].as_str().unwrap_or("");
            let budget = body_json["budget_tokens"].as_u64().unwrap_or(8192) as u32;
            let use_llm = body_json["use_llm"].as_bool().unwrap_or(false);
            if use_llm {
                let llm_cfg = LlmConfig::from_env();
                if !llm_cfg.is_configured() {
                    Err((400, "OPENAI_API_KEY / PAGEVM_API_KEY not configured".into()))
                } else {
                    let client = LlmClient::new(llm_cfg);
                    let cfg = AskConfig {
                        budget_tokens: budget,
                        ..AskConfig::default()
                    };
                    run_ask(&guard.store, &client, q, &cfg)
                        .map(|r| serde_json::to_value(r).unwrap())
                        .map_err(|e| (500, e.to_string()))
                }
            } else {
                let pack = build_offline_pack(&guard.store, q, budget);
                Ok(serde_json::to_value(pack).unwrap())
            }
        }
        _ => Err((404, format!("route not found: {path}"))),
    };
    drop(guard);

    let (status, payload) = match outcome {
        Ok(v) => (200, v),
        Err((code, msg)) => (code, json!({ "error": msg })),
    };

    let hdr = Header::from_bytes(
        &b"Content-Type"[..],
        &b"application/json; charset=utf-8"[..],
    )
    .unwrap();
    let resp = with_cors(
        Response::from_string(serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into()))
            .with_status_code(StatusCode(status))
            .with_header(hdr),
    );
    let _ = req.respond(resp);
}

fn with_cors<R: std::io::Read>(resp: Response<R>) -> Response<R> {
    resp.with_header(Header::from_bytes(&b"Access-Control-Allow-Origin"[..], &b"*"[..]).unwrap())
        .with_header(
            Header::from_bytes(
                &b"Access-Control-Allow-Methods"[..],
                &b"GET, POST, PUT, DELETE, OPTIONS"[..],
            )
            .unwrap(),
        )
        .with_header(
            Header::from_bytes(&b"Access-Control-Allow-Headers"[..], &b"Content-Type"[..]).unwrap(),
        )
}

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if qs.is_empty() {
        return map;
    }
    for pair in qs.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(url_decode(k), url_decode(v));
        } else if !pair.is_empty() {
            map.insert(url_decode(pair), String::new());
        }
    }
    map
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
