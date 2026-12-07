use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::engine::llm::{ChatMessage, LlmClient, TokenUsage};
use crate::engine::pager::{EvidenceAtom, InfoGap, VirtualMemorySession};
use crate::error::{PageVmError, Result};
use crate::mmu::{PageSearchHit, VmStore};

#[derive(Debug, Clone)]
pub struct AskConfig {
    pub budget_tokens: u32,
    pub max_steps: usize,
    pub max_recursion_depth: usize,
    pub max_sub_queries: usize,
}

impl Default for AskConfig {
    fn default() -> Self {
        Self {
            budget_tokens: 8192,
            max_steps: 10,
            max_recursion_depth: 2,
            max_sub_queries: 6,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceStep {
    pub step: usize,
    pub action: String,
    pub thought: String,
    pub args: Value,
    pub observation_preview: String,
    pub ram_used_tokens: u32,
    pub ram_budget_tokens: u32,
    pub verified_evidence: usize,
    pub open_gaps: usize,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResult {
    pub question: String,
    pub mode: String, // "memr3_rlm" | "offline_pack"
    pub answer: String,
    pub evidence: Vec<EvidenceAtom>,
    pub gaps: Vec<InfoGap>,
    pub trace: Vec<TraceStep>,
    pub usage: TokenUsage,
    pub elapsed_ms: f64,
    pub verified_citations: usize,
    pub unverified_citations: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflinePack {
    pub question: String,
    pub hits: Vec<PageSearchHit>,
    pub mounted_pages: Vec<String>,
    pub ram_used_tokens: u32,
    pub ram_budget_tokens: u32,
    pub rendered_context: String,
    pub elapsed_ms: f64,
}

/// Deterministic zero-LLM virtual memory pack builder:
/// searches the compressed FM-Index, ranks intact structural pages, and mounts as many
/// top pages as fit cleanly inside `budget_tokens` (descending to child pages if a root is huge).
pub fn build_offline_pack(store: &VmStore, question: &str, budget_tokens: u32) -> OfflinePack {
    let t0 = Instant::now();
    let hits = store.search_pages(question, true, 12);
    let mut vm = VirtualMemorySession::new(budget_tokens);
    let mut mounted = Vec::new();

    for hit in &hits {
        if vm.used_tokens() + hit.est_tokens <= budget_tokens
            && vm.page_in(store, &hit.page_addr, true).is_ok()
        {
            mounted.push(hit.page_addr.clone());
        }
    }

    OfflinePack {
        question: question.to_string(),
        hits,
        mounted_pages: mounted,
        ram_used_tokens: vm.used_tokens(),
        ram_budget_tokens: budget_tokens,
        rendered_context: vm.render_prompt_state(),
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

const SYSTEM_PROMPT: &str = r#"You are PageVM, an OS-style Virtual Memory reasoning engine backed by a lossless compressed FM-Index and native structural Page Table (zero chunks, zero vectors).

You operate in a strict MemR³ closed-loop state machine (`retrieve -> page_in -> reflect/record_evidence -> evict -> answer`) with optional RLM recursive `sub_query` fan-outs.

You MUST reply with a single valid JSON object (no markdown fences) containing:
{
  "thought": "brief reasoning about current evidence vs open gaps",
  "action": "<action_name>",
  "args": { ... }
}

Available actions:
1. "tree"            args: {"filter": "optional path substr", "max_depth": 2}
2. "search_pages"    args: {"query": "terms or \"exact phrase\"", "limit": 8}
3. "locate"          args: {"pattern": "exact substring / symbol / error code", "case_insensitive": true, "limit": 12}
4. "page_in"         args: {"addr": "path/to/doc.md#p3", "pin": false}
5. "read_lines"      args: {"doc": "path/to/doc.md", "start": 1, "end": 60}
6. "links"           args: {"doc": "path/to/doc.md"}
7. "record_evidence" args: {"claim": "concise fact", "quote": "EXACT verbatim substring copied from page", "doc": "optional path"}
8. "evict"           args: {"addr": "path/to/doc.md#p3", "digest": "short 1-line summary of digested page"}
9. "add_gap"         args: {"question": "unresolved sub-question"}
10. "resolve_gap"    args: {"id": 1, "resolution": "answer", "evidence_ids": [1], "unanswerable": false}
11. "sub_query"      args: {"addrs": ["doc1#p2", "doc2#p4"], "question": "focused sub-question for recursive worker"}
12. "answer"         args: {"text": "final grounded answer citing exact [doc#pN:Lline] evidence"}

Rules:
- ALWAYS check `version` / `supersedes` / `date` conflicts across docs if multiple versions exist.
- Copy `quote` VERBATIM in `record_evidence` — PageVM automatically verifies every quote against the FM-Index.
- Use `evict` (Context GC) after recording evidence from a large page to keep RAM lean.
- Only call `answer` once all open gaps are resolved or marked unanswerable."#;

/// Run the autonomous closed-loop MemR³ + RLM reasoning controller using an OpenAI-compatible LLM.
pub fn run_ask(
    store: &VmStore,
    client: &LlmClient,
    question: &str,
    cfg: &AskConfig,
) -> Result<AskResult> {
    let t_start = Instant::now();
    let mut vm = VirtualMemorySession::new(cfg.budget_tokens);
    vm.add_gap(question.to_string());

    let mut trace = Vec::new();
    let mut total_usage = TokenUsage::default();
    let mut sub_queries_used = 0usize;

    // Seed initial compact corpus directory overview (never raw dumps).
    let docs_overview: Vec<String> = store
        .live_docs()
        .iter()
        .take(40)
        .map(|d| {
            let mut tags = String::new();
            if let Some(ref v) = d.metadata.version {
                tags.push_str(&format!(" v={v}"));
            }
            if let Some(ref dt) = d.metadata.date {
                tags.push_str(&format!(" date={dt}"));
            }
            if let Some(ref sup) = d.metadata.supersedes {
                tags.push_str(&format!(" supersedes={sup}"));
            }
            if let Some(ref st) = d.metadata.status {
                tags.push_str(&format!(" status={st}"));
            }
            format!(
                "- {} ({}, {} pages, ~{} tok{})",
                d.path,
                d.language,
                d.pages.len(),
                d.est_tokens,
                tags
            )
        })
        .collect();
    let catalog_str = format!(
        "CORPUS CATALOG ({} docs total, showing first {}):\n{}",
        store.manifest().docs.len(),
        docs_overview.len(),
        docs_overview.join("\n")
    );

    let mut recent_observations: Vec<String> = Vec::new();
    let mut final_answer: Option<String> = None;

    for step in 1..=cfg.max_steps {
        let step_t0 = Instant::now();
        let obs_block = if recent_observations.is_empty() {
            "(no tool outputs yet — start with search_pages, locate, or tree)".to_string()
        } else {
            let keep = recent_observations.len().saturating_sub(4);
            recent_observations[keep..].join("\n\n")
        };

        let user_prompt = format!(
            "USER QUESTION: {question}\nSTEP: {step} / {}\n\n{catalog_str}\n\n{}\n\n=== RECENT TOOL OBSERVATIONS ===\n{obs_block}\n\nDecide your next single JSON action.",
            cfg.max_steps,
            vm.render_prompt_state()
        );

        let msgs = vec![
            ChatMessage {
                role: "system".to_string(),
                content: SYSTEM_PROMPT.to_string(),
            },
            ChatMessage {
                role: "user".to_string(),
                content: user_prompt,
            },
        ];

        let comp = client.chat(&msgs, true)?;
        total_usage.prompt_tokens += comp.usage.prompt_tokens;
        total_usage.completion_tokens += comp.usage.completion_tokens;
        total_usage.total_tokens += comp.usage.total_tokens;

        let parsed = parse_json_object(&comp.content)?;
        let thought = parsed["thought"].as_str().unwrap_or("").to_string();
        let action = parsed["action"]
            .as_str()
            .unwrap_or("answer")
            .to_ascii_lowercase();
        let args = parsed["args"].clone();

        if action == "answer" {
            let ans = args["text"]
                .as_str()
                .or_else(|| parsed["text"].as_str())
                .unwrap_or(&comp.content)
                .to_string();
            trace.push(TraceStep {
                step,
                action: "answer".to_string(),
                thought,
                args: json!({ "chars": ans.len() }),
                observation_preview: "Final answer synthesized.".to_string(),
                ram_used_tokens: vm.used_tokens(),
                ram_budget_tokens: vm.budget_tokens(),
                verified_evidence: vm.evidence().iter().filter(|e| e.verified_by_fm).count(),
                open_gaps: vm.open_gap_count(),
                elapsed_ms: step_t0.elapsed().as_secs_f64() * 1000.0,
            });
            final_answer = Some(ans);
            break;
        }

        let obs = execute_action(
            store,
            client,
            &mut vm,
            &action,
            &args,
            cfg,
            &mut sub_queries_used,
            &mut total_usage,
        );
        let preview: String = obs.chars().take(260).collect();
        recent_observations.push(format!("[Step {step} `{action}`]\n{obs}"));

        trace.push(TraceStep {
            step,
            action,
            thought,
            args,
            observation_preview: preview,
            ram_used_tokens: vm.used_tokens(),
            ram_budget_tokens: vm.budget_tokens(),
            verified_evidence: vm.evidence().iter().filter(|e| e.verified_by_fm).count(),
            open_gaps: vm.open_gap_count(),
            elapsed_ms: step_t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let answer = match final_answer {
        Some(a) => a,
        None => {
            // Final synthesis pass if max_steps reached before explicit `answer`.
            let msgs = vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: "Synthesize a concise, strictly grounded answer using ONLY the verified evidence and resident pages below. Cite [doc#pN:Lline]. Explicitly note any unresolved gaps.".to_string(),
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: format!("QUESTION: {question}\n\n{}", vm.render_prompt_state()),
                },
            ];
            let comp = client.chat(&msgs, false)?;
            total_usage.prompt_tokens += comp.usage.prompt_tokens;
            total_usage.completion_tokens += comp.usage.completion_tokens;
            total_usage.total_tokens += comp.usage.total_tokens;
            comp.content
        }
    };

    let verified_citations = vm.evidence().iter().filter(|e| e.verified_by_fm).count();
    let unverified_citations = vm.evidence().len() - verified_citations;

    Ok(AskResult {
        question: question.to_string(),
        mode: "memr3_rlm".to_string(),
        answer,
        evidence: vm.evidence().to_vec(),
        gaps: vm.gaps().to_vec(),
        trace,
        usage: total_usage,
        elapsed_ms: t_start.elapsed().as_secs_f64() * 1000.0,
        verified_citations,
        unverified_citations,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_action(
    store: &VmStore,
    client: &LlmClient,
    vm: &mut VirtualMemorySession,
    action: &str,
    args: &Value,
    cfg: &AskConfig,
    sub_queries_used: &mut usize,
    total_usage: &mut TokenUsage,
) -> String {
    match action {
        "tree" => {
            let filter = args["filter"].as_str().unwrap_or("");
            let max_depth = args["max_depth"].as_u64().unwrap_or(2) as u8;
            let mut lines = Vec::new();
            for d in store.live_docs() {
                if !filter.is_empty() && !d.path.contains(filter) {
                    continue;
                }
                lines.push(format!("DOC {} ({} tok)", d.path, d.est_tokens));
                for p in d.pages.iter().filter(|p| p.depth <= max_depth) {
                    let indent = "  ".repeat(p.depth as usize);
                    let sum = store
                        .sleep_state()
                        .page_summaries
                        .get(&p.addr)
                        .map(|s| format!(" — {s}"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "{indent}{} [{}] \"{}\" L{}-L{} (~{} tok){sum}",
                        p.addr,
                        p.kind.as_str(),
                        p.title,
                        p.line_start,
                        p.line_end,
                        p.est_tokens
                    ));
                }
                if lines.len() >= 120 {
                    lines.push("... (truncated; pass a narrower `filter`)".into());
                    break;
                }
            }
            lines.join("\n")
        }
        "search_pages" => {
            let q = args["query"].as_str().unwrap_or("");
            let limit = args["limit"].as_u64().unwrap_or(8).min(20) as usize;
            let hits = store.search_pages(q, true, limit);
            if hits.is_empty() {
                return format!("No pages matched `{q}`. Try shorter keywords or `tree`.");
            }
            hits.iter()
                .map(|h| {
                    format!(
                        "- {} \"{}\" [{}] L{}-L{} (~{} tok, score={:.2}, terms={:?}) | {}",
                        h.page_addr,
                        h.title,
                        h.kind,
                        h.line_start,
                        h.line_end,
                        h.est_tokens,
                        h.score,
                        h.matched_terms,
                        h.snippet
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "locate" => {
            let pat = args["pattern"].as_str().unwrap_or("");
            let ci = args["case_insensitive"].as_bool().unwrap_or(true);
            let limit = args["limit"].as_u64().unwrap_or(10).min(25) as usize;
            let (total, hits) = store.locate(pat, ci, limit, 70);
            if hits.is_empty() {
                return format!("0 exact matches for `{pat}`.");
            }
            let body = hits
                .iter()
                .map(|h| {
                    format!(
                        "- {}:L{} ({}) | {}",
                        h.page_addr, h.line, h.page_title, h.snippet
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("Total matches: {total} (showing {}):\n{body}", hits.len())
        }
        "page_in" => {
            let addr = args["addr"].as_str().unwrap_or("");
            let pin = args["pin"].as_bool().unwrap_or(false);
            match vm.page_in(store, addr, pin) {
                Ok(out) => format!(
                    "Mounted {} (L{}-L{}, ~{} tok, already_resident={}, auto_evicted={:?}, RAM={}/{}).",
                    out.page_addr,
                    out.line_start,
                    out.line_end,
                    out.est_tokens,
                    out.already_resident,
                    out.auto_evicted,
                    out.ram_used_tokens,
                    out.ram_budget_tokens
                ),
                Err(e) => format!("page_in failed: {e}"),
            }
        }
        "read_lines" => {
            let doc = args["doc"].as_str().unwrap_or("");
            let start = args["start"].as_u64().unwrap_or(1) as u32;
            let end = args["end"].as_u64().unwrap_or(start as u64 + 60) as u32;
            match store.read_lines(doc, start, end.min(start + 150)) {
                Ok(text) => text,
                Err(e) => format!("read_lines failed: {e}"),
            }
        }
        "links" => {
            let doc = args["doc"].as_str().unwrap_or("");
            match store.links(doc) {
                Ok(l) => serde_json::to_string_pretty(&l).unwrap_or_default(),
                Err(e) => format!("links failed: {e}"),
            }
        }
        "record_evidence" => {
            let claim = args["claim"].as_str().unwrap_or("").to_string();
            let quote = args["quote"].as_str().unwrap_or("").to_string();
            let doc = args["doc"].as_str();
            let atom = vm.record_evidence(store, claim, quote, doc);
            if atom.verified_by_fm {
                format!(
                    "Recorded E{} [VERIFIED by FM-Index at {}:L{}].",
                    atom.id, atom.page_addr, atom.line
                )
            } else {
                format!(
                    "WARNING: E{} quote NOT found verbatim in FM-Index! Re-check exact text from the page.",
                    atom.id
                )
            }
        }
        "evict" => {
            let addr = args["addr"].as_str().unwrap_or("");
            let digest = args["digest"].as_str().map(|s| s.to_string());
            match vm.evict(addr, digest) {
                Some(st) => format!(
                    "Evicted {} (retained evidence={:?}). RAM now {}/{}.",
                    st.addr,
                    st.retained_evidence_ids,
                    vm.used_tokens(),
                    vm.budget_tokens()
                ),
                None => format!("Page `{addr}` is not currently resident in RAM."),
            }
        }
        "add_gap" => {
            let q = args["question"].as_str().unwrap_or("").to_string();
            let g = vm.add_gap(q);
            format!("Added open gap G{}: {}", g.id, g.question)
        }
        "resolve_gap" => {
            let id = args["id"].as_u64().unwrap_or(0) as u32;
            let res = args["resolution"].as_str().unwrap_or("").to_string();
            let eids: Vec<u32> = args["evidence_ids"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64().map(|u| u as u32))
                        .collect()
                })
                .unwrap_or_default();
            let unans = args["unanswerable"].as_bool().unwrap_or(false);
            match vm.resolve_gap(id, res, eids, unans) {
                Some(g) => format!("Updated gap G{} -> {:?}", g.id, g.status),
                None => format!("Gap G{id} not found."),
            }
        }
        "sub_query" => {
            if cfg.max_recursion_depth == 0 || *sub_queries_used >= cfg.max_sub_queries {
                return "Recursive sub_query limit reached; answer directly or use page_in.".into();
            }
            let sub_q = args["question"].as_str().unwrap_or("");
            let addrs: Vec<String> = args["addrs"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if addrs.is_empty() || sub_q.is_empty() {
                return "sub_query requires non-empty `addrs` and `question`.".into();
            }
            let mut slice_buf = String::new();
            let mut tok_sum = 0u32;
            for addr in addrs.iter().take(6) {
                if let Ok((pm, content)) = store.read_page(addr) {
                    if tok_sum + pm.est_tokens > cfg.budget_tokens {
                        break;
                    }
                    tok_sum += pm.est_tokens;
                    slice_buf.push_str(&format!(
                        "\n--- {} (L{}-L{}) ---\n{}\n",
                        pm.addr, pm.line_start, pm.line_end, content
                    ));
                }
            }
            if slice_buf.is_empty() {
                return "No valid pages could be loaded for sub_query.".into();
            }
            *sub_queries_used += 1;
            let msgs = vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: "You are a focused RLM sub-worker. Answer ONLY from the provided pages and include exact verbatim quotes with [page_addr] so the parent controller can verify them via FM-Index.".to_string(),
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: format!("SUB-QUESTION: {sub_q}\n{slice_buf}"),
                },
            ];
            match client.chat(&msgs, false) {
                Ok(comp) => {
                    total_usage.prompt_tokens += comp.usage.prompt_tokens;
                    total_usage.completion_tokens += comp.usage.completion_tokens;
                    total_usage.total_tokens += comp.usage.total_tokens;
                    format!(
                        "RLM sub_query #{sub_queries_used} result:\n{}",
                        comp.content
                    )
                }
                Err(e) => format!("sub_query failed: {e}"),
            }
        }
        other => format!("Unknown action `{other}`."),
    }
}

fn parse_json_object(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Ok(v);
        }
    }
    // Strip markdown ```json ... ``` wrapper if a provider ignores response_format.
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end > start {
            if let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                if v.is_object() {
                    return Ok(v);
                }
            }
        }
    }
    Err(PageVmError::Llm(format!(
        "model did not return a valid JSON action object: {trimmed}"
    )))
}
