use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{PageVmError, Result};
use crate::mmu::VmStore;

/// Active un-shredded structural page mounted in LLM working memory (RAM).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResidentPage {
    pub addr: String,
    pub doc_path: String,
    pub title: String,
    pub kind: String,
    pub line_start: u32,
    pub line_end: u32,
    pub est_tokens: u32,
    pub pinned: bool,
    pub loaded_at_tick: u64,
    pub last_access_tick: u64,
    pub content: String,
}

/// Compact masked stub left behind after Context GC evicts a digested page (MemR³).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictedStub {
    pub addr: String,
    pub title: String,
    pub line_start: u32,
    pub line_end: u32,
    pub digest: String,
    pub retained_evidence_ids: Vec<u32>,
    pub evicted_at_tick: u64,
}

/// Atomic grounded fact verified directly against the compressed FM-Index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceAtom {
    pub id: u32,
    pub claim: String,
    pub quote: String,
    pub doc_path: String,
    pub page_addr: String,
    pub line: u32,
    pub verified_by_fm: bool,
    pub recorded_at_tick: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapStatus {
    Open,
    Resolved,
    Unanswerable,
}

/// Explicit unresolved sub-question tracked by the MemR³ Evidence-Gap State Machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfoGap {
    pub id: u32,
    pub question: String,
    pub status: GapStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default)]
    pub supporting_evidence_ids: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageInOutcome {
    pub page_addr: String,
    pub already_resident: bool,
    pub est_tokens: u32,
    pub line_start: u32,
    pub line_end: u32,
    pub auto_evicted: Vec<String>,
    pub ram_used_tokens: u32,
    pub ram_budget_tokens: u32,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub tick: u64,
    pub budget_tokens: u32,
    pub used_tokens: u32,
    pub utilization_pct: f64,
    pub page_faults: u64,
    pub page_hits: u64,
    pub evictions: u64,
    /// Distinct documents touched via `page_in` during this session (sum of full-document est. tokens).
    #[serde(default)]
    pub touched_doc_tokens: u64,
    /// Distinct structural pages mounted at least once during this session.
    #[serde(default)]
    pub unique_pages_mounted: usize,
    /// Estimated tokens avoided by mounting selective structural pages instead of full documents
    /// (per-document mounted sum is clamped to full-doc tokens so nested parent+child mounts never inflate savings).
    #[serde(default)]
    pub doc_tokens_avoided: u64,
    /// Cumulative estimated tokens released from working RAM via explicit or LRU Context GC eviction.
    #[serde(default)]
    pub tokens_reclaimed_by_gc: u64,
    pub resident_pages: Vec<ResidentPageSummary>,
    pub evicted_stubs: Vec<EvictedStub>,
    pub evidence: Vec<EvidenceAtom>,
    pub gaps: Vec<InfoGap>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResidentPageSummary {
    pub addr: String,
    pub title: String,
    pub lines: String,
    pub est_tokens: u32,
    pub pinned: bool,
    pub last_access_tick: u64,
}

/// OS-style Virtual Memory working-set manager combined with a MemR³ Evidence-Gap State Machine
/// (`arXiv:2512.20237`):
/// - Enforces strict RAM token budgets with pin/unpin and automatic LRU eviction
/// - Tracks grounded `EvidenceAtom`s verified verbatim via FM-Index backward search
/// - Tracks open/resolved `InfoGap`s for closed-loop reflective retrieval
/// - Replaces digested raw pages with compact masked stubs (Context GC)
#[derive(Debug, Clone)]
pub struct VirtualMemorySession {
    budget_tokens: u32,
    tick: u64,
    next_evidence_id: u32,
    next_gap_id: u32,
    page_faults: u64,
    page_hits: u64,
    evictions: u64,
    touched_docs: BTreeMap<String, u32>,
    mounted_pages_ever: BTreeMap<String, (String, u32)>, // page_addr -> (doc_path, est_tokens)
    tokens_reclaimed_by_gc: u64,
    resident: BTreeMap<String, ResidentPage>,
    evicted: BTreeMap<String, EvictedStub>,
    evidence: Vec<EvidenceAtom>,
    gaps: Vec<InfoGap>,
}

impl VirtualMemorySession {
    pub fn new(budget_tokens: u32) -> Self {
        Self {
            budget_tokens: budget_tokens.max(256),
            tick: 0,
            next_evidence_id: 1,
            next_gap_id: 1,
            page_faults: 0,
            page_hits: 0,
            evictions: 0,
            touched_docs: BTreeMap::new(),
            mounted_pages_ever: BTreeMap::new(),
            tokens_reclaimed_by_gc: 0,
            resident: BTreeMap::new(),
            evicted: BTreeMap::new(),
            evidence: Vec::new(),
            gaps: Vec::new(),
        }
    }

    pub fn budget_tokens(&self) -> u32 {
        self.budget_tokens
    }

    pub fn set_budget_tokens(&mut self, budget: u32) {
        self.budget_tokens = budget.max(256);
    }

    pub fn used_tokens(&self) -> u32 {
        self.resident.values().map(|p| p.est_tokens).sum()
    }

    pub fn evidence(&self) -> &[EvidenceAtom] {
        &self.evidence
    }

    pub fn gaps(&self) -> &[InfoGap] {
        &self.gaps
    }

    pub fn open_gap_count(&self) -> usize {
        self.gaps
            .iter()
            .filter(|g| g.status == GapStatus::Open)
            .count()
    }

    pub fn reset(&mut self) {
        self.tick = 0;
        self.next_evidence_id = 1;
        self.next_gap_id = 1;
        self.page_faults = 0;
        self.page_hits = 0;
        self.evictions = 0;
        self.touched_docs.clear();
        self.mounted_pages_ever.clear();
        self.tokens_reclaimed_by_gc = 0;
        self.resident.clear();
        self.evicted.clear();
        self.evidence.clear();
        self.gaps.clear();
    }

    /// Mount an intact structural page from the compressed `.pvm` store into working memory.
    /// Automatically runs LRU eviction on oldest unpinned pages if the RAM budget would overflow.
    pub fn page_in(
        &mut self,
        store: &VmStore,
        page_addr: &str,
        pin: bool,
    ) -> Result<PageInOutcome> {
        self.tick += 1;
        let now = self.tick;

        // Normalize bare document path to `#p0`.
        let (page_meta, content) = store.read_page(page_addr)?;
        let canonical = page_meta.addr.clone();

        if let Some(existing) = self.resident.get_mut(&canonical) {
            existing.last_access_tick = now;
            if pin {
                existing.pinned = true;
            }
            self.page_hits += 1;
            let content_clone = existing.content.clone();
            let tokens = existing.est_tokens;
            let ls = existing.line_start;
            let le = existing.line_end;
            return Ok(PageInOutcome {
                page_addr: canonical,
                already_resident: true,
                est_tokens: tokens,
                line_start: ls,
                line_end: le,
                auto_evicted: Vec::new(),
                ram_used_tokens: self.used_tokens(),
                ram_budget_tokens: self.budget_tokens,
                content: content_clone,
            });
        }

        if page_meta.est_tokens > self.budget_tokens {
            let child_hint = if !page_meta.children.is_empty() {
                let doc = canonical
                    .rsplit_once("#p")
                    .map(|x| x.0)
                    .unwrap_or(&canonical);
                let list: Vec<String> = page_meta
                    .children
                    .iter()
                    .take(6)
                    .map(|c| format!("{doc}#p{c}"))
                    .collect();
                format!("; page-in smaller child pages instead: {}", list.join(", "))
            } else {
                "; use read_lines() for a narrower window or raise budget_tokens".to_string()
            };
            return Err(PageVmError::BudgetExceeded(format!(
                "page {canonical} needs ~{} tokens, exceeding RAM budget {}{}",
                page_meta.est_tokens, self.budget_tokens, child_hint
            )));
        }

        // Auto-evict LRU unpinned pages until the incoming page fits.
        let mut auto_evicted = Vec::new();
        while self.used_tokens() + page_meta.est_tokens > self.budget_tokens {
            let victim = self
                .resident
                .values()
                .filter(|p| !p.pinned)
                .min_by_key(|p| p.last_access_tick)
                .map(|p| p.addr.clone());
            match victim {
                Some(v_addr) => {
                    self.evict(
                        &v_addr,
                        Some("auto-evicted (LRU) to satisfy RAM budget".into()),
                    );
                    auto_evicted.push(v_addr);
                }
                None => {
                    return Err(PageVmError::BudgetExceeded(format!(
                        "all resident pages are pinned ({} / {} tokens); evict or unpin a page before loading {canonical}",
                        self.used_tokens(),
                        self.budget_tokens
                    )));
                }
            }
        }

        self.page_faults += 1;
        self.evicted.remove(&canonical);
        let doc_path = canonical
            .rsplit_once("#p")
            .map(|x| x.0)
            .unwrap_or(&canonical)
            .to_string();
        let doc_full_tok = store
            .doc_est_tokens(&doc_path)
            .unwrap_or(page_meta.est_tokens)
            .max(page_meta.est_tokens);
        self.touched_docs
            .entry(doc_path.clone())
            .and_modify(|v| *v = (*v).max(doc_full_tok))
            .or_insert(doc_full_tok);
        self.mounted_pages_ever
            .entry(canonical.clone())
            .or_insert_with(|| (doc_path.clone(), page_meta.est_tokens));

        self.resident.insert(
            canonical.clone(),
            ResidentPage {
                addr: canonical.clone(),
                doc_path,
                title: page_meta.title.clone(),
                kind: page_meta.kind.as_str().to_string(),
                line_start: page_meta.line_start,
                line_end: page_meta.line_end,
                est_tokens: page_meta.est_tokens,
                pinned: pin,
                loaded_at_tick: now,
                last_access_tick: now,
                content: content.clone(),
            },
        );

        Ok(PageInOutcome {
            page_addr: canonical,
            already_resident: false,
            est_tokens: page_meta.est_tokens,
            line_start: page_meta.line_start,
            line_end: page_meta.line_end,
            auto_evicted,
            ram_used_tokens: self.used_tokens(),
            ram_budget_tokens: self.budget_tokens,
            content,
        })
    }

    /// Context GC: evict a resident page and replace it with a compact masked stub
    /// while preserving all FM-Index-verified `EvidenceAtom`s extracted from it.
    pub fn evict(&mut self, page_addr: &str, digest: Option<String>) -> Option<EvictedStub> {
        let page = self.resident.remove(page_addr)?;
        self.tick += 1;
        self.evictions += 1;
        self.tokens_reclaimed_by_gc = self
            .tokens_reclaimed_by_gc
            .saturating_add(page.est_tokens as u64);
        let retained_ids: Vec<u32> = self
            .evidence
            .iter()
            .filter(|e| {
                e.page_addr == page.addr
                    || (e.doc_path == page.doc_path
                        && e.line >= page.line_start
                        && e.line <= page.line_end)
            })
            .map(|e| e.id)
            .collect();
        let digest_str = digest.unwrap_or_else(|| {
            if retained_ids.is_empty() {
                "inspected and released".to_string()
            } else {
                format!("digested into {} evidence atom(s)", retained_ids.len())
            }
        });
        let stub = EvictedStub {
            addr: page.addr.clone(),
            title: page.title,
            line_start: page.line_start,
            line_end: page.line_end,
            digest: digest_str,
            retained_evidence_ids: retained_ids,
            evicted_at_tick: self.tick,
        };
        self.evicted.insert(page.addr, stub.clone());
        Some(stub)
    }

    pub fn set_pinned(&mut self, page_addr: &str, pinned: bool) -> bool {
        if let Some(p) = self.resident.get_mut(page_addr) {
            p.pinned = pinned;
            true
        } else {
            false
        }
    }

    /// Record an `EvidenceAtom` and immediately verify the verbatim `quote` against the FM-Index.
    /// Guarantees fabricated citations are caught automatically.
    pub fn record_evidence(
        &mut self,
        store: &VmStore,
        claim: String,
        quote: String,
        doc_hint: Option<&str>,
    ) -> EvidenceAtom {
        self.tick += 1;
        let check = store.verify_quote(&quote, doc_hint);
        let (doc_path, page_addr, line, verified) = if let Some(first) = check.locations.first() {
            (
                first.doc_path.clone(),
                first.page_addr.clone(),
                first.line,
                true,
            )
        } else {
            // Try again without doc_hint in case agent passed a slightly off path.
            let fallback = if doc_hint.is_some() {
                store.verify_quote(&quote, None)
            } else {
                check
            };
            if let Some(first) = fallback.locations.first() {
                (
                    first.doc_path.clone(),
                    first.page_addr.clone(),
                    first.line,
                    true,
                )
            } else {
                (
                    doc_hint.unwrap_or("unknown").to_string(),
                    doc_hint.unwrap_or("unknown").to_string(),
                    0,
                    false,
                )
            }
        };

        let atom = EvidenceAtom {
            id: self.next_evidence_id,
            claim,
            quote,
            doc_path,
            page_addr,
            line,
            verified_by_fm: verified,
            recorded_at_tick: self.tick,
        };
        self.next_evidence_id += 1;
        self.evidence.push(atom.clone());
        atom
    }

    pub fn add_gap(&mut self, question: String) -> InfoGap {
        let gap = InfoGap {
            id: self.next_gap_id,
            question,
            status: GapStatus::Open,
            resolution: None,
            supporting_evidence_ids: Vec::new(),
        };
        self.next_gap_id += 1;
        self.gaps.push(gap.clone());
        gap
    }

    pub fn resolve_gap(
        &mut self,
        gap_id: u32,
        resolution: String,
        evidence_ids: Vec<u32>,
        unanswerable: bool,
    ) -> Option<InfoGap> {
        let g = self.gaps.iter_mut().find(|g| g.id == gap_id)?;
        g.status = if unanswerable {
            GapStatus::Unanswerable
        } else {
            GapStatus::Resolved
        };
        g.resolution = Some(resolution);
        g.supporting_evidence_ids = evidence_ids;
        Some(g.clone())
    }

    /// Compute `(touched_doc_tokens, doc_tokens_avoided)` honestly by clamping each document's
    /// summed mounted pages to that document's full token count.
    pub fn token_savings(&self) -> (u64, u64, u64) {
        let mut per_doc_mounted: BTreeMap<&str, u64> = BTreeMap::new();
        for (doc, tok) in self.mounted_pages_ever.values() {
            *per_doc_mounted.entry(doc.as_str()).or_insert(0) += *tok as u64;
        }
        let mut touched_total = 0u64;
        let mut avoided_total = 0u64;
        for (doc, &full_tok) in &self.touched_docs {
            let full = full_tok as u64;
            touched_total = touched_total.saturating_add(full);
            let mounted = per_doc_mounted
                .get(doc.as_str())
                .copied()
                .unwrap_or(0)
                .min(full);
            avoided_total = avoided_total.saturating_add(full.saturating_sub(mounted));
        }
        (touched_total, avoided_total, self.tokens_reclaimed_by_gc)
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        let used = self.used_tokens();
        let util = (used as f64 / self.budget_tokens as f64) * 100.0;
        let (touched_doc_tokens, doc_tokens_avoided, tokens_reclaimed_by_gc) = self.token_savings();
        SessionSnapshot {
            tick: self.tick,
            budget_tokens: self.budget_tokens,
            used_tokens: used,
            utilization_pct: (util * 10.0).round() / 10.0,
            page_faults: self.page_faults,
            page_hits: self.page_hits,
            evictions: self.evictions,
            touched_doc_tokens,
            unique_pages_mounted: self.mounted_pages_ever.len(),
            doc_tokens_avoided,
            tokens_reclaimed_by_gc,
            resident_pages: self
                .resident
                .values()
                .map(|p| ResidentPageSummary {
                    addr: p.addr.clone(),
                    title: p.title.clone(),
                    lines: format!("L{}-L{}", p.line_start, p.line_end),
                    est_tokens: p.est_tokens,
                    pinned: p.pinned,
                    last_access_tick: p.last_access_tick,
                })
                .collect(),
            evicted_stubs: self.evicted.values().cloned().collect(),
            evidence: self.evidence.clone(),
            gaps: self.gaps.clone(),
        }
    }

    /// Render the structured working memory view for LLM prompts (MemR³ closed-loop state).
    pub fn render_prompt_state(&self) -> String {
        let mut s = String::new();
        let (_, avoided, reclaimed) = self.token_savings();
        s.push_str(&format!(
            "=== VIRTUAL MEMORY STATE (RAM: {} / {} tokens | faults={} hits={} evictions={} | avoided={}t gc_reclaimed={}t) ===\n",
            self.used_tokens(),
            self.budget_tokens,
            self.page_faults,
            self.page_hits,
            self.evictions,
            avoided,
            reclaimed
        ));

        s.push_str("\n[EVIDENCE ATOMS]\n");
        if self.evidence.is_empty() {
            s.push_str("  (none yet)\n");
        } else {
            for e in &self.evidence {
                let badge = if e.verified_by_fm {
                    "VERIFIED"
                } else {
                    "UNVERIFIED!"
                };
                s.push_str(&format!(
                    "  E{} [{}] ({}:L{}) claim: {} | quote: \"{}\"\n",
                    e.id, badge, e.page_addr, e.line, e.claim, e.quote
                ));
            }
        }

        s.push_str("\n[INFORMATION GAPS]\n");
        if self.gaps.is_empty() {
            s.push_str("  (none registered)\n");
        } else {
            for g in &self.gaps {
                match g.status {
                    GapStatus::Open => s.push_str(&format!("  G{} [OPEN] {}\n", g.id, g.question)),
                    GapStatus::Resolved => s.push_str(&format!(
                        "  G{} [RESOLVED {:?}] {} -> {}\n",
                        g.id,
                        g.supporting_evidence_ids,
                        g.question,
                        g.resolution.as_deref().unwrap_or("")
                    )),
                    GapStatus::Unanswerable => s.push_str(&format!(
                        "  G{} [UNANSWERABLE] {} -> {}\n",
                        g.id,
                        g.question,
                        g.resolution.as_deref().unwrap_or("")
                    )),
                }
            }
        }

        if !self.evicted.is_empty() {
            s.push_str("\n[EVICTED / MASKED PAGES (Context GC)]\n");
            for st in self.evicted.values() {
                s.push_str(&format!(
                    "  [MASKED {} \"{}\" L{}-L{} | {} | evidence={:?}]\n",
                    st.addr,
                    st.title,
                    st.line_start,
                    st.line_end,
                    st.digest,
                    st.retained_evidence_ids
                ));
            }
        }

        s.push_str("\n[RESIDENT PAGES IN RAM]\n");
        if self.resident.is_empty() {
            s.push_str("  (empty)\n");
        } else {
            for p in self.resident.values() {
                let pin_tag = if p.pinned { " PINNED" } else { "" };
                s.push_str(&format!(
                    "\n--- PAGE {} \"{}\" (L{}-L{}, ~{} tok{}) ---\n{}\n",
                    p.addr, p.title, p.line_start, p.line_end, p.est_tokens, pin_tag, p.content
                ));
            }
        }

        s
    }
}
