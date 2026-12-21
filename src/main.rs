#![recursion_limit = "256"]

use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use colored::Colorize;
use serde_json::json;

use pagevm::engine::agent::{build_offline_pack, run_ask, AskConfig};
use pagevm::engine::llm::{LlmClient, LlmConfig};
use pagevm::engine::rlm::eval_script;
use pagevm::engine::sleep::{run_sleep, SleepOptions};
use pagevm::error::Result;
use pagevm::index::active_popcount_kernel;
use pagevm::mmu::page_table::Segment;
use pagevm::mmu::{IndexOptions, OpenOptions, VmStore};
use pagevm::server::{
    http, mcp,
    setup::{apply_setup, run_doctor, McpClient, SetupOptions},
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ClientArg {
    /// Claude Code project config (`.mcp.json`)
    ClaudeCode,
    /// Claude Desktop user config
    ClaudeDesktop,
    /// Cursor project config (`.cursor/mcp.json`)
    Cursor,
    /// Windsurf user config (`~/.codeium/windsurf/mcp_config.json`)
    Windsurf,
    /// VS Code project config (`.vscode/mcp.json`)
    Vscode,
    /// Antigravity user config (`~/.gemini/antigravity/mcp_config.json`)
    Antigravity,
    /// Print canonical MCP JSON snippet without touching disk
    Generic,
}

impl From<ClientArg> for McpClient {
    fn from(c: ClientArg) -> Self {
        match c {
            ClientArg::ClaudeCode => Self::ClaudeCode,
            ClientArg::ClaudeDesktop => Self::ClaudeDesktop,
            ClientArg::Cursor => Self::Cursor,
            ClientArg::Windsurf => Self::Windsurf,
            ClientArg::Vscode => Self::Vscode,
            ClientArg::Antigravity => Self::Antigravity,
            ClientArg::Generic => Self::Generic,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "pagevm",
    version,
    about = "PageVM — Virtual Memory for LLMs (zero-chunk, zero-vector FM-Index knowledge engine)"
)]
struct Cli {
    /// Path to the PageVM store directory.
    #[arg(
        short,
        long,
        global = true,
        default_value = ".pagevm",
        env = "PAGEVM_STORE"
    )]
    store: PathBuf,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    /// Load .pvm segments via zero-copy read-only OS memory mapping (demand-paged FM-Index;
    /// skips trailing CRC32 unless `--verify` is also set).
    #[arg(long, global = true, env = "PAGEVM_MMAP")]
    mmap: bool,

    /// Verify trailing CRC32 checksum across every segment when opening with `--mmap`
    /// (standard heap reads always verify CRC32).
    #[arg(long, global = true)]
    verify: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Incrementally index a file or directory into a compressed .pvm FM-Index self-index.
    Index {
        /// Source file or directory to index.
        path: PathBuf,
        /// Suffix array sampling rate (power of 2; higher = smaller index, slower locate).
        #[arg(long, default_value_t = 32)]
        sa_rate: u32,
        /// Inverse suffix array sampling rate (power of 2; controls lossless extract speed).
        #[arg(long, default_value_t = 64)]
        isa_rate: u32,
        /// Maximum single file size in MiB.
        #[arg(long, default_value_t = 32)]
        max_file_mb: usize,
        /// Optional soft raw-size cap per segment in MiB (`0` = single segment; >0 builds shards in parallel).
        #[arg(long, default_value_t = 0)]
        max_segment_mb: usize,
        /// Skip Kasai LCP repeated-block detection during ingest (run `pagevm sleep` later for dupes).
        #[arg(long)]
        no_dupes: bool,
        /// Tombstone indexed files that no longer exist on disk.
        #[arg(long)]
        prune: bool,
        /// Ignore .gitignore rules and scan all non-binary files.
        #[arg(long)]
        no_ignore: bool,
        /// Extract layout-preserving Markdown from `.docx` (built-in) and text from `.pdf` (via `pdftotext` if on PATH).
        #[arg(long)]
        extract_docs: bool,
    },
    /// Remove (tombstone) a document from the active store.
    Remove {
        /// Document relative path inside the store.
        doc: String,
    },
    /// Show transparent size, compression ratio, and FM-Index breakdown.
    Stat,
    /// Browse the zero-chunk native structural Page Table.
    Tree {
        /// Optional substring filter on document path.
        #[arg(default_value = "")]
        filter: String,
        /// Maximum hierarchy depth to print.
        #[arg(short, long, default_value_t = 3)]
        depth: u8,
    },
    /// Exact O(|pattern|) substring count across live documents.
    Count {
        pattern: String,
        #[arg(short = 'i', long)]
        ignore_case: bool,
    },
    /// Search structural pages (default), exact substrings (--exact), regex (--regex), or continuations (--next).
    Search {
        query: String,
        /// Exact substring locate via FM-Index backward search.
        #[arg(long)]
        exact: bool,
        /// Regular expression search with FM-Index literal-anchor pre-filtering.
        #[arg(long)]
        regex: bool,
        /// Infini-gram style next continuation frequency lookup.
        #[arg(long)]
        next: bool,
        /// Case-insensitive matching (default true for page search, false for --exact).
        #[arg(short = 'i', long)]
        ignore_case: bool,
        /// Maximum results to return.
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        /// Optional substring filter on document relative path (e.g. `src/` or `.md`).
        #[arg(long)]
        path: Option<String>,
    },
    /// Losslessly reconstruct a page (`doc#pN`), line range (`--lines 10-50`), or whole doc straight from the BWT.
    Read {
        /// Page virtual address (`doc.md#p2`) or document path (`doc.md`).
        target: String,
        /// Optional 1-indexed inclusive line range `START-END` (e.g. `10-60`).
        #[arg(long)]
        lines: Option<String>,
    },
    /// Cryptographically verify whether a verbatim quote exists inside the indexed corpus.
    Verify {
        quote: String,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Show outgoing links/imports and incoming backlinks for a document.
    Links { doc: String },
    /// Show exact repeated text blocks discovered via BWT/LCP (zero embeddings).
    Dupes {
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
    },
    /// Run a sandboxed RLM programmable query script directly against the compressed store.
    Eval {
        /// Script string (e.g. `count("fn main"); search("virtual memory", 5)`).
        script: String,
    },
    /// Ask a question using the closed-loop MemR³ + RLM controller (or `--no-llm` deterministic evidence pack).
    Ask {
        question: String,
        /// Working-memory RAM token budget.
        #[arg(long, default_value_t = 8192)]
        budget: u32,
        /// Maximum autonomous MemR³ reasoning steps.
        #[arg(long, default_value_t = 10)]
        max_steps: usize,
        /// Skip LLM calls and output a deterministic budget-fitted structural evidence pack.
        #[arg(long)]
        no_llm: bool,
        /// Override model name (defaults to PAGEVM_MODEL / OPENAI_MODEL / gpt-4o-mini).
        #[arg(long)]
        model: Option<String>,
        /// Override OpenAI-compatible base URL (defaults to PAGEVM_BASE_URL / OPENAI_BASE_URL).
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Run Sleep-Time Consolidation: LSM compaction, LCP duplicate scan, conflict detection, Living Wiki & optional LLM summaries.
    Sleep {
        /// Minimum repeated block length in bytes for LCP duplicate detection.
        #[arg(long, default_value_t = 120)]
        min_dupe_len: usize,
        /// Skip exporting `<store>/wiki/` Markdown files.
        #[arg(long)]
        no_wiki: bool,
        /// Also generate 1-sentence LLM summaries for top-level structural pages.
        #[arg(long)]
        consolidate: bool,
        /// Maximum pages to summarize when `--consolidate` is enabled.
        #[arg(long, default_value_t = 40)]
        max_pages: usize,
    },
    /// Start the native Model Context Protocol (MCP) stdio server for Claude Code, Cursor, Windsurf & Antigravity.
    Mcp {
        /// Working-memory RAM token budget per MCP session.
        #[arg(long, default_value_t = 16384)]
        budget: u32,
        /// Optional source file or directory to watch for live incremental delta re-indexing (auto-creates store).
        #[arg(long)]
        watch: Option<PathBuf>,
        /// Watch polling interval in milliseconds (minimum 250).
        #[arg(long, default_value_t = 2000)]
        watch_interval_ms: u64,
    },
    /// Start the embedded REST API + Web Inspector UI.
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(short, long, default_value_t = 7420)]
        port: u16,
        #[arg(long, default_value_t = 16384)]
        budget: u32,
        /// Optional source file or directory to watch for live incremental delta re-indexing (auto-creates store).
        #[arg(long)]
        watch: Option<PathBuf>,
        /// Watch polling interval in milliseconds (minimum 250).
        #[arg(long, default_value_t = 2000)]
        watch_interval_ms: u64,
    },
    /// Losslessly restore all live documents straight from the compressed .pvm self-index to a directory.
    Export {
        /// Destination directory to restore original files into.
        out_dir: PathBuf,
        /// Skip per-file SHA-256 verification.
        #[arg(long)]
        no_verify: bool,
    },
    /// Auto-configure PageVM's MCP server in Claude Code, Cursor, VS Code, Claude Desktop, Windsurf, or Antigravity.
    Setup {
        /// Target MCP host client (or `generic` to print the JSON snippet).
        #[arg(value_enum)]
        client: ClientArg,
        /// Workspace / repository directory to watch and bind (defaults to current directory).
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Override the executable command written to config (defaults to current `pagevm` binary path).
        #[arg(long)]
        binary: Option<String>,
        /// MCP server key name inside `mcpServers` / `servers`.
        #[arg(long, default_value = "pagevm")]
        name: String,
        /// Working-memory RAM token budget per MCP session.
        #[arg(long, default_value_t = 16384)]
        budget: u32,
        /// Disable `--mmap` zero-copy flag in the generated MCP launch args.
        #[arg(long)]
        no_mmap: bool,
        /// Disable `--watch <project>` live auto-reindexing in the generated MCP launch args.
        #[arg(long)]
        no_watch: bool,
        /// Override target JSON configuration file path.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Preview the merged configuration without writing to disk.
        #[arg(long)]
        dry_run: bool,
        /// Remove the PageVM entry from the target configuration file.
        #[arg(long)]
        remove: bool,
    },
    /// Inspect runtime SIMD kernel, .pagevm store health/format (v3 vs v4), mmap status, and MCP configs.
    Doctor {
        /// Project directory to scan for project-scoped MCP configs (`.mcp.json`, `.cursor/mcp.json`, `.vscode/mcp.json`).
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Run a reproducible benchmark on a directory (compression, throughput, latency vs linear scan, 100% lossless check).
    Bench {
        path: PathBuf,
        #[arg(long, default_value_t = 32)]
        sa_rate: u32,
        #[arg(long, default_value_t = 64)]
        isa_rate: u32,
        #[arg(long, default_value_t = 50)]
        queries: usize,
        /// Optional soft raw-size cap per segment in MiB (`0` = single segment; >0 shards & builds SA-IS in parallel).
        #[arg(long, default_value_t = 0)]
        max_segment_mb: usize,
        /// Skip Kasai LCP duplicate discovery during index build.
        #[arg(long)]
        no_dupes: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("{} {e}", "error:".red().bold());
        process::exit(1);
    }
}

fn fmt_bytes(b: u64) -> String {
    if b >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", b as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024 * 1024 {
        format!("{:.2} MiB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KiB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn run(cli: Cli) -> Result<()> {
    let open_opts = if cli.mmap {
        OpenOptions::mmap(cli.verify)
    } else {
        OpenOptions::heap()
    };

    match cli.command {
        Commands::Index {
            path,
            sa_rate,
            isa_rate,
            max_file_mb,
            max_segment_mb,
            no_dupes,
            prune,
            no_ignore,
            extract_docs,
        } => {
            let mut store =
                VmStore::open_or_create_with_options(&cli.store, sa_rate, isa_rate, open_opts)?;
            let opts = IndexOptions {
                sa_rate,
                isa_rate,
                max_file_bytes: max_file_mb * 1024 * 1024,
                max_segment_bytes: max_segment_mb * 1024 * 1024,
                prune_deleted: prune,
                detect_dupes_min_len: if no_dupes { None } else { Some(120) },
                respect_gitignore: !no_ignore,
                extract_docs,
            };
            let rep = store.index_path(&path, &opts)?;
            let stats = store.stats();
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "report": rep, "stats": stats }))?
                );
            } else {
                println!(
                    "{} indexed {} in {:.1} ms (added: {}, updated: {}, unchanged: {}, pruned: {})",
                    "✓".green().bold(),
                    path.display(),
                    rep.elapsed_ms,
                    rep.added,
                    rep.updated,
                    rep.unchanged,
                    rep.pruned
                );
                if rep.skipped_binary > 0 || rep.skipped_too_large > 0 {
                    println!(
                        "  skipped: {} binary, {} oversized",
                        rep.skipped_binary, rep.skipped_too_large
                    );
                }
                println!(
                    "  store: {} | raw {} -> .pvm {} ({:.1}% of raw | FM-Index core: {:.1}%)",
                    cli.store.display(),
                    fmt_bytes(stats.live_raw_bytes),
                    fmt_bytes(stats.total_pvm_bytes).cyan().bold(),
                    stats.compression_ratio * 100.0,
                    stats.fm_only_ratio * 100.0
                );
                println!(
                    "  live: {} docs, {} structural pages, ~{} est. tokens, {} segment(s)",
                    stats.live_docs, stats.total_pages, stats.total_est_tokens, stats.segment_count
                );
            }
        }
        Commands::Remove { doc } => {
            let mut store = VmStore::open_with_options(&cli.store, open_opts)?;
            let removed = store.delete_document(&doc)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "doc": doc, "removed": removed }))?
                );
            } else if removed {
                println!(
                    "{} tombstoned `{doc}` (run `pagevm sleep` to reclaim space)",
                    "✓".green().bold()
                );
            } else {
                println!("document `{doc}` not found in active manifest");
            }
        }
        Commands::Stat => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let s = store.stats();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                println!("{}", "PageVM Store Statistics".bold().cyan());
                println!("  Store path        : {}", s.store_path);
                println!(
                    "  Segments          : {} (tombstoned docs: {})",
                    s.segment_count, s.tombstoned_docs
                );
                println!("  Live documents    : {}", s.live_docs);
                println!("  Structural pages  : {}", s.total_pages);
                println!("  Total lines       : {}", s.total_lines);
                println!("  Est. tokens       : ~{}", s.total_est_tokens);
                println!(
                    "  Raw corpus bytes  : {} ({} B)",
                    fmt_bytes(s.live_raw_bytes),
                    s.live_raw_bytes
                );
                println!(
                    "  Total .pvm size   : {} ({:.1}% of raw — lossless self-index, no raw copy!)",
                    fmt_bytes(s.total_pvm_bytes).green().bold(),
                    s.compression_ratio * 100.0
                );
                println!(
                    "    ├─ FM-Index     : {} ({:.1}% of raw | SA/{} ISA/{})",
                    fmt_bytes(s.fm_index_bytes),
                    s.fm_only_ratio * 100.0,
                    s.sa_rate,
                    s.isa_rate
                );
                println!("    │  ├─ Wavelet   : {}", fmt_bytes(s.wavelet_bytes));
                println!("    │  ├─ Sample SA : {}", fmt_bytes(s.sampled_sa_bytes));
                println!("    │  └─ Sample ISA: {}", fmt_bytes(s.sampled_isa_bytes));
                println!(
                    "    └─ Page Table   : {} (binary varint + gzip)",
                    fmt_bytes(s.page_table_compressed_bytes)
                );
                println!("  LCP dupe blocks   : {}", s.repeated_blocks);
                println!("  Cached summaries  : {}", s.cached_summaries);
            }
        }
        Commands::Tree { filter, depth } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let docs: Vec<_> = store
                .live_docs()
                .into_iter()
                .filter(|d| filter.is_empty() || d.path.contains(&filter))
                .collect();
            if cli.json {
                let val: Vec<_> = docs
                    .iter()
                    .map(|d| {
                        json!({
                            "path": d.path,
                            "language": d.language,
                            "est_tokens": d.est_tokens,
                            "metadata": d.metadata,
                            "pages": d.pages.iter().filter(|p| p.depth <= depth).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                for d in docs {
                    let mut tag = String::new();
                    if let Some(ref v) = d.metadata.version {
                        tag.push_str(&format!(" v{v}"));
                    }
                    if let Some(ref st) = d.metadata.status {
                        tag.push_str(&format!(" [{st}]"));
                    }
                    println!(
                        "{} ({}, {} pages, ~{} tok{})",
                        d.path.bold().cyan(),
                        d.language,
                        d.pages.len(),
                        d.est_tokens,
                        tag.yellow()
                    );
                    for p in d.pages.iter().filter(|p| p.depth <= depth) {
                        let indent = "  ".repeat(p.depth as usize + 1);
                        let sum = store
                            .sleep_state()
                            .page_summaries
                            .get(&p.addr)
                            .map(|s| format!(" — {}", s.green()))
                            .unwrap_or_default();
                        println!(
                            "{indent}{} [{}] {} {} (~{}t){sum}",
                            format!("#p{}", p.local_id).dimmed(),
                            p.kind.as_str().dimmed(),
                            p.title,
                            format!("L{}-L{}", p.line_start, p.line_end).dimmed(),
                            p.est_tokens
                        );
                    }
                }
            }
        }
        Commands::Count {
            pattern,
            ignore_case,
        } => {
            let t0 = Instant::now();
            let count = if open_opts.mmap {
                VmStore::count_fast(&cli.store, &pattern, ignore_case, open_opts)?
            } else {
                let store = VmStore::open_with_options(&cli.store, open_opts)?;
                let tq = Instant::now();
                let c = store.count(&pattern, ignore_case);
                let us = tq.elapsed().as_micros();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({ "pattern": pattern, "count": c, "elapsed_us": us, "mmap": false })
                        )?
                    );
                } else {
                    println!(
                        "{} occurrences of {:?} ({} µs)",
                        c.to_string().green().bold(),
                        pattern,
                        us
                    );
                }
                return Ok(());
            };
            let us = t0.elapsed().as_micros();
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({ "pattern": pattern, "count": count, "elapsed_us": us, "mmap": true, "verified_crc": open_opts.verify_crc })
                    )?
                );
            } else {
                println!(
                    "{} occurrences of {:?} ({} µs, mmap)",
                    count.to_string().green().bold(),
                    pattern,
                    us
                );
            }
        }
        Commands::Search {
            query,
            exact,
            regex,
            next,
            ignore_case,
            limit,
            path,
        } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let t0 = Instant::now();
            if next {
                let (total, conts) = store.next_continuations(&query, 36, limit);
                let us = t0.elapsed().as_micros();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({ "total": total, "continuations": conts, "elapsed_us": us })
                        )?
                    );
                } else {
                    println!("{} matches for prefix {:?} ({} µs):", total, query, us);
                    for (txt, cnt) in conts {
                        println!("  {:>5}×  {}{}", cnt, query.dimmed(), txt.cyan());
                    }
                }
            } else if regex {
                let hits = store.regex_search(&query, limit, 80)?;
                let us = t0.elapsed().as_micros();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "hits": hits, "elapsed_us": us }))?
                    );
                } else {
                    println!("{} regex hits ({} µs):", hits.len(), us);
                    let hl_re = regex::Regex::new(&query).ok();
                    for h in hits {
                        println!(
                            "  {} L{}:{} [{}]",
                            h.page_addr.cyan(),
                            h.line,
                            h.col,
                            h.page_title.dimmed()
                        );
                        let shown = match hl_re {
                            Some(ref r) => r
                                .replace_all(&h.snippet, |c: &regex::Captures| {
                                    c[0].yellow().bold().to_string()
                                })
                                .into_owned(),
                            None => h.snippet,
                        };
                        println!("    {shown}");
                    }
                }
            } else if exact {
                let (total, hits) =
                    store.locate_filtered(&query, ignore_case, limit, 80, path.as_deref());
                let us = t0.elapsed().as_micros();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({ "total": total, "hits": hits, "elapsed_us": us })
                        )?
                    );
                } else {
                    println!(
                        "{} exact hits (showing {}) in {} µs:",
                        total.to_string().green().bold(),
                        hits.len(),
                        us
                    );
                    for h in hits {
                        println!(
                            "  {} L{}:{} [{}]",
                            h.page_addr.cyan(),
                            h.line,
                            h.col,
                            h.page_title.dimmed()
                        );
                        println!("    {}", highlight_cli(&h.snippet, &[query.as_str()]));
                    }
                }
            } else {
                let ci = true; // Structural multi-term search is case-insensitive by default.
                let _ = ignore_case;
                let hits = store.search_pages_filtered(&query, ci, limit, path.as_deref());
                let us = t0.elapsed().as_micros();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "hits": hits, "elapsed_us": us }))?
                    );
                } else {
                    println!("{} ranked structural pages ({} µs):", hits.len(), us);
                    for (i, h) in hits.iter().enumerate() {
                        println!(
                            "  {}. {} {} [{}] L{}-L{} (~{}t, score={:.2})",
                            i + 1,
                            h.page_addr.cyan().bold(),
                            h.title.bold(),
                            h.kind.dimmed(),
                            h.line_start,
                            h.line_end,
                            h.est_tokens,
                            h.score
                        );
                        if let Some(ref sum) = h.summary {
                            println!("     summary: {}", sum.green());
                        }
                        println!("     terms: {:?} | {}", h.matched_terms, h.snippet.dimmed());
                    }
                }
            }
        }
        Commands::Read { target, lines } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let t0 = Instant::now();
            if let Some(range) = lines {
                let (s, e) = range
                    .split_once('-')
                    .or_else(|| range.split_once(':'))
                    .unwrap_or((&range, &range));
                let start = s.parse::<u32>().unwrap_or(1);
                let end = e.parse::<u32>().unwrap_or(start + 40);
                let content = store.read_lines(&target, start, end)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({ "target": target, "start": start, "end": end, "content": content, "elapsed_us": t0.elapsed().as_micros() })
                        )?
                    );
                } else {
                    print!("{content}");
                }
            } else {
                let (page, content) = store.read_page(&target)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({ "page": page, "content": content, "elapsed_us": t0.elapsed().as_micros() })
                        )?
                    );
                } else {
                    eprintln!(
                        "{} {} (L{}-L{}, ~{} tok, reconstructed in {} µs)",
                        page.addr.cyan().bold(),
                        page.title,
                        page.line_start,
                        page.line_end,
                        page.est_tokens,
                        t0.elapsed().as_micros()
                    );
                    print!("{content}");
                    if !content.ends_with('\n') {
                        println!();
                    }
                }
            }
        }
        Commands::Verify { quote, doc } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let t0 = Instant::now();
            let v = store.verify_quote(&quote, doc.as_deref());
            let us = t0.elapsed().as_micros();
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "verification": v, "elapsed_us": us }))?
                );
            } else if v.verified {
                println!(
                    "{} verbatim quote verified ({} exact match(es) in {} µs)",
                    "VERIFIED".green().bold(),
                    v.exact_match_count,
                    us
                );
                for l in v.locations.iter().take(5) {
                    println!(
                        "  -> {}:L{}:{} ({})",
                        l.page_addr.cyan(),
                        l.line,
                        l.col,
                        l.page_title
                    );
                }
            } else {
                println!(
                    "{} quote NOT found verbatim in corpus ({} µs)",
                    "UNVERIFIED".red().bold(),
                    us
                );
                process::exit(2);
            }
        }
        Commands::Links { doc } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let links = store.links(&doc)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&links)?);
            } else {
                println!("Links for {}:", links.doc_path.cyan().bold());
                println!("  Outgoing ({}):", links.outgoing.len());
                for r in &links.outgoing {
                    println!("    L{:<4} [{}] -> {}", r.source_line, r.kind, r.target);
                }
                println!("  Incoming backlinks ({}):", links.incoming.len());
                for r in &links.incoming {
                    println!("    {}:L{} [{}]", r.source_doc, r.source_line, r.kind);
                }
            }
        }
        Commands::Dupes { limit } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let dupes = store.duplicates(limit);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&dupes)?);
            } else if dupes.is_empty() {
                println!("No exact repeated blocks detected above threshold.");
            } else {
                println!("Exact repeated blocks discovered via BWT/LCP (zero embeddings):");
                for (i, d) in dupes.iter().enumerate() {
                    let locs: Vec<String> = d
                        .occurrences
                        .iter()
                        .map(|(_, a, l)| format!("{a}:L{l}"))
                        .collect();
                    println!(
                        "  {}. {} bytes × {} copies -> {}",
                        i + 1,
                        d.length,
                        d.count,
                        locs.join(" | ").cyan()
                    );
                    println!("     \"{}\"", d.preview.dimmed());
                }
            }
        }
        Commands::Eval { script } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let steps = eval_script(&store, &script)?;
            println!("{}", serde_json::to_string_pretty(&steps)?);
        }
        Commands::Ask {
            question,
            budget,
            max_steps,
            no_llm,
            model,
            base_url,
        } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let mut llm_cfg = LlmConfig::from_env();
            if let Some(m) = model {
                llm_cfg.model = m;
            }
            if let Some(u) = base_url {
                llm_cfg.base_url = u;
            }

            if no_llm || !llm_cfg.is_configured() {
                if !no_llm {
                    eprintln!(
                        "{} no API key detected (set OPENAI_API_KEY / PAGEVM_API_KEY or run Ollama with PAGEVM_BASE_URL). Falling back to deterministic `--no-llm` evidence pack.",
                        "note:".yellow().bold()
                    );
                }
                let pack = build_offline_pack(&store, &question, budget);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&pack)?);
                } else {
                    println!(
                        "{} mounted {} intact structural page(s) ({} / {} tokens) in {:.2} ms\n",
                        "✓".green().bold(),
                        pack.mounted_pages.len(),
                        pack.ram_used_tokens,
                        pack.ram_budget_tokens,
                        pack.elapsed_ms
                    );
                    println!("{}", pack.rendered_context);
                }
            } else {
                let client = LlmClient::new(llm_cfg);
                let cfg = AskConfig {
                    budget_tokens: budget,
                    max_steps,
                    ..AskConfig::default()
                };
                let res = run_ask(&store, &client, &question, &cfg)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!("{}\n", res.answer);
                    println!(
                        "{} steps={} | verified quotes={} | unverified={} | tokens={} | {:.1} ms",
                        "MemR³ Trace:".cyan().bold(),
                        res.trace.len(),
                        res.verified_citations,
                        res.unverified_citations,
                        res.usage.total_tokens,
                        res.elapsed_ms
                    );
                    for st in &res.trace {
                        println!(
                            "  [{:>2}] {:<15} RAM {}/{} | E={} G={} | {:.0}ms",
                            st.step,
                            st.action,
                            st.ram_used_tokens,
                            st.ram_budget_tokens,
                            st.verified_evidence,
                            st.open_gaps,
                            st.elapsed_ms
                        );
                    }
                }
            }
        }
        Commands::Sleep {
            min_dupe_len,
            no_wiki,
            consolidate,
            max_pages,
        } => {
            let mut store = VmStore::open_with_options(&cli.store, open_opts)?;
            let llm_cfg = LlmConfig::from_env();
            let client = if consolidate && llm_cfg.is_configured() {
                Some(LlmClient::new(llm_cfg))
            } else {
                if consolidate {
                    eprintln!("{} --consolidate requested without API key; running deterministic compaction & wiki only.", "note:".yellow());
                }
                None
            };
            let opts = SleepOptions {
                compact: true,
                min_dupe_len,
                export_wiki: !no_wiki,
                summarize_with_llm: client.is_some(),
                max_llm_pages: max_pages,
            };
            let rep = run_sleep(&mut store, &opts, client.as_ref())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "{} Sleep-time consolidation complete in {:.1} ms",
                    "✓".green().bold(),
                    rep.elapsed_ms
                );
                println!(
                    "  Compacted segments : {} ({} -> {})",
                    rep.compacted_segments,
                    fmt_bytes(rep.bytes_before),
                    fmt_bytes(rep.bytes_after)
                );
                println!("  LCP dupe blocks    : {}", rep.duplicate_blocks_found);
                println!("  Conflicts/versions : {}", rep.conflicts_detected);
                println!("  LLM summaries      : {}", rep.summaries_generated);
                if let Some(ref wd) = rep.wiki_dir {
                    println!(
                        "  Living Wiki        : {} ({} files)",
                        wd, rep.wiki_files_written
                    );
                }
            }
        }
        Commands::Mcp {
            budget,
            watch,
            watch_interval_ms,
        } => {
            let store = if watch.is_some() {
                VmStore::open_or_create_with_options(&cli.store, 32, 64, open_opts)?
            } else {
                VmStore::open_with_options(&cli.store, open_opts)?
            };
            mcp::run_stdio_server_with_watch(
                store,
                budget,
                watch,
                Duration::from_millis(watch_interval_ms.max(250)),
            )?;
        }
        Commands::Serve {
            host,
            port,
            budget,
            watch,
            watch_interval_ms,
        } => {
            let store = if watch.is_some() {
                VmStore::open_or_create_with_options(&cli.store, 32, 64, open_opts)?
            } else {
                VmStore::open_with_options(&cli.store, open_opts)?
            };
            http::run_http_server_with_watch(
                store,
                &host,
                port,
                budget,
                watch,
                Duration::from_millis(watch_interval_ms.max(250)),
            )?;
        }
        Commands::Export { out_dir, no_verify } => {
            let store = VmStore::open_with_options(&cli.store, open_opts)?;
            let rep = store.export_all(&out_dir, !no_verify)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "{} restored {} doc(s) ({}) straight from compressed BWT into {} in {:.1} ms",
                    "✓".green().bold(),
                    rep.docs_exported,
                    fmt_bytes(rep.bytes_written),
                    rep.out_dir,
                    rep.elapsed_ms
                );
                if !no_verify {
                    println!(
                        "  SHA-256 verified: {} ok, {} mismatch(es)",
                        rep.sha256_verified.to_string().green().bold(),
                        rep.sha256_mismatches
                    );
                }
            }
            if rep.sha256_mismatches > 0 {
                process::exit(2);
            }
        }
        Commands::Setup {
            client,
            project,
            binary,
            name,
            budget,
            no_mmap,
            no_watch,
            config,
            dry_run,
            remove,
        } => {
            let explicit_store = if cli.store != Path::new(".pagevm") {
                Some(cli.store.clone())
            } else {
                None
            };
            let opts = SetupOptions {
                client: client.into(),
                project_dir: project,
                store_path: explicit_store,
                binary,
                server_name: name,
                budget,
                use_mmap: !no_mmap,
                watch: !no_watch,
                config_path: config,
                dry_run,
                remove,
            };
            let rep = apply_setup(&opts)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else if rep.config_path.is_none() {
                println!("{}", rep.rendered_config);
            } else {
                let tag = if rep.dry_run {
                    "dry-run".yellow().bold()
                } else {
                    "✓".green().bold()
                };
                println!(
                    "{} MCP config {} for {} -> {}",
                    tag,
                    rep.action,
                    rep.client.cyan().bold(),
                    rep.config_path.as_deref().unwrap_or("")
                );
                if let Some(ref bak) = rep.backup_path {
                    println!("  Backup  : {bak}");
                }
                println!("  Store   : {}", rep.store_path);
                println!("  Project : {}", rep.project_dir);
                if rep.dry_run {
                    println!("\n{}", rep.rendered_config);
                } else if rep.written {
                    println!(
                        "  Restart or reload {} to pick up the 17 PageVM MCP tools.",
                        rep.client
                    );
                }
            }
        }
        Commands::Doctor { project } => {
            let rep = run_doctor(&cli.store, &project, cli.verify);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "{}",
                    format!("PageVM Doctor v{}", rep.version).cyan().bold()
                );
                println!("  Binary          : {}", rep.binary_path);
                println!(
                    "  Platform / SIMD : {}-{} (popcount kernel: {})",
                    rep.os,
                    rep.arch,
                    rep.popcount_kernel.green().bold()
                );
                println!("  Parser backend  : {}", rep.parser_backend);
                println!(
                    "  Segment format  : PVM1 v{} (v3/v4 backward-compatible)",
                    rep.current_pvm_version
                );
                println!("\n{}", "Store".bold());
                println!("  Path            : {}", rep.store.path);
                if !rep.store.exists {
                    println!("  Status          : {}", "not initialized".yellow());
                } else if !rep.store.healthy {
                    println!(
                        "  Status          : {} ({})",
                        "unhealthy".red().bold(),
                        rep.store.error.as_deref().unwrap_or("unknown error")
                    );
                } else {
                    let vers = if rep.store.segment_versions.is_empty() {
                        "none".to_string()
                    } else {
                        rep.store
                            .segment_versions
                            .iter()
                            .map(|(k, v)| format!("{k}×{v}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    println!(
                        "  Status          : {} ({} docs, {} pages, {} segs [{}], {} tombstones)",
                        "ok".green().bold(),
                        rep.store.live_docs,
                        rep.store.total_pages,
                        rep.store.segment_count,
                        vers,
                        rep.store.tombstoned_docs
                    );
                    println!(
                        "  Footprint       : {} -> {} ({:.1}% of raw)",
                        fmt_bytes(rep.store.live_raw_bytes),
                        fmt_bytes(rep.store.total_pvm_bytes),
                        rep.store.compression_ratio * 100.0
                    );
                    println!(
                        "  mmap zero-copy  : {} (open {:.1} ms, crc verified: {})",
                        if rep.store.mmap_zero_copy {
                            "true".green().bold()
                        } else {
                            "false".yellow()
                        },
                        rep.store.mmap_open_ms.unwrap_or(0.0),
                        rep.store.crc_verified
                    );
                }
                println!("\n{}", "MCP Clients".bold());
                for c in &rep.mcp_clients {
                    let badge = match c.status.as_str() {
                        "configured" => "configured ".green().bold(),
                        "file_exists" => "file_exists".dimmed(),
                        "invalid_json" => "invalid    ".red().bold(),
                        _ => "not_found  ".dimmed(),
                    };
                    println!(
                        "  {:<15} [{}] ({:<7}) {}",
                        c.display_name,
                        badge,
                        c.scope,
                        c.config_path.as_deref().unwrap_or("-")
                    );
                }
                if !rep.recommendations.is_empty() {
                    println!("\n{}", "Notes".bold());
                    for r in &rep.recommendations {
                        println!("  - {r}");
                    }
                }
            }
            if rep.store.exists && !rep.store.healthy {
                process::exit(2);
            }
        }
        Commands::Bench {
            path,
            sa_rate,
            isa_rate,
            queries,
            max_segment_mb,
            no_dupes,
        } => {
            run_benchmark(
                &path,
                sa_rate,
                isa_rate,
                queries,
                max_segment_mb,
                no_dupes,
                cli.mmap,
                cli.json,
            )?;
        }
    }
    Ok(())
}

