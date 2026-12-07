use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::engine::llm::{ChatMessage, LlmClient};
use crate::error::Result;
use crate::mmu::store::ConflictNotice;
use crate::mmu::VmStore;

#[derive(Debug, Clone)]
pub struct SleepOptions {
    pub compact: bool,
    pub min_dupe_len: usize,
    pub export_wiki: bool,
    pub summarize_with_llm: bool,
    pub max_llm_pages: usize,
}

impl Default for SleepOptions {
    fn default() -> Self {
        Self {
            compact: true,
            min_dupe_len: 120,
            export_wiki: true,
            summarize_with_llm: false,
            max_llm_pages: 40,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleepReport {
    pub compacted_segments: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub duplicate_blocks_found: usize,
    pub conflicts_detected: usize,
    pub summaries_generated: usize,
    pub wiki_files_written: usize,
    pub wiki_dir: Option<String>,
    pub elapsed_ms: f64,
}

/// Offline Sleep-Time Consolidation pass (`arXiv:2504.13171`):
/// 1. LSM compaction: merges delta `.pvm` segments, reclaims tombstones, recomputes global LCP duplicates.
/// 2. Conflict & version-override detection via frontmatter metadata (`supersedes`, `version`, `date`, `status`).
/// 3. Optional LLM summarization of top-level structural pages cached in `sleep_state.json`.
/// 4. Optional deterministic Obsidian-compatible Living Wiki compilation in `<store>/wiki/`.
pub fn run_sleep(
    store: &mut VmStore,
    opts: &SleepOptions,
    llm: Option<&LlmClient>,
) -> Result<SleepReport> {
    let t0 = Instant::now();
    let mut compacted_segments = 0usize;
    let mut bytes_before = 0u64;
    let mut bytes_after = 0u64;

    if opts.compact && store.stats().segment_count > 0 {
        let (cnt, before, after) = store.compact(opts.min_dupe_len)?;
        compacted_segments = cnt;
        bytes_before = before;
        bytes_after = after;
    }

    // 2. Detect version overrides, deprecated docs, duplicate titles, and LCP repeated blocks.
    let mut conflicts = Vec::new();
    let live = store.live_docs();

    type TitleEntry = (String, Option<String>, Option<String>);
    let mut by_title: BTreeMap<String, Vec<TitleEntry>> = BTreeMap::new();
    for d in &live {
        if let Some(ref sup) = d.metadata.supersedes {
            conflicts.push(ConflictNotice {
                kind: "version_override".to_string(),
                docs: vec![d.path.clone(), sup.clone()],
                detail: format!(
                    "`{}` (version={}, date={}) explicitly supersedes `{}`",
                    d.path,
                    d.metadata.version.as_deref().unwrap_or("n/a"),
                    d.metadata.date.as_deref().unwrap_or("n/a"),
                    sup
                ),
            });
        }
        if let Some(ref st) = d.metadata.status {
            let sl = st.to_ascii_lowercase();
            if sl.contains("deprecated") || sl.contains("superseded") || sl.contains("obsolete") {
                conflicts.push(ConflictNotice {
                    kind: "deprecated_doc".to_string(),
                    docs: vec![d.path.clone()],
                    detail: format!("`{}` is marked status `{st}`", d.path),
                });
            }
        }
        if let Some(ref title) = d.metadata.title {
            let norm_t = title.trim().to_ascii_lowercase();
            if norm_t.len() >= 4 {
                by_title.entry(norm_t).or_default().push((
                    d.path.clone(),
                    d.metadata.version.clone(),
                    d.metadata.date.clone(),
                ));
            }
        }
    }
    for (title, entries) in by_title {
        if entries.len() >= 2 {
            let docs: Vec<String> = entries.iter().map(|e| e.0.clone()).collect();
            let desc: Vec<String> = entries
                .iter()
                .map(|(p, v, dt)| {
                    format!(
                        "{p} (v={}, date={})",
                        v.as_deref().unwrap_or("?"),
                        dt.as_deref().unwrap_or("?")
                    )
                })
                .collect();
            conflicts.push(ConflictNotice {
                kind: "title_collision".to_string(),
                docs,
                detail: format!(
                    "Multiple documents share title \"{title}\": {}",
                    desc.join(" vs ")
                ),
            });
        }
    }

    let dupes = store.duplicates(32);
    for dup in dupes.iter().take(12) {
        let mut unique_docs: Vec<String> = dup.occurrences.iter().map(|o| o.0.clone()).collect();
        unique_docs.sort();
        unique_docs.dedup();
        if unique_docs.len() >= 2 {
            conflicts.push(ConflictNotice {
                kind: "duplicate_block".to_string(),
                docs: unique_docs,
                detail: format!(
                    "{}-byte exact block repeated {} times: \"{}\"",
                    dup.length,
                    dup.count,
                    dup.preview.chars().take(80).collect::<String>()
                ),
            });
        }
    }

    // 3. Optional LLM page summary consolidation (only summarizes pages not yet cached).
    let mut summaries_generated = 0usize;
    if opts.summarize_with_llm {
        if let Some(client) = llm {
            let targets: Vec<(String, String)> = store
                .live_docs()
                .iter()
                .flat_map(|d| d.pages.iter())
                .filter(|p| {
                    p.depth <= 1
                        && p.est_tokens >= 60
                        && !store.sleep_state().page_summaries.contains_key(&p.addr)
                })
                .take(opts.max_llm_pages)
                .map(|p| (p.addr.clone(), p.title.clone()))
                .collect();

            for (addr, title) in targets {
                if let Ok((_, content)) = store.read_page(&addr) {
                    let snippet: String = content.chars().take(4000).collect();
                    let msgs = vec![
                        ChatMessage {
                            role: "system".to_string(),
                            content: "Summarize the given document section in ONE crisp sentence (max 25 words) capturing key facts, numbers, symbols, or policy rules. No filler.".to_string(),
                        },
                        ChatMessage {
                            role: "user".to_string(),
                            content: format!("PAGE: {addr} (\"{title}\")\n\n{snippet}"),
                        },
                    ];
                    if let Ok(comp) = client.chat(&msgs, false) {
                        let s = comp.content.trim().replace('\n', " ");
                        if !s.is_empty() {
                            store.sleep_state_mut().page_summaries.insert(addr, s);
                            summaries_generated += 1;
                        }
                    }
                }
            }
        }
    }

    store.sleep_state_mut().conflicts = conflicts.clone();
    store.sleep_state_mut().last_sleep_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // 4. Deterministic Obsidian-compatible Living Wiki compilation.
    let mut wiki_files = Vec::new();
    let mut wiki_dir_str = None;
    if opts.export_wiki {
        let wiki_dir = store.root_dir().join("wiki");
        let docs_wiki_dir = wiki_dir.join("docs");
        fs::create_dir_all(&docs_wiki_dir)?;

        let stats = store.stats();
        let mut index_md = String::new();
        index_md.push_str("# PageVM Living Knowledge Wiki\n\n");
        index_md.push_str(&format!(
            "- **Live Documents**: {}\n- **Structural Pages**: {}\n- **Raw Corpus**: {} bytes\n- **Compressed `.pvm` Size**: {} bytes (`{:.1}%` of raw)\n- **Exact Duplicate Blocks (LCP)**: {}\n- **Conflicts / Version Notices**: {}\n\n",
            stats.live_docs,
            stats.total_pages,
            stats.live_raw_bytes,
            stats.total_pvm_bytes,
            stats.compression_ratio * 100.0,
            dupes.len(),
            conflicts.len()
        ));

        if !conflicts.is_empty() {
            index_md.push_str("## Version Overrides & Notices\n\n");
            for c in &conflicts {
                index_md.push_str(&format!("- **[{}]** {}\n", c.kind, c.detail));
            }
            index_md.push('\n');
        }

        index_md.push_str("## Documents\n\n");
        for d in store.live_docs() {
            let slug = sanitize_slug(&d.path);
            let card_rel = format!("docs/{slug}.md");
            index_md.push_str(&format!(
                "- [[{}|{}]] — `{}` ({} pages, ~{} tok",
                slug,
                d.pages[0].title,
                d.path,
                d.pages.len(),
                d.est_tokens
            ));
            if let Some(ref v) = d.metadata.version {
                index_md.push_str(&format!(", v{v}"));
            }
            if let Some(ref st) = d.metadata.status {
                index_md.push_str(&format!(", status: {st}"));
            }
            index_md.push_str(")\n");

            let mut card = String::new();
            card.push_str(&format!("# {}\n\n", d.pages[0].title));
            card.push_str(&format!(
                "- **Source**: `{}`\n- **Language**: `{}`\n- **SHA-256**: `{}`\n- **Lines**: {} | **Est. Tokens**: {}\n",
                d.path,
                d.language,
                &d.sha256[..12.min(d.sha256.len())],
                d.line_count,
                d.est_tokens
            ));
            if let Some(ref v) = d.metadata.version {
                card.push_str(&format!("- **Version**: `{v}`\n"));
            }
            if let Some(ref dt) = d.metadata.date {
                card.push_str(&format!("- **Date**: `{dt}`\n"));
            }
            if let Some(ref sup) = d.metadata.supersedes {
                card.push_str(&format!("- **Supersedes**: `{sup}`\n"));
            }
            if !d.metadata.tags.is_empty() {
                card.push_str(&format!("- **Tags**: {}\n", d.metadata.tags.join(", ")));
            }

            card.push_str("\n## Structural Page Table\n\n");
            for p in &d.pages {
                let indent = "  ".repeat(p.depth as usize);
                let note = store
                    .sleep_state()
                    .page_summaries
                    .get(&p.addr)
                    .cloned()
                    .unwrap_or_else(|| p.head_hint.clone());
                card.push_str(&format!(
                    "{indent}- `{}` **{}** (`{}`, L{}-L{}, ~{} tok)",
                    p.addr,
                    p.title,
                    p.kind.as_str(),
                    p.line_start,
                    p.line_end,
                    p.est_tokens
                ));
                if !note.is_empty() {
                    card.push_str(&format!(" — {note}"));
                }
                card.push('\n');
            }

            if let Ok(link_info) = store.links(&d.path) {
                if !link_info.outgoing.is_empty() {
                    card.push_str("\n## Outgoing References\n\n");
                    for r in &link_info.outgoing {
                        card.push_str(&format!(
                            "- L{}: `[{}]` `{}`\n",
                            r.source_line, r.kind, r.target
                        ));
                    }
                }
                if !link_info.incoming.is_empty() {
                    card.push_str("\n## Backlinks\n\n");
                    for r in &link_info.incoming {
                        card.push_str(&format!(
                            "- `{}`:L{} (`{}`)\n",
                            r.source_doc, r.source_line, r.kind
                        ));
                    }
                }
            }

            fs::write(wiki_dir.join(&card_rel), card)?;
            wiki_files.push(card_rel);
        }

        fs::write(wiki_dir.join("INDEX.md"), index_md)?;
        wiki_files.insert(0, "INDEX.md".to_string());
        wiki_dir_str = Some(wiki_dir.display().to_string());
    }

    store.sleep_state_mut().wiki_files = wiki_files.clone();
    store.save_sleep_state()?;

    Ok(SleepReport {
        compacted_segments,
        bytes_before,
        bytes_after,
        duplicate_blocks_found: dupes.len(),
        conflicts_detected: conflicts.len(),
        summaries_generated,
        wiki_files_written: wiki_files.len(),
        wiki_dir: wiki_dir_str,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

fn sanitize_slug(path: &str) -> String {
    let p = Path::new(path).to_string_lossy();
    p.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
