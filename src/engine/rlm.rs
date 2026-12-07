use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{PageVmError, Result};
use crate::mmu::VmStore;

/// Output from a single statement inside a deterministic PageVM RLM query script.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RlmStepOutput {
    pub line: usize,
    pub expr: String,
    pub elapsed_us: u64,
    pub result: Value,
}

/// Safe, sandboxed programmable query runtime inspired by Recursive Language Models
/// (`arXiv:2512.24601`). Allows executing multi-step inspection expressions directly over
/// the compressed `.pvm` address space with zero shell/filesystem side effects.
///
/// Supported statements (one per line or `;`-separated):
/// - `stat()`
/// - `count("pattern")` / `icount("pattern")`
/// - `locate("pattern", 10)` / `ilocate("pattern", 10)`
/// - `search("query", 8)`
/// - `regex("expr", 10)`
/// - `tree()` / `tree("path_prefix", 2)`
/// - `read("doc.md#p1")` / `doc("doc.md")`
/// - `lines("doc.md", 1, 40)`
/// - `peek("doc.md", 120, 80)`
/// - `links("doc.md")`
/// - `verify("verbatim quote")`
/// - `next("prefix", 32, 8)`
/// - `dupes(10)`
pub fn eval_script(store: &VmStore, script: &str) -> Result<Vec<RlmStepOutput>> {
    let mut outputs = Vec::new();
    for (idx, raw_line) in script.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        for stmt in split_top_level_semicolons(trimmed) {
            let s = stmt.trim();
            if s.is_empty() {
                continue;
            }
            let t0 = Instant::now();
            let result = eval_single(store, s)?;
            outputs.push(RlmStepOutput {
                line: idx + 1,
                expr: s.to_string(),
                elapsed_us: t0.elapsed().as_micros() as u64,
                result,
            });
        }
    }
    Ok(outputs)
}

fn eval_single(store: &VmStore, expr: &str) -> Result<Value> {
    let open = expr
        .find('(')
        .ok_or_else(|| PageVmError::InvalidQuery(format!("expected function call: `{expr}`")))?;
    if !expr.ends_with(')') {
        return Err(PageVmError::InvalidQuery(format!(
            "missing closing `)` in `{expr}`"
        )));
    }
    let func = expr[..open].trim().to_ascii_lowercase();
    let arg_str = &expr[open + 1..expr.len() - 1];
    let args = parse_args(arg_str)?;

    match func.as_str() {
        "stat" | "stats" => Ok(serde_json::to_value(store.stats())?),
        "count" => {
            let pat = req_str(&args, 0, "count")?;
            Ok(json!({ "pattern": pat, "count": store.count(pat, false) }))
        }
        "icount" => {
            let pat = req_str(&args, 0, "icount")?;
            Ok(json!({ "pattern": pat, "count": store.count(pat, true) }))
        }
        "locate" => {
            let pat = req_str(&args, 0, "locate")?;
            let limit = opt_usize(&args, 1, 10);
            let ctx = opt_usize(&args, 2, 70) as u32;
            let (total, hits) = store.locate(pat, false, limit, ctx);
            Ok(json!({ "total": total, "hits": hits }))
        }
        "ilocate" => {
            let pat = req_str(&args, 0, "ilocate")?;
            let limit = opt_usize(&args, 1, 10);
            let ctx = opt_usize(&args, 2, 70) as u32;
            let (total, hits) = store.locate(pat, true, limit, ctx);
            Ok(json!({ "total": total, "hits": hits }))
        }
        "search" | "search_pages" => {
            let q = req_str(&args, 0, "search")?;
            let limit = opt_usize(&args, 1, 8);
            Ok(serde_json::to_value(store.search_pages(q, true, limit))?)
        }
        "regex" => {
            let pat = req_str(&args, 0, "regex")?;
            let limit = opt_usize(&args, 1, 10);
            Ok(serde_json::to_value(store.regex_search(pat, limit, 70)?)?)
        }
        "tree" => {
            let filter = args.first().and_then(|v| v.as_str());
            let max_depth = opt_usize(&args, 1, 3) as u8;
            let mut docs_out = Vec::new();
            for d in store.live_docs() {
                if let Some(f) = filter {
                    if !f.is_empty() && !d.path.contains(f) {
                        continue;
                    }
                }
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
                            "lines": [p.line_start, p.line_end],
                            "est_tokens": p.est_tokens,
                            "summary": store.sleep_state().page_summaries.get(&p.addr),
                        })
                    })
                    .collect();
                docs_out.push(json!({
                    "path": d.path,
                    "language": d.language,
                    "est_tokens": d.est_tokens,
                    "pages": pages,
                }));
            }
            Ok(Value::Array(docs_out))
        }
        "read" | "page_in" => {
            let addr = req_str(&args, 0, "read")?;
            let (page, content) = store.read_page(addr)?;
            Ok(json!({ "page": page, "content": content }))
        }
        "doc" => {
            let path = req_str(&args, 0, "doc")?;
            Ok(json!({ "path": path, "content": store.read_doc(path)? }))
        }
        "lines" => {
            let path = req_str(&args, 0, "lines")?;
            let start = opt_usize(&args, 1, 1) as u32;
            let end = opt_usize(&args, 2, start as usize + 40) as u32;
            Ok(json!({ "path": path, "content": store.read_lines(path, start, end)? }))
        }
        "peek" => {
            let path = req_str(&args, 0, "peek")?;
            let offset = opt_usize(&args, 1, 0) as u32;
            let radius = opt_usize(&args, 2, 120) as u32;
            Ok(json!({ "path": path, "offset": offset, "content": store.peek(path, offset, radius)? }))
        }
        "links" => {
            let path = req_str(&args, 0, "links")?;
            Ok(serde_json::to_value(store.links(path)?)?)
        }
        "verify" => {
            let quote = req_str(&args, 0, "verify")?;
            let doc_filter = args.get(1).and_then(|v| v.as_str());
            Ok(serde_json::to_value(store.verify_quote(quote, doc_filter))?)
        }
        "next" => {
            let prefix = req_str(&args, 0, "next")?;
            let span = opt_usize(&args, 1, 32);
            let top_k = opt_usize(&args, 2, 10);
            let (total, conts) = store.next_continuations(prefix, span, top_k);
            Ok(json!({ "total": total, "continuations": conts }))
        }
        "dupes" => {
            let limit = opt_usize(&args, 0, 10);
            Ok(serde_json::to_value(store.duplicates(limit))?)
        }
        _ => Err(PageVmError::InvalidQuery(format!(
            "unknown RLM function `{func}` (supported: stat, count, icount, locate, ilocate, search, regex, tree, read, doc, lines, peek, links, verify, next, dupes)"
        ))),
    }
}