fn highlight_cli(snippet: &str, terms: &[&str]) -> String {
    let mut pats: Vec<String> = terms
        .iter()
        .filter(|t| t.len() >= 2)
        .map(|t| regex::escape(t))
        .collect();
    if pats.is_empty() {
        return snippet.to_string();
    }
    pats.sort_by_key(|p| std::cmp::Reverse(p.len()));
    let pat = format!("(?i)({})", pats.join("|"));
    let Ok(re) = regex::Regex::new(&pat) else {
        return snippet.to_string();
    };
    re.replace_all(snippet, |caps: &regex::Captures| {
        caps[0].yellow().bold().to_string()
    })
    .into_owned()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[allow(clippy::too_many_arguments)]
fn run_benchmark(
    path: &Path,
    sa_rate: u32,
    isa_rate: u32,
    num_queries: usize,
    max_segment_mb: usize,
    no_dupes: bool,
    query_via_mmap: bool,
    as_json: bool,
) -> Result<()> {
    let tmp_dir = std::env::temp_dir().join(format!("pagevm_bench_{}", process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);

    let mut store = VmStore::open_or_create(&tmp_dir, sa_rate, isa_rate)?;
    let opts = IndexOptions {
        sa_rate,
        isa_rate,
        max_segment_bytes: max_segment_mb * 1024 * 1024,
        detect_dupes_min_len: if no_dupes { None } else { Some(120) },
        ..IndexOptions::default()
    };

    let rep = store.index_path(path, &opts)?;
    let stats = store.stats();
    let throughput_mb_s = if rep.elapsed_ms > 0.0 {
        (stats.live_raw_bytes as f64 / (1024.0 * 1024.0)) / (rep.elapsed_ms / 1000.0)
    } else {
        0.0
    };

    let seg_names = store.manifest().segments.clone();
    drop(store);

    // Reload from disk to measure heap+CRC32 load, full mmap load, mmap+CRC32, and FM-only mmap.
    let t_load = Instant::now();
    let heap_store = VmStore::open(&tmp_dir)?;
    let reload_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let t_mmap_v = Instant::now();
    let mmap_v_store = VmStore::open_mmap(&tmp_dir, true)?;
    let mmap_verify_load_ms = t_mmap_v.elapsed().as_secs_f64() * 1000.0;
    drop(mmap_v_store);

    let t_mmap_fm = Instant::now();
    let mut fm_only_tmp = Vec::with_capacity(seg_names.len());
    for seg_name in &seg_names {
        fm_only_tmp.push(Segment::open_mmap_fm_only(&tmp_dir.join(seg_name), false)?);
    }
    let mmap_fm_only_ms = t_mmap_fm.elapsed().as_secs_f64() * 1000.0;
    drop(fm_only_tmp);

    let t_mmap = Instant::now();
    let mmap_store = VmStore::open_mmap(&tmp_dir, false)?;
    let mmap_load_ms = t_mmap.elapsed().as_secs_f64() * 1000.0;
    let mmap_zero_copy = mmap_store.is_mmap_backed();

    let store = if query_via_mmap {
        drop(heap_store);
        mmap_store
    } else {
        drop(mmap_store);
        heap_store
    };
    let popcount_kernel = active_popcount_kernel();

    // Reconstruct every doc and build concatenated raw buffer for apples-to-apples linear scan comparison
    // + 100% lossless SHA-256 verification.
    let mut raw_docs: Vec<(String, String)> = Vec::new();
    let mut sample_terms: Vec<String> = Vec::new();
    let mut lossless_ok = 0usize;
    let mut lossless_fail = 0usize;

    for d in store.live_docs() {
        let extracted = store.read_doc(&d.path)?;
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(extracted.as_bytes());
        let hex = format!("{:x}", h.finalize());
        if hex == d.sha256 {
            lossless_ok += 1;
        } else {
            lossless_fail += 1;
        }
        // Harvest distinctive terms directly from corpus for fair query sampling.
        for tok in extracted.split(|c: char| !c.is_alphanumeric() && c != '_') {
            if tok.len() >= 6 && tok.len() <= 24 && sample_terms.len() < num_queries * 8 {
                sample_terms.push(tok.to_string());
            }
        }
        raw_docs.push((d.path.clone(), extracted));
    }
    sample_terms.sort();
    sample_terms.dedup();
    let stride = (sample_terms.len() / num_queries.max(1)).max(1);
    let queries: Vec<String> = sample_terms
        .into_iter()
        .step_by(stride)
        .take(num_queries.max(1))
        .collect();

    let mut fm_count_us = Vec::new();
    let mut fm_raw_locate_us = Vec::new();
    let mut fm_locate_us = Vec::new();
    let mut page_search_us = Vec::new();
    let mut linear_scan_us = Vec::new();

    for q in &queries {
        let t = Instant::now();
        let c1 = store.count(q, false);
        fm_count_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);

        let t = Instant::now();
        let _ = store.locate_raw_offsets(q, 10);
        fm_raw_locate_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);

        let t = Instant::now();
        let _ = store.locate(q, false, 10, 40);
        fm_locate_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);

        let t = Instant::now();
        let _ = store.search_pages(q, true, 5);
        page_search_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);

        let t = Instant::now();
        let mut c2 = 0u32;
        for (_, txt) in &raw_docs {
            c2 += txt.matches(q.as_str()).count() as u32;
        }
        linear_scan_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
        let _ = (c1, c2);
    }

    // Measure lossless single-page extraction from BWT.
    let mut extract_page_us = Vec::new();
    for d in store.live_docs().iter().take(25) {
        if let Some(p) = d.pages.get(1).or_else(|| d.pages.first()) {
            let t = Instant::now();
            let _ = store.read_page(&p.addr)?;
            extract_page_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
        }
    }

    fm_count_us.sort_by(f64::total_cmp);
    fm_raw_locate_us.sort_by(f64::total_cmp);
    fm_locate_us.sort_by(f64::total_cmp);
    page_search_us.sort_by(f64::total_cmp);
    linear_scan_us.sort_by(f64::total_cmp);
    extract_page_us.sort_by(f64::total_cmp);

    let count_p50 = percentile(&fm_count_us, 0.50);
    let scan_p50 = percentile(&linear_scan_us, 0.50);
    let speedup = if count_p50 > 0.0 {
        scan_p50 / count_p50
    } else {
        0.0
    };

    // Theoretical reference for naive vector RAG (raw text + 512-char chunks @ 1536-dim fp32 = 6144 B/chunk).
    let est_chunks = (stats.live_raw_bytes / 512).max(1);
    let est_vector_rag_bytes = stats.live_raw_bytes + est_chunks * (1536 * 4 + 256);

    let result = json!({
        "corpus": path.display().to_string(),
        "docs": stats.live_docs,
        "pages": stats.total_pages,
        "lines": stats.total_lines,
        "raw_bytes": stats.live_raw_bytes,
        "pvm_total_bytes": stats.total_pvm_bytes,
        "fm_index_bytes": stats.fm_index_bytes,
        "wavelet_bytes": stats.wavelet_bytes,
        "sampled_sa_bytes": stats.sampled_sa_bytes,
        "sampled_isa_bytes": stats.sampled_isa_bytes,
        "page_table_bytes": stats.page_table_compressed_bytes,
        "pvm_ratio": stats.compression_ratio,
        "fm_only_ratio": stats.fm_only_ratio,
        "est_vector_rag_bytes": est_vector_rag_bytes,
        "est_savings_vs_vector_rag_x": if stats.total_pvm_bytes > 0 { est_vector_rag_bytes as f64 / stats.total_pvm_bytes as f64 } else { 0.0 },
        "segments": stats.segment_count,
        "max_segment_mb": max_segment_mb,
        "no_dupes": no_dupes,
        "build_ms": rep.elapsed_ms,
        "build_throughput_mib_s": throughput_mb_s,
        "build_phases_ms": rep.timings,
        "popcount_kernel": popcount_kernel,
        "query_mode": if query_via_mmap { "mmap" } else { "heap" },
        "mmap_zero_copy": mmap_zero_copy,
        "cold_load_ms": reload_ms,
        "mmap_load_ms": mmap_load_ms,
        "mmap_verify_load_ms": mmap_verify_load_ms,
        "mmap_fm_only_ms": mmap_fm_only_ms,
        "lossless_verified_docs": lossless_ok,
        "lossless_failed_docs": lossless_fail,
        "queries_tested": queries.len(),
        "latency_us": {
            "fm_count_p50": count_p50,
            "fm_count_p95": percentile(&fm_count_us, 0.95),
            "fm_raw_locate10_p50": percentile(&fm_raw_locate_us, 0.50),
            "fm_raw_locate10_p95": percentile(&fm_raw_locate_us, 0.95),
            "fm_locate10_p50": percentile(&fm_locate_us, 0.50),
            "fm_locate10_p95": percentile(&fm_locate_us, 0.95),
            "page_search_p50": percentile(&page_search_us, 0.50),
            "page_search_p95": percentile(&page_search_us, 0.95),
            "extract_page_p50": percentile(&extract_page_us, 0.50),
            "linear_scan_p50": scan_p50,
            "linear_scan_p95": percentile(&linear_scan_us, 0.95),
            "count_speedup_vs_linear": speedup
        }
    });

    drop(store);
    let _ = fs::remove_dir_all(&tmp_dir);

    if as_json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("{}", "PageVM Reproducible Benchmark".bold().cyan());
        println!(
            "  Corpus            : {} ({} docs, {} pages, {})",
            path.display(),
            stats.live_docs,
            stats.total_pages,
            fmt_bytes(stats.live_raw_bytes)
        );
        println!(
            "  Build time        : {:.1} ms ({:.2} MiB/s, {} seg, 0 LLM calls, 0 embeddings)",
            rep.elapsed_ms, throughput_mb_s, stats.segment_count
        );
        let t = &rep.timings;
        let phase_note = if stats.segment_count > 1 {
            "critical-path max; shards/parse/lcp overlapped"
        } else {
            "parse & lcp overlapped"
        };
        println!(
            "    └─ phases (ms)  : walk {:.1} | read+sha {:.1} | sa-is {:.1} | bwt {:.1} | wt {:.1} | lcp {:.1} | parse {:.1} | write {:.1}  ({})",
            t.walk_ms,
            t.read_hash_ms,
            t.sais_ms,
            t.bwt_ms,
            t.wavelet_ms,
            t.lcp_dupes_ms,
            t.parse_ms,
            t.write_ms,
            phase_note
        );
        println!(
            "  Cold load (heap)  : {:.1} ms (+ CRC32) | mmap {:.1} ms (fm-only {:.1} ms, +CRC {:.1} ms, zero-copy: {})",
            reload_ms, mmap_load_ms, mmap_fm_only_ms, mmap_verify_load_ms, mmap_zero_copy
        );
        println!(
            "  Popcount kernel   : {} (queries run on {})",
            popcount_kernel,
            if query_via_mmap { "mmap" } else { "heap" }
        );
        println!(
            "  Lossless SHA-256  : {}/{} verified (0 raw text stored!)",
            lossless_ok,
            lossless_ok + lossless_fail
        );
        println!("\n{}", "Storage Footprint".bold());
        println!(
            "  Raw corpus        : {} (100.0%)",
            fmt_bytes(stats.live_raw_bytes)
        );
        println!(
            "  PageVM .pvm total : {} ({:.1}% of raw)",
            fmt_bytes(stats.total_pvm_bytes).green().bold(),
            stats.compression_ratio * 100.0
        );
        println!(
            "    ├─ FM-Index     : {} ({:.1}% of raw: WT {} + SA {} + ISA {})",
            fmt_bytes(stats.fm_index_bytes),
            stats.fm_only_ratio * 100.0,
            fmt_bytes(stats.wavelet_bytes),
            fmt_bytes(stats.sampled_sa_bytes),
            fmt_bytes(stats.sampled_isa_bytes)
        );
        println!(
            "    └─ Page Table   : {} (binary varint + gzip)",
            fmt_bytes(stats.page_table_compressed_bytes)
        );
        println!(
            "  Naive Vector RAG* : ~{} ({:.1}× larger than .pvm)",
            fmt_bytes(est_vector_rag_bytes).dimmed(),
            est_vector_rag_bytes as f64 / stats.total_pvm_bytes.max(1) as f64
        );
        println!(
            "\n{}",
            format!("Query Latency ({} real corpus terms)", queries.len()).bold()
        );
        println!("  FM-Index count()      : p50 {:>8.1} µs | p95 {:>8.1} µs  ({:.1}× faster than linear scan)",
            count_p50, percentile(&fm_count_us, 0.95), speedup);
        println!(
            "  FM-Index raw loc(10)  : p50 {:>8.1} µs | p95 {:>8.1} µs  (SA offsets only)",
            percentile(&fm_raw_locate_us, 0.50),
            percentile(&fm_raw_locate_us, 0.95)
        );
        println!(
            "  Store locate(10)      : p50 {:>8.1} µs | p95 {:>8.1} µs  (page + line + snippet)",
            percentile(&fm_locate_us, 0.50),
            percentile(&fm_locate_us, 0.95)
        );
        println!(
            "  Structural search()   : p50 {:>8.1} µs | p95 {:>8.1} µs",
            percentile(&page_search_us, 0.50),
            percentile(&page_search_us, 0.95)
        );
        println!(
            "  Lossless page extract : p50 {:>8.1} µs",
            percentile(&extract_page_us, 0.50)
        );
        println!(
            "  Linear full scan      : p50 {:>8.1} µs | p95 {:>8.1} µs",
            scan_p50,
            percentile(&linear_scan_us, 0.95)
        );
        println!("\n  *Estimated baseline: raw text + 512-byte chunks × 1536-dim FP32 embeddings + 256 B HNSW overhead.");
    }

    Ok(())
}