fn req_str<'a>(args: &'a [Value], idx: usize, fn_name: &str) -> Result<&'a str> {
    args.get(idx).and_then(|v| v.as_str()).ok_or_else(|| {
        PageVmError::InvalidQuery(format!("{fn_name}() expects string argument #{idx}"))
    })
}

fn opt_usize(args: &[Value], idx: usize, default: usize) -> usize {
    args.get(idx)
        .and_then(|v| v.as_u64())
        .map(|u| u as usize)
        .unwrap_or(default)
}

fn split_top_level_semicolons(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0usize;
    for (i, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ';' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn parse_args(s: &str) -> Result<Vec<Value>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut raw_tokens = Vec::new();

    for ch in trimmed.chars() {
        if let Some(q) = in_quote {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                in_quote = Some(ch);
                cur.push(ch);
            }
            ',' => {
                raw_tokens.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if in_quote.is_some() {
        return Err(PageVmError::InvalidQuery(
            "unterminated string literal".into(),
        ));
    }
    if !cur.trim().is_empty() {
        raw_tokens.push(cur.trim().to_string());
    }

    for tok in raw_tokens {
        // Strip optional `key=value` label for ergonomics.
        let val_str = if !tok.starts_with('"') && !tok.starts_with('\'') {
            if let Some((k, v)) = tok.split_once('=') {
                if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    v.trim()
                } else {
                    tok.as_str()
                }
            } else {
                tok.as_str()
            }
        } else {
            tok.as_str()
        };

        if val_str.starts_with('"') && val_str.ends_with('"') && val_str.len() >= 2 {
            let parsed: String = serde_json::from_str(val_str)?;
            args.push(Value::String(parsed));
        } else if val_str.starts_with('\'') && val_str.ends_with('\'') && val_str.len() >= 2 {
            args.push(Value::String(val_str[1..val_str.len() - 1].to_string()));
        } else if let Ok(n) = val_str.parse::<u64>() {
            args.push(Value::Number(n.into()));
        } else if val_str == "true" {
            args.push(Value::Bool(true));
        } else if val_str == "false" {
            args.push(Value::Bool(false));
        } else {
            args.push(Value::String(val_str.to_string()));
        }
    }
    Ok(args)
}
