use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{PageVmError, Result};
use crate::index::{FmBuildTimings, FmIndex};
use crate::mmu::docx::{extract_docx_to_markdown, extract_pdf_via_pdftotext};
use crate::mmu::page_table::{
    CrossRef, DocEntry, PageEntry, PageKind, Segment, SegmentMeta, LINE_ANCHOR_STRIDE,
};
use crate::mmu::parser::{parse_document, ParsedDoc};

pub const MANIFEST_FILE: &str = "manifest.json";
pub const SLEEP_CACHE_FILE: &str = "sleep_state.json";

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn is_probably_binary(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(4096);
    if check_len == 0 {
        return false;
    }
    let slice = &bytes[..check_len];
    if slice.contains(&0) {
        return true;
    }
    // Check UTF-8 validity allowing truncated multi-byte character at buffer end.
    match std::str::from_utf8(slice) {
        Ok(_) => false,
        Err(e) => e.error_len().is_some(),
    }
}

fn normalize_rel_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestDocRef {
    pub segment_id: u64,
    pub doc_id: u32,
    pub sha256: String,
    pub byte_len: u32,
    pub mtime_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub created_unix: u64,
    pub updated_unix: u64,
    pub next_segment_id: u64,
    pub sa_rate: u32,
    pub isa_rate: u32,
    pub segments: Vec<String>,
    /// Superseded or deleted `(segment_id, doc_id)` pairs awaiting sleep-time compaction.
    pub tombstones: Vec<(u64, u32)>,
    /// Active documents keyed by normalized relative path.
    pub docs: BTreeMap<String, ManifestDocRef>,
}

impl Default for Manifest {
    fn default() -> Self {
        let now = now_unix();
        Self {
            version: 1,
            created_unix: now,
            updated_unix: now,
            next_segment_id: 0,
            sa_rate: 32,
            isa_rate: 64,
            segments: Vec::new(),
            tombstones: Vec::new(),
            docs: BTreeMap::new(),
        }
    }
}

/// Optional offline artifacts written by `pagevm sleep`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SleepState {
    pub last_sleep_unix: u64,
    /// Optional concise summary per page virtual address (`doc#pN -> summary`).
    pub page_summaries: BTreeMap<String, String>,
    /// Detected version-override or conflict notices across documents.
    pub conflicts: Vec<ConflictNotice>,
    /// Generated wiki files relative to `<store>/wiki/`.
    pub wiki_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictNotice {
    pub kind: String, // "version_override" | "duplicate_block" | "semantic_conflict"
    pub docs: Vec<String>,
    pub detail: String,
}

fn worker_count(max_cap: usize) -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, max_cap.max(1))
}

struct PendingDoc {
    path: String,
    bytes: Vec<u8>,
    hash: String,
    mtime: u64,
}

enum ScannedFile {
    SkipErr,
    TooLarge,
    Binary,
    Ready(PendingDoc),
}

struct BuiltSegment {
    filename: String,
    segment: Segment,
    fm_timings: FmBuildTimings,
    parse_ms: f64,
    write_ms: f64,
}

fn scan_candidate(
    rel_str: String,
    full_path: &Path,
    max_file_bytes: usize,
    extract_docs: bool,
) -> ScannedFile {
    let meta = match fs::metadata(full_path) {
        Ok(m) => m,
        Err(_) => return ScannedFile::SkipErr,
    };
    if meta.len() as usize > max_file_bytes {
        return ScannedFile::TooLarge;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    if extract_docs {
        let lower = rel_str.to_ascii_lowercase();
        if lower.ends_with(".docx") {
            let raw = match fs::read(full_path) {
                Ok(b) => b,
                Err(_) => return ScannedFile::SkipErr,
            };
            return match extract_docx_to_markdown(&raw) {
                Ok(md) if !md.is_empty() => {
                    let bytes = md.into_bytes();
                    let hash = sha256_hex(&bytes);
                    ScannedFile::Ready(PendingDoc {
                        path: format!("{rel_str}.md"),
                        bytes,
                        hash,
                        mtime,
                    })
                }
                _ => ScannedFile::Binary,
            };
        }
        if lower.ends_with(".pdf") {
            return match extract_pdf_via_pdftotext(full_path, max_file_bytes) {
                Some(bytes) => {
                    let hash = sha256_hex(&bytes);
                    ScannedFile::Ready(PendingDoc {
                        path: format!("{rel_str}.txt"),
                        bytes,
                        hash,
                        mtime,
                    })
                }
                None => ScannedFile::Binary,
            };
        }
    }

    let bytes = match fs::read(full_path) {
        Ok(b) => b,
        Err(_) => return ScannedFile::SkipErr,
    };
    if is_probably_binary(&bytes) {
        return ScannedFile::Binary;
    }
    let hash = sha256_hex(&bytes);
    ScannedFile::Ready(PendingDoc {
        path: rel_str,
        bytes,
        hash,
        mtime,
    })
}

fn parse_docs_parallel(items: &[PendingDoc]) -> (Vec<ParsedDoc>, f64) {
    let t0 = Instant::now();
    let total_bytes: usize = items.iter().map(|d| d.bytes.len()).sum();
    let workers = worker_count(8);
    let parsed =
        if workers > 1 && (items.len() >= 16 || (items.len() >= 4 && total_bytes >= 262_144)) {
            let chunk_len = items.len().div_ceil(workers);
            std::thread::scope(|s| {
                let handles: Vec<_> = items
                    .chunks(chunk_len)
                    .map(|chunk| {
                        s.spawn(move || {
                            chunk
                                .iter()
                                .map(|item| parse_document(&item.path, &item.bytes))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut out = Vec::with_capacity(items.len());
                for h in handles {
                    out.extend(h.join().expect("parser worker thread panicked"));
                }
                out
            })
        } else {
            items
                .iter()
                .map(|item| parse_document(&item.path, &item.bytes))
                .collect()
        };
    (parsed, t0.elapsed().as_secs_f64() * 1000.0)
}

fn build_and_write_segment(
    root_dir: &Path,
    seg_id: u64,
    items: Vec<PendingDoc>,
    sa_rate: u32,
    isa_rate: u32,
    detect_dupes_min_len: Option<usize>,
) -> Result<BuiltSegment> {
    let total_bytes: usize = items.iter().map(|d| d.bytes.len()).sum();
    let overlap_parse = worker_count(2) > 1 && (items.len() >= 4 || total_bytes >= 65_536);

    let (fm_res, (parsed_docs, parse_ms)) = if overlap_parse {
        let items_ref = items.as_slice();
        std::thread::scope(|s| {
            let parse_handle = s.spawn(move || parse_docs_parallel(items_ref));
            let slices: Vec<&[u8]> = items_ref.iter().map(|d| d.bytes.as_slice()).collect();
            let fm_res =
                FmIndex::build_from_docs_timed(&slices, sa_rate, isa_rate, detect_dupes_min_len);
            let parsed = parse_handle.join().expect("parse coordinator panicked");
            (fm_res, parsed)
        })
    } else {
        let slices: Vec<&[u8]> = items.iter().map(|d| d.bytes.as_slice()).collect();
        let fm_res =
            FmIndex::build_from_docs_timed(&slices, sa_rate, isa_rate, detect_dupes_min_len);
        let parsed = parse_docs_parallel(&items);
        (fm_res, parsed)
    };

    let (fm, fm_starts, repeated_blocks, fm_timings) = fm_res?;

    let mut docs = Vec::with_capacity(items.len());
    let mut raw_bytes = 0u64;
    for (idx, (item, parsed)) in items.into_iter().zip(parsed_docs).enumerate() {
        let byte_len = item.bytes.len();
        raw_bytes += byte_len as u64;
        docs.push(DocEntry {
            doc_id: idx as u32,
            path: item.path,
            language: parsed.language,
            sha256: item.hash,
            fm_start: fm_starts[idx],
            byte_len: byte_len as u32,
            line_count: parsed.line_count,
            est_tokens: parsed.est_tokens,
            mtime_unix: item.mtime,
            metadata: parsed.metadata,
            pages: parsed.pages,
            refs: parsed.refs,
            line_anchors: parsed.line_anchors,
        });
    }

    let meta = SegmentMeta {
        segment_id: seg_id,
        created_unix: now_unix(),
        raw_bytes,
        docs,
        repeated_blocks,
    };

    let t_write = Instant::now();
    let filename = format!("seg_{seg_id:06}.pvm");
    let seg_path = root_dir.join(&filename);
    let tmp_path = root_dir.join(format!("{filename}.tmp"));
    let (file_bytes, meta_compressed_bytes, fm_serialized_bytes) = {
        let f = File::create(&tmp_path)?;
        let mut bw = BufWriter::with_capacity(256 * 1024, f);
        Segment::write_pvm(&meta, &fm, &mut bw)?
    };
    fs::rename(&tmp_path, &seg_path)?;
    let write_ms = t_write.elapsed().as_secs_f64() * 1000.0;

    Ok(BuiltSegment {
        filename,
        segment: Segment::from_eager(
            meta,
            fm,
            file_bytes,
            meta_compressed_bytes,
            fm_serialized_bytes,
        ),
        fm_timings,
        parse_ms,
        write_ms,
    })
}

fn partition_pending(items: Vec<PendingDoc>, max_segment_bytes: usize) -> Vec<Vec<PendingDoc>> {
    if max_segment_bytes == 0 || items.len() <= 1 {
        return vec![items];
    }
    let total: usize = items.iter().map(|d| d.bytes.len()).sum();
    if total <= max_segment_bytes {
        return vec![items];
    }
    let mut shards: Vec<Vec<PendingDoc>> = Vec::new();
    let mut cur: Vec<PendingDoc> = Vec::new();
    let mut cur_bytes = 0usize;
    for item in items {
        let blen = item.bytes.len();
        if !cur.is_empty() && cur_bytes.saturating_add(blen) > max_segment_bytes {
            shards.push(cur);
            cur = Vec::new();
            cur_bytes = 0;
        }
        cur_bytes = cur_bytes.saturating_add(blen);
        cur.push(item);
    }
    if !cur.is_empty() {
        shards.push(cur);
    }
    shards
}

#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub sa_rate: u32,
    pub isa_rate: u32,
    pub max_file_bytes: usize,
    /// Optional soft raw-byte cap per newly built `.pvm` segment (`0` = single segment).
    /// When exceeded, PageVM splits documents into deterministic shards and builds `SA-IS` in parallel.
    pub max_segment_bytes: usize,
    pub prune_deleted: bool,
    pub detect_dupes_min_len: Option<usize>,
    pub respect_gitignore: bool,
    /// Extract layout-preserving Markdown from `.docx` files (pure Rust, zero new crates)
    /// and text from `.pdf` files when `pdftotext` is available on `PATH`.
    /// Stored under `<file>.docx.md` / `<file>.pdf.txt` so SHA-256 `export` stays valid & honest.
    pub extract_docs: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            sa_rate: 32,
            isa_rate: 64,
            max_file_bytes: 32 * 1024 * 1024,
            max_segment_bytes: 0,
            prune_deleted: false,
            detect_dupes_min_len: Some(120),
            respect_gitignore: true,
            extract_docs: false,
        }
    }
}

/// Phase-by-phase build timings (milliseconds) collected during `VmStore::index_path`.
/// Note that `parse_ms` overlaps concurrently with FM-Index building and `lcp_dupes_ms`
/// overlaps with `bwt_ms + wavelet_ms`. When multiple sharded segments are built in parallel,
/// segment-level timings record the critical-path maximum across shards.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildPhaseTimings {
    pub walk_ms: f64,
    pub read_hash_ms: f64,
    pub sais_ms: f64,
    pub bwt_ms: f64,
    pub lcp_dupes_ms: f64,
    pub wavelet_ms: f64,
    pub parse_ms: f64,
    pub write_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexReport {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub pruned: usize,
    pub skipped_binary: usize,
    pub skipped_too_large: usize,
    pub raw_bytes_indexed: u64,
    pub segment_bytes_written: u64,
    #[serde(default)]
    pub segments_written: usize,
    pub elapsed_ms: f64,
    #[serde(default)]
    pub timings: BuildPhaseTimings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreStats {
    pub store_path: String,
    pub segment_count: usize,
    pub live_docs: usize,
    pub tombstoned_docs: usize,
    pub total_pages: usize,
    pub total_lines: u64,
    pub total_est_tokens: u64,
    pub live_raw_bytes: u64,
    pub total_pvm_bytes: u64,
    pub fm_index_bytes: u64,
    pub wavelet_bytes: u64,
    pub sampled_sa_bytes: u64,
    pub sampled_isa_bytes: u64,
    pub page_table_compressed_bytes: u64,
    pub compression_ratio: f64,
    pub fm_only_ratio: f64,
    pub sa_rate: u32,
    pub isa_rate: u32,
    pub repeated_blocks: usize,
    pub cached_summaries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HitLocation {
    pub doc_path: String,
    pub page_addr: String,
    pub page_title: String,
    pub page_kind: String,
    pub byte_offset: u32,
    pub line: u32,
    pub col: u32,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageSearchHit {
    pub page_addr: String,
    pub doc_path: String,
    pub title: String,
    pub kind: String,
    pub depth: u8,
    pub line_start: u32,
    pub line_end: u32,
    pub est_tokens: u32,
    pub score: f64,
    pub matched_terms: Vec<String>,
    pub total_hits: u32,
    pub sample_lines: Vec<u32>,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuoteVerification {
    pub verified: bool,
    pub exact_match_count: u32,
    pub locations: Vec<HitLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedDuplicate {
    pub length: u32,
    pub count: u32,
    pub preview: String,
    pub occurrences: Vec<(String, String, u32)>, // (doc_path, page_addr, line)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportReport {
    pub out_dir: String,
    pub docs_exported: usize,
    pub bytes_written: u64,
    pub sha256_verified: usize,
    pub sha256_mismatches: usize,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkSummary {
    pub doc_path: String,
    pub outgoing: Vec<CrossRef>,
    pub incoming: Vec<CrossRef>,
}

/// Options controlling how `VmStore` loads `.pvm` segment files from disk.
#[derive(Debug, Clone, Copy)]
pub struct OpenOptions {
    /// Load `.pvm` segments via read-only OS memory mapping (`FmIndex` stays demand-paged, zero-copy).
    pub mmap: bool,
    /// Verify the full trailing CRC32 checksum across every `.pvm` segment on open.
    /// Always enforced when `mmap` is `false`; optional when `mmap` is `true`.
    pub verify_crc: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            mmap: false,
            verify_crc: true,
        }
    }
}

impl OpenOptions {
    pub fn heap() -> Self {
        Self::default()
    }

    pub fn mmap(verify_crc: bool) -> Self {
        Self {
            mmap: true,
            verify_crc,
        }
    }
}

/// LSM-style multi-segment Virtual Memory Store backed by checksummed `.pvm` FM-Index files.
pub struct VmStore {
    root_dir: PathBuf,
    manifest: Manifest,
    segments: Vec<Segment>,
    tombstone_set: HashSet<(u64, u32)>,
    sleep_state: SleepState,
}

fn load_segment_with_options(seg_path: &Path, opts: OpenOptions) -> Result<Segment> {
    if opts.mmap {
        Segment::open_mmap(seg_path, opts.verify_crc)
    } else {
        let f = File::open(seg_path)?;
        Segment::read_pvm(BufReader::with_capacity(256 * 1024, f))
    }
}

impl VmStore {
    pub fn open(store_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(store_dir, OpenOptions::heap())
    }

    /// Open a store using zero-copy read-only OS `mmap` for `FmIndex` segments.
    /// Pass `verify_crc = true` to verify the full trailing CRC32 across every mapped file.
    pub fn open_mmap(store_dir: impl AsRef<Path>, verify_crc: bool) -> Result<Self> {
        Self::open_with_options(store_dir, OpenOptions::mmap(verify_crc))
    }

    pub fn open_with_options(store_dir: impl AsRef<Path>, opts: OpenOptions) -> Result<Self> {
        let root_dir = store_dir.as_ref().to_path_buf();
        let manifest_path = root_dir.join(MANIFEST_FILE);
        if !manifest_path.exists() {
            return Err(PageVmError::NotFound(format!(
                "no PageVM store found at {} (run `pagevm index <path>` first)",
                root_dir.display()
            )));
        }
        let manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        let tombstone_set: HashSet<(u64, u32)> = manifest.tombstones.iter().copied().collect();

        let segments = if manifest.segments.len() > 1 && worker_count(8) > 1 {
            let n_segs = manifest.segments.len();
            let workers = n_segs.min(worker_count(8));
            let next_idx = AtomicUsize::new(0);
            let slots: Mutex<Vec<Option<Result<Segment>>>> =
                Mutex::new((0..n_segs).map(|_| None).collect());
            let seg_names = manifest.segments.as_slice();
            let root_ref = root_dir.as_path();

            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= n_segs {
                            break;
                        }
                        let seg_path = root_ref.join(&seg_names[i]);
                        let res = load_segment_with_options(&seg_path, opts);
                        slots.lock().unwrap()[i] = Some(res);
                    });
                }
            });

            let mut out = Vec::with_capacity(n_segs);
            for slot in slots.into_inner().unwrap() {
                out.push(slot.expect("every segment slot populated")?);
            }
            out
        } else {
            let mut out = Vec::with_capacity(manifest.segments.len());
            for seg_name in &manifest.segments {
                let seg_path = root_dir.join(seg_name);
                out.push(load_segment_with_options(&seg_path, opts)?);
            }
            out
        };

        let sleep_path = root_dir.join(SLEEP_CACHE_FILE);
        let sleep_state = if sleep_path.exists() {
            serde_json::from_slice(&fs::read(&sleep_path)?).unwrap_or_default()
        } else {
            SleepState::default()
        };

        Ok(Self {
            root_dir,
            manifest,
            segments,
            tombstone_set,
            sleep_state,
        })
    }

    pub fn open_or_create(
        store_dir: impl AsRef<Path>,
        sa_rate: u32,
        isa_rate: u32,
    ) -> Result<Self> {
        Self::open_or_create_with_options(store_dir, sa_rate, isa_rate, OpenOptions::heap())
    }

    pub fn open_or_create_with_options(
        store_dir: impl AsRef<Path>,
        sa_rate: u32,
        isa_rate: u32,
        opts: OpenOptions,
    ) -> Result<Self> {
        let root_dir = store_dir.as_ref().to_path_buf();
        if root_dir.join(MANIFEST_FILE).exists() {
            return Self::open_with_options(root_dir, opts);
        }
        fs::create_dir_all(&root_dir)?;
        let manifest = Manifest {
            sa_rate: sa_rate.max(1).next_power_of_two(),
            isa_rate: isa_rate.max(1).next_power_of_two(),
            ..Manifest::default()
        };
        let store = Self {
            root_dir,
            manifest,
            segments: Vec::new(),
            tombstone_set: HashSet::new(),
            sleep_state: SleepState::default(),
        };
        store.save_manifest()?;
        Ok(store)
    }

    /// Whether at least one loaded segment is backed by a zero-copy OS memory mapping.
    pub fn is_mmap_backed(&self) -> bool {
        self.segments.iter().any(|s| s.fm.is_mmap_backed())
    }

    /// Fast single-shot exact/case-insensitive count.
    /// When `opts.mmap` is set and the store has no tombstones, maps ONLY the `FmIndex` section
    /// of each `.pvm` file and skips Page Table gzip decompression completely.
    pub fn count_fast(
        store_dir: impl AsRef<Path>,
        pattern: &str,
        case_insensitive: bool,
        opts: OpenOptions,
    ) -> Result<u32> {
        if !opts.mmap {
            let store = Self::open_with_options(store_dir, opts)?;
            return Ok(store.count(pattern, case_insensitive));
        }
        let root_dir = store_dir.as_ref();
        let manifest_path = root_dir.join(MANIFEST_FILE);
        if !manifest_path.exists() {
            return Err(PageVmError::NotFound(format!(
                "no PageVM store found at {} (run `pagevm index <path>` first)",
                root_dir.display()
            )));
        }
        let manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        if !manifest.tombstones.is_empty() {
            let store = Self::open_with_options(root_dir, opts)?;
            return Ok(store.count(pattern, case_insensitive));
        }
        let pat = pattern.as_bytes();
        if pat.is_empty() {
            return Ok(0);
        }
        let mut total = 0u32;
        for seg_name in &manifest.segments {
            let fm = Segment::open_mmap_fm_only(&root_dir.join(seg_name), opts.verify_crc)?;
            total += if case_insensitive {
                fm.locate_case_insensitive(pat, 0).0
            } else {
                fm.count(pat)
            };
        }
        Ok(total)
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn sleep_state(&self) -> &SleepState {
        &self.sleep_state
    }

    pub fn sleep_state_mut(&mut self) -> &mut SleepState {
        &mut self.sleep_state
    }

    pub fn save_sleep_state(&self) -> Result<()> {
        let p = self.root_dir.join(SLEEP_CACHE_FILE);
        let tmp = self.root_dir.join("sleep_state.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.sleep_state)?)?;
        fs::rename(&tmp, &p)?;
        Ok(())
    }

    fn save_manifest(&self) -> Result<()> {
        let p = self.root_dir.join(MANIFEST_FILE);
        let tmp = self.root_dir.join("manifest.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.manifest)?)?;
        fs::rename(&tmp, &p)?;
        Ok(())
    }

    #[inline]
    fn is_live(&self, seg_id: u64, doc_id: u32) -> bool {
        !self.tombstone_set.contains(&(seg_id, doc_id))
    }

    /// Incrementally index a file or directory into a new checksummed `.pvm` segment.
    pub fn index_path(
        &mut self,
        source: impl AsRef<Path>,
        opts: &IndexOptions,
    ) -> Result<IndexReport> {
        let t0 = Instant::now();
        let source = source.as_ref();
        if !source.exists() {
            return Err(PageVmError::NotFound(format!(
                "input path does not exist: {}",
                source.display()
            )));
        }

        let mut report = IndexReport {
            added: 0,
            updated: 0,
            unchanged: 0,
            pruned: 0,
            skipped_binary: 0,
            skipped_too_large: 0,
            raw_bytes_indexed: 0,
            segment_bytes_written: 0,
            segments_written: 0,
            elapsed_ms: 0.0,
            timings: BuildPhaseTimings::default(),
        };

        let t_walk = Instant::now();
        enum StoreFilter {
            None,
            SkipAll,
            SkipRelPrefix(String),
            CanonicalizeEach(PathBuf),
        }

        let store_canon = fs::canonicalize(&self.root_dir).ok();
        let source_canon = fs::canonicalize(source).ok();
        let store_filter = match (&source_canon, &store_canon) {
            (Some(src_c), Some(st_c)) if src_c == st_c => StoreFilter::SkipAll,
            (Some(src_c), Some(st_c)) => match st_c.strip_prefix(src_c) {
                Ok(rel) => {
                    let norm = normalize_rel_path(rel);
                    if norm.is_empty() {
                        StoreFilter::SkipAll
                    } else {
                        StoreFilter::SkipRelPrefix(norm)
                    }
                }
                Err(_) => StoreFilter::None,
            },
            (None, Some(st_c)) => StoreFilter::CanonicalizeEach(st_c.clone()),
            _ => StoreFilter::None,
        };

        let mut candidates: Vec<(String, PathBuf)> = Vec::new();
        if source.is_file() {
            let name = source
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "document".to_string());
            candidates.push((name, source.to_path_buf()));
        } else if !matches!(store_filter, StoreFilter::SkipAll) {
            let respect_gitignore = opts.respect_gitignore;
            let mut wb = WalkBuilder::new(source);
            wb.hidden(true)
                .require_git(false)
                .git_ignore(respect_gitignore)
                .git_global(respect_gitignore)
                .git_exclude(respect_gitignore)
                .filter_entry(move |e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
                    if !is_dir {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    if matches!(name.as_ref(), ".git" | ".pagevm") {
                        return false;
                    }
                    if respect_gitignore
                        && matches!(
                            name.as_ref(),
                            "node_modules"
                                | "target"
                                | ".venv"
                                | "venv"
                                | "__pycache__"
                                | ".next"
                                | ".nuxt"
                        )
                    {
                        return false;
                    }
                    true
                });
            for entry in wb.build().flatten() {
                let path = entry.path();
                let is_file = match entry.file_type() {
                    Some(ft) if ft.is_file() => true,
                    Some(ft) if ft.is_symlink() => path.is_file(),
                    Some(_) => false,
                    None => path.is_file(),
                };
                if !is_file {
                    continue;
                }
                if path.extension().and_then(|s| s.to_str()) == Some("pvm") {
                    continue;
                }
                let rel = path.strip_prefix(source).unwrap_or(path);
                let rel_str = normalize_rel_path(rel);
                if rel_str.starts_with(".git/") || rel_str.starts_with(".pagevm/") {
                    continue;
                }
                match &store_filter {
                    StoreFilter::SkipRelPrefix(prefix)
                        if rel_str == *prefix
                            || (rel_str.starts_with(prefix.as_str())
                                && rel_str.as_bytes().get(prefix.len()) == Some(&b'/')) =>
                    {
                        continue;
                    }
                    StoreFilter::CanonicalizeEach(sc) => {
                        if let Ok(pc) = fs::canonicalize(path) {
                            if pc.starts_with(sc) {
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
                candidates.push((rel_str, path.to_path_buf()));
            }
            candidates.sort_by(|a, b| a.0.cmp(&b.0));
        }
        report.timings.walk_ms = t_walk.elapsed().as_secs_f64() * 1000.0;

        let t_read = Instant::now();
        let max_file_bytes = opts.max_file_bytes;
        let extract_docs = opts.extract_docs;
        let workers = worker_count(8);
        let scanned: Vec<ScannedFile> = if workers > 1 && candidates.len() >= 16 {
            let n = candidates.len();
            let chunk_len = n.div_ceil(workers);
            std::thread::scope(|s| {
                let handles: Vec<_> = candidates
                    .chunks(chunk_len)
                    .map(|chunk| {
                        s.spawn(move || {
                            chunk
                                .iter()
                                .map(|(rel_str, full_path)| {
                                    scan_candidate(
                                        rel_str.clone(),
                                        full_path,
                                        max_file_bytes,
                                        extract_docs,
                                    )
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut out = Vec::with_capacity(n);
                for h in handles {
                    out.extend(h.join().expect("file scanner thread panicked"));
                }
                out
            })
        } else {
            candidates
                .into_iter()
                .map(|(rel_str, full_path)| {
                    scan_candidate(rel_str, &full_path, max_file_bytes, extract_docs)
                })
                .collect()
        };
        report.timings.read_hash_ms = t_read.elapsed().as_secs_f64() * 1000.0;

        let mut seen_paths = HashSet::with_capacity(scanned.len());
        let mut pending: Vec<PendingDoc> = Vec::new();
        for item in scanned {
            match item {
                ScannedFile::SkipErr => {}
                ScannedFile::TooLarge => report.skipped_too_large += 1,
                ScannedFile::Binary => report.skipped_binary += 1,
                ScannedFile::Ready(doc) => {
                    seen_paths.insert(doc.path.clone());
                    if let Some(existing) = self.manifest.docs.get(&doc.path) {
                        if existing.sha256 == doc.hash {
                            report.unchanged += 1;
                            continue;
                        }
                        report.updated += 1;
                    } else {
                        report.added += 1;
                    }
                    report.raw_bytes_indexed += doc.bytes.len() as u64;
                    pending.push(doc);
                }
            }
        }

        if opts.prune_deleted && source.is_dir() {
            let to_delete: Vec<String> = self
                .manifest
                .docs
                .keys()
                .filter(|k| !seen_paths.contains(*k))
                .cloned()
                .collect();
            for k in to_delete {
                if let Some(old) = self.manifest.docs.remove(&k) {
                    let key = (old.segment_id, old.doc_id);
                    if self.tombstone_set.insert(key) {
                        self.manifest.tombstones.push(key);
                    }
                    report.pruned += 1;
                }
            }
        }

        if !pending.is_empty() {
            let shards = partition_pending(pending, opts.max_segment_bytes);
            let (seg_bytes, seg_count, seg_timings) = self.append_segments(
                shards,
                opts.sa_rate,
                opts.isa_rate,
                opts.detect_dupes_min_len,
            )?;
            report.segment_bytes_written = seg_bytes;
            report.segments_written = seg_count;
            report.timings.sais_ms = seg_timings.sais_ms;
            report.timings.bwt_ms = seg_timings.bwt_ms;
            report.timings.lcp_dupes_ms = seg_timings.lcp_dupes_ms;
            report.timings.wavelet_ms = seg_timings.wavelet_ms;
            report.timings.parse_ms = seg_timings.parse_ms;
            report.timings.write_ms = seg_timings.write_ms;
        } else if report.pruned > 0 {
            self.manifest.updated_unix = now_unix();
            self.save_manifest()?;
        }

        report.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(report)
    }

    /// Add or update a single in-memory document via a lightweight LSM delta segment.
    pub fn upsert_document(&mut self, rel_path: &str, bytes: &[u8]) -> Result<bool> {
        let norm = normalize_rel_path(Path::new(rel_path));
        let hash = sha256_hex(bytes);
        if let Some(existing) = self.manifest.docs.get(&norm) {
            if existing.sha256 == hash {
                return Ok(false);
            }
        }
        let sa_rate = self.manifest.sa_rate;
        let isa_rate = self.manifest.isa_rate;
        self.append_segments(
            vec![vec![PendingDoc {
                path: norm,
                bytes: bytes.to_vec(),
                hash,
                mtime: now_unix(),
            }]],
            sa_rate,
            isa_rate,
            None,
        )?;
        Ok(true)
    }

    /// Tombstone a document by path (reclaimed during `compact()` / `pagevm sleep`).
    pub fn delete_document(&mut self, rel_path: &str) -> Result<bool> {
        let norm = normalize_rel_path(Path::new(rel_path));
        if let Some(old) = self.manifest.docs.remove(&norm) {
            let key = (old.segment_id, old.doc_id);
            if self.tombstone_set.insert(key) {
                self.manifest.tombstones.push(key);
            }
            self.manifest.updated_unix = now_unix();
            self.save_manifest()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn append_segments(
        &mut self,
        shards: Vec<Vec<PendingDoc>>,
        sa_rate: u32,
        isa_rate: u32,
        detect_dupes_min_len: Option<usize>,
    ) -> Result<(u64, usize, BuildPhaseTimings)> {
        let base_seg_id = self.manifest.next_segment_id;
        let shard_count = shards.len();
        let root_ref = self.root_dir.as_path();

        let built_results: Vec<Result<BuiltSegment>> = if shard_count > 1 && worker_count(8) > 1 {
            let workers = shard_count.min(worker_count(8));
            let queue: Mutex<Vec<(usize, u64, Vec<PendingDoc>)>> = Mutex::new(
                shards
                    .into_iter()
                    .enumerate()
                    .map(|(i, docs)| (i, base_seg_id + i as u64, docs))
                    .rev()
                    .collect(),
            );
            let out_slots: Mutex<Vec<Option<Result<BuiltSegment>>>> =
                Mutex::new((0..shard_count).map(|_| None).collect());

            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| loop {
                        let task = queue.lock().unwrap().pop();
                        let Some((idx, seg_id, docs)) = task else {
                            break;
                        };
                        let res = build_and_write_segment(
                            root_ref,
                            seg_id,
                            docs,
                            sa_rate,
                            isa_rate,
                            detect_dupes_min_len,
                        );
                        out_slots.lock().unwrap()[idx] = Some(res);
                    });
                }
            });

            out_slots
                .into_inner()
                .unwrap()
                .into_iter()
                .map(|opt| opt.expect("every shard slot populated"))
                .collect()
        } else {
            shards
                .into_iter()
                .enumerate()
                .map(|(i, docs)| {
                    build_and_write_segment(
                        root_ref,
                        base_seg_id + i as u64,
                        docs,
                        sa_rate,
                        isa_rate,
                        detect_dupes_min_len,
                    )
                })
                .collect()
        };

        let mut built: Vec<BuiltSegment> = Vec::with_capacity(shard_count);
        let mut first_err: Option<PageVmError> = None;
        for res in built_results {
            match res {
                Ok(bs) => built.push(bs),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            for bs in built {
                let _ = fs::remove_file(self.root_dir.join(bs.filename));
            }
            return Err(err);
        }

        let mut total_bytes = 0u64;
        let mut timings = BuildPhaseTimings::default();
        for bs in built {
            let seg_id = bs.segment.segment_id();
            total_bytes += bs.segment.file_bytes;
            timings.sais_ms = timings.sais_ms.max(bs.fm_timings.sais_ms);
            timings.bwt_ms = timings.bwt_ms.max(bs.fm_timings.bwt_ms);
            timings.lcp_dupes_ms = timings.lcp_dupes_ms.max(bs.fm_timings.lcp_dupes_ms);
            timings.wavelet_ms = timings.wavelet_ms.max(bs.fm_timings.wavelet_ms);
            timings.parse_ms = timings.parse_ms.max(bs.parse_ms);
            timings.write_ms = timings.write_ms.max(bs.write_ms);

            for d in bs.segment.iter_docs() {
                if let Some(old) = self.manifest.docs.insert(
                    d.path.clone(),
                    ManifestDocRef {
                        segment_id: seg_id,
                        doc_id: d.doc_id,
                        sha256: d.sha256.clone(),
                        byte_len: d.byte_len,
                        mtime_unix: d.mtime_unix,
                    },
                ) {
                    let key = (old.segment_id, old.doc_id);
                    if self.tombstone_set.insert(key) {
                        self.manifest.tombstones.push(key);
                    }
                }
            }

            self.manifest.segments.push(bs.filename);
            self.manifest.next_segment_id += 1;
            self.segments.push(bs.segment);
        }

        self.manifest.updated_unix = now_unix();
        self.save_manifest()?;

        Ok((total_bytes, shard_count, timings))
    }

    /// Merge all active LSM segments into a single fresh compressed `.pvm` self-index,
    /// stripping tombstones and recomputing cross-corpus LCP repeated blocks.
    /// Reconstructs every live document straight from the compressed BWT (original files not needed).
    pub fn compact(&mut self, min_dupe_len: usize) -> Result<(usize, u64, u64)> {
        let old_seg_count = self.segments.len();
        let old_bytes: u64 = self.segments.iter().map(|s| s.file_bytes).sum();
        if old_seg_count == 0 {
            return Ok((0, 0, 0));
        }

        let doc_paths: Vec<String> = self.manifest.docs.keys().cloned().collect();
        let workers = worker_count(8);
        let live_items: Vec<PendingDoc> = if workers > 1 && doc_paths.len() >= 16 {
            let this: &VmStore = self;
            let chunk_len = doc_paths.len().div_ceil(workers);
            std::thread::scope(|s| {
                let handles: Vec<_> = doc_paths
                    .chunks(chunk_len)
                    .map(|chunk| {
                        s.spawn(move || {
                            let mut part = Vec::with_capacity(chunk.len());
                            for path in chunk {
                                if let Some((seg, doc)) = this.find_live_doc(path) {
                                    let bytes = seg
                                        .fm
                                        .extract_range(doc.fm_start, doc.fm_start + doc.byte_len);
                                    part.push(PendingDoc {
                                        path: doc.path.clone(),
                                        bytes,
                                        hash: doc.sha256.clone(),
                                        mtime: doc.mtime_unix,
                                    });
                                }
                            }
                            part
                        })
                    })
                    .collect();
                let mut out = Vec::with_capacity(doc_paths.len());
                for h in handles {
                    out.extend(h.join().expect("compact extractor thread panicked"));
                }
                out
            })
        } else {
            let mut out = Vec::with_capacity(doc_paths.len());
            for path in &doc_paths {
                if let Some((seg, doc)) = self.find_live_doc(path) {
                    let bytes = seg
                        .fm
                        .extract_range(doc.fm_start, doc.fm_start + doc.byte_len);
                    out.push(PendingDoc {
                        path: doc.path.clone(),
                        bytes,
                        hash: doc.sha256.clone(),
                        mtime: doc.mtime_unix,
                    });
                }
            }
            out
        };

        let old_files = self.manifest.segments.clone();
        let sa_rate = self.manifest.sa_rate;
        let isa_rate = self.manifest.isa_rate;

        if live_items.is_empty() {
            self.segments.clear();
            self.manifest.segments.clear();
            self.manifest.tombstones.clear();
            self.tombstone_set.clear();
            self.manifest.docs.clear();
            self.manifest.updated_unix = now_unix();
            self.save_manifest()?;
            for f in old_files {
                let _ = fs::remove_file(self.root_dir.join(f));
            }
            return Ok((old_seg_count, old_bytes, 0));
        }

        let new_seg_id = self.manifest.next_segment_id;
        let built = build_and_write_segment(
            &self.root_dir,
            new_seg_id,
            live_items,
            sa_rate,
            isa_rate,
            Some(min_dupe_len),
        )?;
        let file_bytes = built.segment.file_bytes;

        let mut new_doc_map = BTreeMap::new();
        for d in built.segment.iter_docs() {
            new_doc_map.insert(
                d.path.clone(),
                ManifestDocRef {
                    segment_id: new_seg_id,
                    doc_id: d.doc_id,
                    sha256: d.sha256.clone(),
                    byte_len: d.byte_len,
                    mtime_unix: d.mtime_unix,
                },
            );
        }

        self.manifest.docs = new_doc_map;
        self.manifest.segments = vec![built.filename];
        self.manifest.tombstones.clear();
        self.tombstone_set.clear();
        self.manifest.next_segment_id += 1;
        self.manifest.updated_unix = now_unix();
        self.save_manifest()?;

        self.segments = vec![built.segment];

        for f in old_files {
            let _ = fs::remove_file(self.root_dir.join(f));
        }

        Ok((old_seg_count, old_bytes, file_bytes))
    }

    pub fn live_docs(&self) -> Vec<&DocEntry> {
        let mut out = Vec::with_capacity(self.manifest.docs.len());
        for seg in &self.segments {
            seg.preload_all_docs();
            let sid = seg.segment_id();
            for d in seg.iter_docs() {
                if self.is_live(sid, d.doc_id) {
                    out.push(d);
                }
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// Lazily return `(total_matching_docs, docs_slice)` filtered by an optional path substring
    /// and paginated with `(offset, limit)`. On `PVM1` v5 stores, inflates ONLY the metadata
    /// blocks owning the returned slice instead of preloading the whole corpus.
    pub fn live_docs_page(
        &self,
        path_filter: &str,
        offset: usize,
        limit: usize,
    ) -> (usize, Vec<&DocEntry>) {
        let seg_by_id: HashMap<u64, &Segment> =
            self.segments.iter().map(|s| (s.segment_id(), s)).collect();
        let mut total = 0usize;
        let mut out = Vec::with_capacity(limit.min(self.manifest.docs.len()));
        for (path, mref) in &self.manifest.docs {
            if !path_filter.is_empty() && !path.contains(path_filter) {
                continue;
            }
            if total >= offset && out.len() < limit {
                if let Some(seg) = seg_by_id.get(&mref.segment_id) {
                    if let Some(doc) = seg.doc(mref.doc_id as usize) {
                        out.push(doc);
                    }
                }
            }
            total += 1;
        }
        (total, out)
    }

    /// Return `(inflated_meta_blocks, total_meta_blocks)` summed across all segments.
    pub fn loaded_meta_blocks(&self) -> (usize, usize) {
        let mut loaded = 0usize;
        let mut total = 0usize;
        for seg in &self.segments {
            let (l, t) = seg.loaded_meta_blocks();
            loaded += l;
            total += t;
        }
        (loaded, total)
    }

    /// True when every segment uses `PVM1` v5 demand-paged lazy Page Tables.
    pub fn is_meta_lazy(&self) -> bool {
        !self.segments.is_empty() && self.segments.iter().all(|s| s.is_meta_lazy())
    }

    fn find_live_doc(&self, doc_path: &str) -> Option<(&Segment, &DocEntry)> {
        let norm = normalize_rel_path(Path::new(doc_path));
        let mref = self.manifest.docs.get(&norm)?;
        let seg = self
            .segments
            .iter()
            .find(|s| s.segment_id() == mref.segment_id)?;
        let doc = seg.doc(mref.doc_id as usize)?;
        Some((seg, doc))
    }

    /// Return the estimated token count of a live document (whole file), if present.
    pub fn doc_est_tokens(&self, doc_path: &str) -> Option<u32> {
        self.find_live_doc(doc_path).map(|(_, d)| d.est_tokens)
    }

    /// Resolve a virtual address like `path/to/file.md#p3` (or bare `path/to/file.md` -> `#p0`).
    pub fn resolve_page(&self, page_addr: &str) -> Result<(&Segment, &DocEntry, &PageEntry)> {
        let (doc_part, pid) = if let Some((left, right)) = page_addr.rsplit_once("#p") {
            let id = right.parse::<u32>().map_err(|_| {
                PageVmError::InvalidQuery(format!("invalid page address: {page_addr}"))
            })?;
            (left, id)
        } else {
            (page_addr, 0)
        };
        let (seg, doc) = self
            .find_live_doc(doc_part)
            .ok_or_else(|| PageVmError::NotFound(format!("document not found: {doc_part}")))?;
        let page = doc
            .pages
            .get(pid as usize)
            .ok_or_else(|| PageVmError::NotFound(format!("page not found: {page_addr}")))?;
        Ok((seg, doc, page))
    }

    /// Losslessly read a complete document directly from the compressed FM-Index.
    pub fn read_doc(&self, doc_path: &str) -> Result<String> {
        let (seg, doc) = self
            .find_live_doc(doc_path)
            .ok_or_else(|| PageVmError::NotFound(format!("document not found: {doc_path}")))?;
        let bytes = seg
            .fm
            .extract_range(doc.fm_start, doc.fm_start + doc.byte_len);
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Losslessly read a complete structural page (`doc#pN`) directly from the compressed FM-Index.
    pub fn read_page(&self, page_addr: &str) -> Result<(PageEntry, String)> {
        let (seg, doc, page) = self.resolve_page(page_addr)?;
        let bytes = seg
            .fm
            .extract_range(doc.fm_start + page.byte_start, doc.fm_start + page.byte_end);
        Ok((page.clone(), String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Losslessly read 1-indexed inclusive line range `[line_start, line_end]` from a document.
    pub fn read_lines(&self, doc_path: &str, line_start: u32, line_end: u32) -> Result<String> {
        let (seg, doc) = self
            .find_live_doc(doc_path)
            .ok_or_else(|| PageVmError::NotFound(format!("document not found: {doc_path}")))?;
        let start = line_start.max(1);
        let end = line_end.max(start);

        let (base_byte, base_line, end_byte) = if !doc.line_anchors.is_empty() {
            let start_anchor = ((start - 1) / LINE_ANCHOR_STRIDE) as usize;
            let s_idx = start_anchor.min(doc.line_anchors.len() - 1);
            let b_start = doc.line_anchors[s_idx];
            let l_start = (s_idx as u32) * LINE_ANCHOR_STRIDE + 1;
            let end_anchor = (end / LINE_ANCHOR_STRIDE) as usize + 1;
            let b_end = if end_anchor < doc.line_anchors.len() {
                doc.line_anchors[end_anchor]
            } else {
                doc.byte_len
            };
            (b_start, l_start, b_end)
        } else {
            let mut best = &doc.pages[0];
            for p in &doc.pages[1..] {
                if p.line_start <= start
                    && p.line_end >= end
                    && (p.byte_end - p.byte_start) < (best.byte_end - best.byte_start)
                {
                    best = p;
                }
            }
            (best.byte_start, best.line_start, best.byte_end)
        };
        let bytes = seg
            .fm
            .extract_range(doc.fm_start + base_byte, doc.fm_start + end_byte);
        let text = String::from_utf8_lossy(&bytes);
        let mut out = String::new();
        for (i, line) in text.lines().enumerate() {
            let ln = base_line + i as u32;
            if ln > end {
                break;
            }
            if ln >= start {
                out.push_str(&format!("{ln:>5} | {line}\n"));
            }
        }
        Ok(out)
    }

    /// Exact byte-slice peek around a document offset directly from the compressed FM-Index.
    pub fn peek(&self, doc_path: &str, byte_offset: u32, radius: u32) -> Result<String> {
        let (seg, doc) = self
            .find_live_doc(doc_path)
            .ok_or_else(|| PageVmError::NotFound(format!("document not found: {doc_path}")))?;
        let rel_start = byte_offset.saturating_sub(radius).min(doc.byte_len);
        let rel_end = byte_offset.saturating_add(radius).min(doc.byte_len);
        let bytes = seg
            .fm
            .extract_range(doc.fm_start + rel_start, doc.fm_start + rel_end);
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Compute exact `(line, col)` and a crisp readable snippet for a hit at `(seg, doc, rel_offset)`.
    fn build_hit_location(
        seg: &Segment,
        doc: &DocEntry,
        rel_offset: u32,
        match_len: u32,
        ctx_bytes: u32,
    ) -> HitLocation {
        Self::build_hit_location_inner(seg, doc, rel_offset, match_len, ctx_bytes, true)
    }

    fn build_hit_location_inner(
        seg: &Segment,
        doc: &DocEntry,
        rel_offset: u32,
        match_len: u32,
        ctx_bytes: u32,
        need_col: bool,
    ) -> HitLocation {
        let page = doc.deepest_page_at(rel_offset);
        // Pick the closest preceding anchor (enclosing page start or sparse 16-line anchor)
        // and the immediately following sparse anchor (if any) for bidirectional line counting,
        // halving average and worst-case BWT extraction bytes with zero `.pvm` format change.
        let (prev_byte, prev_line, next_anchor) = if !doc.line_anchors.is_empty() {
            let next_idx = doc.line_anchors.partition_point(|&off| off <= rel_offset);
            let idx = next_idx.saturating_sub(1);
            let ab = doc.line_anchors[idx];
            let al = (idx as u32) * LINE_ANCHOR_STRIDE + 1;
            let (pb, pl) = if ab >= page.byte_start {
                (ab, al)
            } else {
                (page.byte_start, page.line_start)
            };
            let next = if next_idx < doc.line_anchors.len() {
                let nb = doc.line_anchors[next_idx];
                let nl = (next_idx as u32) * LINE_ANCHOR_STRIDE + 1;
                (nb > rel_offset).then_some((nb, nl))
            } else {
                None
            };
            (pb, pl, next)
        } else {
            (page.byte_start, page.line_start, None)
        };

        let s_start = rel_offset.saturating_sub(ctx_bytes);
        let s_end = (rel_offset + match_len + ctx_bytes).min(doc.byte_len);

        // Guard against gigantic minified single-line files (>8 KiB between 16-line anchors).
        const MAX_LINE_SCAN_BYTES: u32 = 8192;
        let scan_start = if rel_offset.saturating_sub(prev_byte) <= MAX_LINE_SCAN_BYTES {
            prev_byte
        } else {
            rel_offset.saturating_sub(MAX_LINE_SCAN_BYTES)
        };

        let ext_lo_fwd = scan_start.min(s_start);
        let ext_hi_fwd = rel_offset.max(s_end);
        let cost_fwd = ext_hi_fwd.saturating_sub(ext_lo_fwd);

        let use_backward = next_anchor.and_then(|(nb, nl)| {
            if nb.saturating_sub(rel_offset) <= MAX_LINE_SCAN_BYTES {
                let ext_lo_bwd = s_start;
                let ext_hi_bwd = nb.max(s_end).min(doc.byte_len);
                let cost_bwd = ext_hi_bwd.saturating_sub(ext_lo_bwd);
                (cost_bwd < cost_fwd && ext_hi_bwd >= nb)
                    .then_some((nb, nl, ext_lo_bwd, ext_hi_bwd))
            } else {
                None
            }
        });

        let (line, col, ext_start, buf) = if let Some((nb, nl, ext_lo, ext_hi)) = use_backward {
            let buf = seg
                .fm
                .extract_range(doc.fm_start + ext_lo, doc.fm_start + ext_hi);
            let rel_in_buf = (rel_offset - ext_lo).min(buf.len() as u32) as usize;
            let nb_in_buf = (nb - ext_lo).min(buf.len() as u32) as usize;
            let nl_after = buf[rel_in_buf..nb_in_buf]
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            let line = nl.saturating_sub(nl_after);
            let col = if !need_col {
                1
            } else if let Some(pos) = buf[..rel_in_buf].iter().rposition(|&b| b == b'\n') {
                (rel_in_buf - pos) as u32
            } else if ext_lo == 0 {
                rel_offset + 1
            } else if ext_lo <= prev_byte {
                rel_offset - prev_byte + 1
            } else {
                let extra = seg
                    .fm
                    .extract_range(doc.fm_start + scan_start, doc.fm_start + ext_lo);
                match extra.iter().rposition(|&b| b == b'\n') {
                    Some(pos) => (extra.len() - pos) as u32 + rel_in_buf as u32,
                    None => rel_offset - prev_byte + 1,
                }
            };
            (line, col, ext_lo, buf)
        } else {
            let buf = seg
                .fm
                .extract_range(doc.fm_start + ext_lo_fwd, doc.fm_start + ext_hi_fwd);
            let p_lo = (scan_start - ext_lo_fwd) as usize;
            let p_hi = (rel_offset - ext_lo_fwd) as usize;
            let prefix = &buf[p_lo..p_hi.min(buf.len())];
            let nl_count = prefix.iter().filter(|&&b| b == b'\n').count() as u32;
            let line = prev_line + nl_count;
            let col = if !need_col {
                1
            } else {
                match prefix.iter().rposition(|&b| b == b'\n') {
                    Some(pos) => (prefix.len() - pos) as u32,
                    None => rel_offset - prev_byte + 1,
                }
            };
            (line, col, ext_lo_fwd, buf)
        };

        let snippet = if ctx_bytes == 0 && match_len == 0 {
            String::new()
        } else {
            let sn_lo = (s_start - ext_start) as usize;
            let sn_hi = (s_end - ext_start).min(buf.len() as u32) as usize;
            trim_to_valid_utf8_snippet(&buf[sn_lo..sn_hi])
        };

        HitLocation {
            doc_path: doc.path.clone(),
            page_addr: page.addr.clone(),
            page_title: page.title.clone(),
            page_kind: page.kind.as_str().to_string(),
            byte_offset: rel_offset,
            line,
            col,
            snippet,
        }
    }

    /// Single-pass segment-level FM-Index backward search returning `(raw_count, offsets_up_to_fetch)`.
    #[inline]
    fn seg_search(
        seg: &Segment,
        pat: &[u8],
        case_insensitive: bool,
        fetch: usize,
    ) -> (u32, Vec<u32>) {
        if case_insensitive {
            seg.fm.locate_case_insensitive(pat, fetch)
        } else {
            let (lo, hi) = seg.fm.backward_search(pat);
            let cnt = hi - lo;
            let take = (cnt as usize).min(fetch);
            let mut out = Vec::with_capacity(take);
            for row in lo..lo + (take as u32) {
                out.push(seg.fm.locate_row(row));
            }
            out.sort_unstable();
            (cnt, out)
        }
    }

    /// Evenly stride-sampled segment-level FM-Index backward search used by `search_pages`
    /// so ultra-common tokens yield diverse document coverage at tightly bounded latency.
    #[inline]
    fn seg_search_strided(
        seg: &Segment,
        pat: &[u8],
        case_insensitive: bool,
        fetch: usize,
    ) -> (u32, Vec<u32>) {
        if case_insensitive {
            seg.fm.locate_case_insensitive_strided(pat, fetch)
        } else {
            seg.fm.locate_strided(pat, fetch)
        }
    }

    #[inline]
    fn segment_has_tombstones(&self, seg_id: u64) -> bool {
        !self.tombstone_set.is_empty() && self.tombstone_set.iter().any(|&(sid, _)| sid == seg_id)
    }

    #[inline]
    fn live_page_count(&self) -> usize {
        let mut total: usize = self.segments.iter().map(|s| s.summary().total_pages).sum();
        if !self.tombstone_set.is_empty() {
            for &(sid, did) in &self.tombstone_set {
                if let Some(seg) = self.segments.iter().find(|s| s.segment_id() == sid) {
                    if let Some(d) = seg.doc(did as usize) {
                        total = total.saturating_sub(d.pages.len());
                    }
                }
            }
        }
        total
    }

    /// Exact `O(|pattern|)` occurrence count across live documents.
    pub fn count(&self, pattern: &str, case_insensitive: bool) -> u32 {
        let pat = pattern.as_bytes();
        if pat.is_empty() {
            return 0;
        }
        let mut total = 0u32;
        for seg in &self.segments {
            let sid = seg.segment_id();
            let has_tomb = self.segment_has_tombstones(sid);
            if !has_tomb {
                let (cnt, _) = Self::seg_search(seg, pat, case_insensitive, 0);
                total = total.saturating_add(cnt);
            } else {
                let (_, offsets) = Self::seg_search(seg, pat, case_insensitive, usize::MAX);
                for off in offsets {
                    if let Some((di, _)) = seg.resolve_offset(off) {
                        if self.is_live(sid, di as u32) {
                            total += 1;
                        }
                    }
                }
            }
        }
        total
    }

    /// Fast pure FM-Index backward search returning `(total_raw_matches, up_to_limit_(seg_id, offset))`
    /// without extracting line numbers or UTF-8 context snippets.
    pub fn locate_raw_offsets(&self, pattern: &str, limit: usize) -> (u32, Vec<(u64, u32)>) {
        let pat = pattern.as_bytes();
        if pat.is_empty() || limit == 0 {
            return (0, Vec::new());
        }
        let mut total = 0u32;
        let mut out = Vec::new();
        for seg in &self.segments {
            let sid = seg.segment_id();
            let remaining = limit.saturating_sub(out.len());
            let (cnt, offsets) = Self::seg_search(seg, pat, false, remaining);
            total = total.saturating_add(cnt);
            for off in offsets {
                out.push((sid, off));
            }
        }
        (total, out)
    }

    /// Losslessly reconstruct every live document straight from the compressed `.pvm` BWT
    /// into `out_dir` with optional SHA-256 verification and strict path-traversal guards.
    pub fn export_all(
        &self,
        out_dir: impl AsRef<Path>,
        verify_sha256: bool,
    ) -> Result<ExportReport> {
        let t0 = Instant::now();
        let root = out_dir.as_ref();
        fs::create_dir_all(root)?;

        let mut docs_exported = 0usize;
        let mut bytes_written = 0u64;
        let mut sha256_verified = 0usize;
        let mut sha256_mismatches = 0usize;

        for seg in &self.segments {
            seg.preload_all_docs();
            let sid = seg.segment_id();
            for doc in seg.iter_docs() {
                if !self.is_live(sid, doc.doc_id) {
                    continue;
                }
                let rel = Path::new(&doc.path);
                if rel.is_absolute()
                    || rel
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(PageVmError::Format(format!(
                        "refusing to export unsafe document path: {}",
                        doc.path
                    )));
                }
                let dest = root.join(rel);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                let raw = seg
                    .fm
                    .extract_range(doc.fm_start, doc.fm_start + doc.byte_len);
                if verify_sha256 {
                    if sha256_hex(&raw) == doc.sha256 {
                        sha256_verified += 1;
                    } else {
                        sha256_mismatches += 1;
                    }
                }
                fs::write(&dest, &raw)?;
                docs_exported += 1;
                bytes_written += raw.len() as u64;
            }
        }

        Ok(ExportReport {
            out_dir: root.display().to_string(),
            docs_exported,
            bytes_written,
            sha256_verified,
            sha256_mismatches,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        })
    }

    /// Locate up to `limit` exact (or ASCII case-insensitive) occurrences with line/page metadata.
    /// Executes a single backward search per segment instead of separate count + locate passes.
    pub fn locate(
        &self,
        pattern: &str,
        case_insensitive: bool,
        limit: usize,
        ctx_bytes: u32,
    ) -> (u32, Vec<HitLocation>) {
        self.locate_filtered(pattern, case_insensitive, limit, ctx_bytes, None)
    }

    /// Same as [`Self::locate`], optionally scoped to documents whose relative path contains `path_filter`.
    pub fn locate_filtered(
        &self,
        pattern: &str,
        case_insensitive: bool,
        limit: usize,
        ctx_bytes: u32,
        path_filter: Option<&str>,
    ) -> (u32, Vec<HitLocation>) {
        let pat = pattern.as_bytes();
        let pf = path_filter.map(str::trim).filter(|s| !s.is_empty());
        if pat.is_empty() || limit == 0 {
            return (0, Vec::new());
        }
        let mut total = 0u32;
        let mut out = Vec::new();
        for seg in &self.segments {
            let sid = seg.segment_id();
            let has_tomb = self.segment_has_tombstones(sid);
            let remaining = limit.saturating_sub(out.len());
            if !has_tomb && pf.is_none() {
                let (cnt, offsets) = Self::seg_search(seg, pat, case_insensitive, remaining);
                total = total.saturating_add(cnt);
                for off in offsets {
                    if let Some((di, rel)) = seg.resolve_offset(off) {
                        if let Some(doc) = seg.doc(di) {
                            out.push(Self::build_hit_location(
                                seg,
                                doc,
                                rel,
                                pat.len() as u32,
                                ctx_bytes,
                            ));
                        }
                    }
                }
            } else {
                let (_, offsets) = Self::seg_search(seg, pat, case_insensitive, usize::MAX);
                for off in offsets {
                    if let Some((di, rel)) = seg.resolve_offset(off) {
                        if !self.is_live(sid, di as u32) {
                            continue;
                        }
                        if let Some(doc) = seg.doc(di) {
                            if let Some(f) = pf {
                                if !doc.path.contains(f) {
                                    continue;
                                }
                            }
                            total += 1;
                            if out.len() < limit {
                                out.push(Self::build_hit_location(
                                    seg,
                                    doc,
                                    rel,
                                    pat.len() as u32,
                                    ctx_bytes,
                                ));
                            }
                        }
                    }
                }
            }
        }
        (total, out)
    }

    /// Zero-vector, zero-chunk structural page ranking powered by FM-Index backward search.
    /// Supports quoted exact phrases, code identifiers, English words, and CJK substrings/bigrams.
    pub fn search_pages(
        &self,
        query: &str,
        case_insensitive: bool,
        limit: usize,
    ) -> Vec<PageSearchHit> {
        self.search_pages_filtered(query, case_insensitive, limit, None)
    }

    /// Same as [`Self::search_pages`], optionally scoped to documents whose relative path contains `path_filter`.
    pub fn search_pages_filtered(
        &self,
        query: &str,
        case_insensitive: bool,
        limit: usize,
        path_filter: Option<&str>,
    ) -> Vec<PageSearchHit> {
        let terms = extract_query_terms(query);
        let pf = path_filter.map(str::trim).filter(|s| !s.is_empty());
        if terms.is_empty() || limit == 0 {
            return Vec::new();
        }

        let live_doc_count = self.manifest.docs.len().max(1) as f64;
        let num_pages = self.live_page_count().max(1) as f64;

        struct Acc {
            seg_idx: usize,
            doc_idx: usize,
            page_id: u32,
            score: f64,
            matched_terms: HashSet<String>,
            total_hits: u32,
            first_rel_offset: u32,
            first_match_len: u32,
            sample_offsets: Vec<u32>,
        }
        let mut scores: HashMap<(u64, u32, u32), Acc> = HashMap::new();

        // Evaluate primary query terms (weight >= 0.7) first; only expand split sub-tokens
        // (snake_case / CamelCase parts, weight < 0.7) when any primary term missed or fewer
        // than `limit * 2` distinct pages were found. This eliminates noisy generic sub-token
        // scans (`Get`, `Service`, `Model`) on exact compound identifier queries without losing recall.
        let primary_terms: Vec<&(String, bool, f64)> =
            terms.iter().filter(|(_, _, w)| *w >= 0.7).collect();
        let sub_terms: Vec<&(String, bool, f64)> =
            terms.iter().filter(|(_, _, w)| *w < 0.7).collect();
        let primary_count = primary_terms.len();
        let seg_count = self.segments.len();

        let score_term = |term: &str,
                          is_phrase: bool,
                          weight: f64,
                          per_term_cap: usize,
                          scores: &mut HashMap<(u64, u32, u32), Acc>|
         -> bool {
            let pat = term.as_bytes();
            let term_lower = if case_insensitive {
                term.to_ascii_lowercase()
            } else {
                String::new()
            };

            type PageKey = (u64, u32, u32);
            type PageTf = (usize, usize, u32, Vec<u32>);
            let mut per_page_tf: HashMap<PageKey, PageTf> = HashMap::new();
            let mut raw_cnt = 0u32;
            let mut collected = 0usize;

            for (seg_idx, seg) in self.segments.iter().enumerate() {
                let remaining_quota = per_term_cap.saturating_sub(collected);
                let remaining_segs = seg_count - seg_idx;
                let take = if seg_count <= 1 || remaining_quota == 0 {
                    remaining_quota
                } else {
                    remaining_quota.div_ceil(remaining_segs)
                };
                let (seg_cnt, offsets) = Self::seg_search_strided(seg, pat, case_insensitive, take);
                raw_cnt = raw_cnt.saturating_add(seg_cnt);
                let sid = seg.segment_id();
                for off in offsets {
                    if let Some((doc_idx, rel)) = seg.resolve_offset(off) {
                        if !self.is_live(sid, doc_idx as u32) {
                            continue;
                        }
                        let Some(doc) = seg.doc(doc_idx) else {
                            continue;
                        };
                        if let Some(f) = pf {
                            if !doc.path.contains(f) {
                                continue;
                            }
                        }
                        let page = doc.deepest_page_at(rel);
                        let key = (sid, doc.doc_id, page.local_id);
                        let e = per_page_tf
                            .entry(key)
                            .or_insert_with(|| (seg_idx, doc_idx, page.local_id, Vec::new()));
                        e.3.push(rel);
                        collected += 1;
                        if collected >= per_term_cap {
                            break;
                        }
                    }
                }
            }
            if raw_cnt == 0 || per_page_tf.is_empty() {
                return false;
            }
            // Inverse corpus frequency (BM25-inspired).
            let idf = ((num_pages + 1.0) / (raw_cnt as f64 + 1.0)).ln().max(0.25)
                + (live_doc_count.ln().max(1.0) * 0.15);
            let phrase_boost = if is_phrase { 2.4 } else { 1.0 };
            let len_boost = (term.chars().count() as f64).sqrt().clamp(1.0, 2.8);
            let term_base = idf * phrase_boost * len_boost * weight;

            for (key, (seg_idx, doc_idx, page_id, rels)) in per_page_tf {
                let Some(doc) = self.segments[seg_idx].doc(doc_idx) else {
                    continue;
                };
                let page = &doc.pages[page_id as usize];
                let tf = rels.len() as f64;
                // BM25 TF saturation normalized softly by page token length.
                let k1 = 1.4;
                let b = 0.45;
                let norm = 1.0 - b + b * ((page.est_tokens as f64) / 400.0).clamp(0.25, 4.0);
                let tf_score = (tf * (k1 + 1.0)) / (tf + k1 * norm);

                let title_hit = if case_insensitive {
                    contains_ascii_icase(&page.title, &term_lower)
                        || contains_ascii_icase(&doc.path, &term_lower)
                } else {
                    page.title.contains(term) || doc.path.contains(term)
                };
                let title_bonus = if title_hit { 1.65 } else { 1.0 };
                let delta = term_base * tf_score * title_bonus;

                let acc = scores.entry(key).or_insert_with(|| Acc {
                    seg_idx,
                    doc_idx,
                    page_id,
                    score: 0.0,
                    matched_terms: HashSet::new(),
                    total_hits: 0,
                    first_rel_offset: rels[0],
                    first_match_len: pat.len() as u32,
                    sample_offsets: Vec::new(),
                });
                acc.score += delta;
                acc.matched_terms.insert(term.to_string());
                acc.total_hits += rels.len() as u32;
                for &r in rels.iter().take(3) {
                    if acc.sample_offsets.len() < 6 {
                        acc.sample_offsets.push(r);
                    }
                }
            }
            true
        };

        let primary_cap = if pf.is_some() {
            (limit * 40).clamp(160, 640)
        } else if primary_count <= 1 {
            (limit * 6).clamp(28, 96)
        } else {
            (limit * 14).clamp(56, 160)
        };
        let mut any_primary_missed = false;
        let mut evaluated_terms = 0usize;
        for (term, is_phrase, weight) in &primary_terms {
            evaluated_terms += 1;
            if !score_term(term, *is_phrase, *weight, primary_cap, &mut scores) {
                any_primary_missed = true;
            }
        }

        if !sub_terms.is_empty() && (any_primary_missed || scores.len() < limit.saturating_mul(2)) {
            let sub_cap = if pf.is_some() {
                (limit * 24).clamp(96, 320)
            } else {
                (limit * 6).clamp(24, 48)
            };
            for (term, is_phrase, weight) in &sub_terms {
                evaluated_terms += 1;
                score_term(term, *is_phrase, *weight, sub_cap, &mut scores);
            }
        }

        // Also include direct document path / filename hits (zero heap allocation per doc!)
        // so queries like `rate_limiter` surface the file even if absent from file body.
        let path_needles: Vec<(&String, String, f64)> = terms
            .iter()
            .filter(|(t, _, _)| t.len() >= 3)
            .map(|(t, _, w)| {
                let n = if case_insensitive {
                    t.to_ascii_lowercase()
                } else {
                    t.clone()
                };
                (t, n, *w)
            })
            .collect();
        if !path_needles.is_empty() {
            // Scan already-resident `manifest.docs` keys so lazy `PVM1` v5 Page Table blocks are
            // NEVER inflated for documents whose path didn't match any query term.
            let seg_idx_by_id: HashMap<u64, usize> = self
                .segments
                .iter()
                .enumerate()
                .map(|(i, s)| (s.segment_id(), i))
                .collect();
            for (doc_path, mref) in &self.manifest.docs {
                if let Some(f) = pf {
                    if !doc_path.contains(f) {
                        continue;
                    }
                }
                let mut hit_any = false;
                for (_, needle, _) in &path_needles {
                    let matched = if case_insensitive {
                        contains_ascii_icase(doc_path, needle)
                    } else {
                        doc_path.contains(needle.as_str())
                    };
                    if matched {
                        hit_any = true;
                        break;
                    }
                }
                if !hit_any {
                    continue;
                }
                let Some(&seg_idx) = seg_idx_by_id.get(&mref.segment_id) else {
                    continue;
                };
                let key = (mref.segment_id, mref.doc_id, 0u32);
                let acc = scores.entry(key).or_insert_with(|| Acc {
                    seg_idx,
                    doc_idx: mref.doc_id as usize,
                    page_id: 0,
                    score: 0.0,
                    matched_terms: HashSet::new(),
                    total_hits: 0,
                    first_rel_offset: 0,
                    first_match_len: 0,
                    sample_offsets: Vec::new(),
                });
                for (term, needle, w) in &path_needles {
                    let matched = if case_insensitive {
                        contains_ascii_icase(doc_path, needle)
                    } else {
                        doc_path.contains(needle.as_str())
                    };
                    if matched && acc.matched_terms.insert((*term).clone()) {
                        acc.score += 2.2 * w;
                    }
                }
            }
        }

        // Parent-section multi-term aggregation: when sibling child pages together cover
        // strictly more query terms than any single child, promote their parent section
        // (capped at 4096 est. tokens so huge document roots don't crowd out focused sections).
        if terms.len() >= 2 {
            type ParentKey = (u64, u32, u32);
            struct ParentAgg {
                seg_idx: usize,
                doc_idx: usize,
                parent_id: u32,
                sum_score: f64,
                total_hits: u32,
                max_child_terms: usize,
                union_terms: HashSet<String>,
                first_rel_offset: u32,
                first_match_len: u32,
            }
            let mut parent_aggs: HashMap<ParentKey, ParentAgg> = HashMap::new();
            for acc in scores.values() {
                let seg = &self.segments[acc.seg_idx];
                let Some(doc) = seg.doc(acc.doc_idx) else {
                    continue;
                };
                let page = &doc.pages[acc.page_id as usize];
                let Some(pid) = page.parent else {
                    continue;
                };
                let parent_page = &doc.pages[pid as usize];
                if parent_page.est_tokens > 4096 {
                    continue;
                }
                let pkey = (seg.segment_id(), doc.doc_id, pid);
                let pa = parent_aggs.entry(pkey).or_insert_with(|| ParentAgg {
                    seg_idx: acc.seg_idx,
                    doc_idx: acc.doc_idx,
                    parent_id: pid,
                    sum_score: 0.0,
                    total_hits: 0,
                    max_child_terms: 0,
                    union_terms: HashSet::new(),
                    first_rel_offset: acc.first_rel_offset,
                    first_match_len: acc.first_match_len,
                });
                pa.sum_score += acc.score;
                pa.total_hits += acc.total_hits;
                pa.max_child_terms = pa.max_child_terms.max(acc.matched_terms.len());
                for t in &acc.matched_terms {
                    pa.union_terms.insert(t.clone());
                }
                if acc.first_rel_offset < pa.first_rel_offset {
                    pa.first_rel_offset = acc.first_rel_offset;
                    pa.first_match_len = acc.first_match_len;
                }
            }
            for (pkey, pa) in parent_aggs {
                if pa.union_terms.len() > pa.max_child_terms {
                    let rolled_score = pa.sum_score * 0.72;
                    let entry = scores.entry(pkey).or_insert_with(|| Acc {
                        seg_idx: pa.seg_idx,
                        doc_idx: pa.doc_idx,
                        page_id: pa.parent_id,
                        score: 0.0,
                        matched_terms: HashSet::new(),
                        total_hits: 0,
                        first_rel_offset: pa.first_rel_offset,
                        first_match_len: pa.first_match_len,
                        sample_offsets: Vec::new(),
                    });
                    if rolled_score > entry.score {
                        entry.score = rolled_score;
                    }
                    entry.total_hits = entry.total_hits.max(pa.total_hits);
                    for t in pa.union_terms {
                        entry.matched_terms.insert(t);
                    }
                }
            }
        }

        let total_query_terms = evaluated_terms.max(1) as f64;

        let mut ranked: Vec<Acc> = scores.into_values().collect();
        for acc in &mut ranked {
            // Coverage bonus: hitting ALL distinct query terms inside ONE intact logical page is huge!
            let coverage = (acc.matched_terms.len() as f64) / total_query_terms;
            acc.score *= 1.0 + coverage * 1.8;

            // Proximity bonus when multiple distinct terms land close together inside the page.
            if acc.matched_terms.len() >= 2 && acc.sample_offsets.len() >= 2 {
                acc.sample_offsets.sort_unstable();
                let mut min_gap = u32::MAX;
                for w in acc.sample_offsets.windows(2) {
                    let g = w[1].saturating_sub(w[0]);
                    if g > 0 && g < min_gap {
                        min_gap = g;
                    }
                }
                if min_gap < 200 {
                    acc.score *= 1.35;
                } else if min_gap < 600 {
                    acc.score *= 1.15;
                }
            }
        }

        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.total_hits.cmp(&a.total_hits))
        });
        ranked.truncate(limit);

        ranked
            .into_iter()
            .filter_map(|acc| {
                let seg = &self.segments[acc.seg_idx];
                let doc = seg.doc(acc.doc_idx)?;
                let page = &doc.pages[acc.page_id as usize];
                let loc = Self::build_hit_location_inner(
                    seg,
                    doc,
                    acc.first_rel_offset,
                    acc.first_match_len,
                    64,
                    false,
                );
                let sample_lines = vec![loc.line];
                let mut matched_terms: Vec<String> = acc.matched_terms.into_iter().collect();
                matched_terms.sort();
                let summary = self.sleep_state.page_summaries.get(&page.addr).cloned();
                Some(PageSearchHit {
                    page_addr: page.addr.clone(),
                    doc_path: doc.path.clone(),
                    title: page.title.clone(),
                    kind: page.kind.as_str().to_string(),
                    depth: page.depth,
                    line_start: page.line_start,
                    line_end: page.line_end,
                    est_tokens: page.est_tokens,
                    score: (acc.score * 100.0).round() / 100.0,
                    matched_terms,
                    total_hits: acc.total_hits,
                    sample_lines,
                    snippet: loc.snippet,
                    summary,
                })
            })
            .collect()
    }

    /// Regex search accelerated by extracting a literal anchor substring for FM-Index pre-filtering.
    pub fn regex_search(
        &self,
        pattern: &str,
        limit: usize,
        ctx_bytes: u32,
    ) -> Result<Vec<HitLocation>> {
        let re = Regex::new(pattern)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let anchor = extract_regex_literal_anchor(pattern);
        let mut candidate_docs: Option<HashSet<(u64, u32)>> = None;

        if let Some(ref lit) = anchor {
            if lit.len() >= 3 && !pattern.starts_with("(?i)") {
                let mut set = HashSet::new();
                for seg in &self.segments {
                    let sid = seg.segment_id();
                    let cnt = seg.fm.count(lit.as_bytes());
                    if cnt > 0 && cnt <= 20_000 {
                        for off in seg.fm.locate(lit.as_bytes(), cnt as usize) {
                            if let Some((di, _)) = seg.resolve_offset(off) {
                                if self.is_live(sid, di as u32) {
                                    set.insert((sid, di as u32));
                                }
                            }
                        }
                    } else if cnt > 20_000 {
                        // Too common; skip narrowing
                        set.clear();
                        candidate_docs = None;
                        break;
                    }
                }
                if !set.is_empty() || self.count(lit, false) == 0 {
                    candidate_docs = Some(set);
                }
            }
        }

        let mut results = Vec::new();
        for seg in &self.segments {
            let sid = seg.segment_id();
            if candidate_docs.is_none() {
                seg.preload_all_docs();
            }
            for di in 0..seg.doc_count() {
                let did = di as u32;
                if !self.is_live(sid, did) {
                    continue;
                }
                if let Some(ref cset) = candidate_docs {
                    if !cset.contains(&(sid, did)) {
                        continue;
                    }
                }
                let Some(doc) = seg.doc(di) else {
                    continue;
                };
                let raw = seg
                    .fm
                    .extract_range(doc.fm_start, doc.fm_start + doc.byte_len);
                let text = String::from_utf8_lossy(&raw);
                for m in re.find_iter(&text) {
                    let rel = m.start() as u32;
                    let mlen = (m.end() - m.start()) as u32;
                    results.push(Self::build_hit_location(seg, doc, rel, mlen, ctx_bytes));
                    if results.len() >= limit {
                        return Ok(results);
                    }
                }
            }
        }
        Ok(results)
    }

    /// Cryptographically verify whether a verbatim quote exists inside the indexed corpus.
    pub fn verify_quote(&self, quote: &str, doc_filter: Option<&str>) -> QuoteVerification {
        let trimmed = quote.trim();
        if trimmed.is_empty() {
            return QuoteVerification {
                verified: false,
                exact_match_count: 0,
                locations: Vec::new(),
            };
        }
        let (total, mut locs) = self.locate(trimmed, false, 16, 40);
        if let Some(df) = doc_filter {
            let norm = normalize_rel_path(Path::new(df));
            if total > 16 {
                // Global locate was capped at 16 suffix-array rows; scan matching live doc(s)
                // directly so high-frequency quotes (e.g. shared imports/headers) never suffer
                // false-negative `UNVERIFIED` results.
                let needle = trimmed.as_bytes();
                let mut exact_count = 0u32;
                let mut filtered = Vec::new();
                for path in self.manifest.docs.keys() {
                    if path != &norm && !path.ends_with(&norm) {
                        continue;
                    }
                    if let Some((seg, doc)) = self.find_live_doc(path) {
                        let bytes = seg
                            .fm
                            .extract_range(doc.fm_start, doc.fm_start + doc.byte_len);
                        let mut pos = 0usize;
                        while pos + needle.len() <= bytes.len() {
                            if let Some(rel) =
                                bytes[pos..].windows(needle.len()).position(|w| w == needle)
                            {
                                let hit_off = pos + rel;
                                exact_count = exact_count.saturating_add(1);
                                if filtered.len() < 16 {
                                    filtered.push(Self::build_hit_location(
                                        seg,
                                        doc,
                                        hit_off as u32,
                                        needle.len() as u32,
                                        40,
                                    ));
                                }
                                pos = hit_off + 1;
                            } else {
                                break;
                            }
                        }
                    }
                }
                return QuoteVerification {
                    verified: exact_count > 0,
                    exact_match_count: exact_count,
                    locations: filtered,
                };
            }
            locs.retain(|l| l.doc_path == norm || l.doc_path.ends_with(&norm));
        }
        let count = if doc_filter.is_some() {
            locs.len() as u32
        } else {
            total
        };
        QuoteVerification {
            verified: !locs.is_empty(),
            exact_match_count: count,
            locations: locs,
        }
    }

    /// Infini-gram style continuation frequencies after `pattern`.
    pub fn next_continuations(
        &self,
        pattern: &str,
        span_bytes: usize,
        top_k: usize,
    ) -> (u32, Vec<(String, u32)>) {
        let mut total = 0u32;
        let mut merged: HashMap<String, u32> = HashMap::new();
        for seg in &self.segments {
            let (cnt, items) =
                seg.fm
                    .next_continuations(pattern.as_bytes(), span_bytes, top_k * 2, 256);
            total = total.saturating_add(cnt);
            for (k, v) in items {
                *merged.entry(k).or_insert(0) += v;
            }
        }
        let mut ranked: Vec<(String, u32)> = merged.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(top_k);
        (total, ranked)
    }

    /// Outgoing references and incoming backlinks for a given document.
    pub fn links(&self, doc_path: &str) -> Result<LinkSummary> {
        let norm = normalize_rel_path(Path::new(doc_path));
        let (_, target_doc) = self
            .find_live_doc(&norm)
            .ok_or_else(|| PageVmError::NotFound(format!("document not found: {norm}")))?;
        let outgoing = target_doc.refs.clone();

        let stem = Path::new(&norm)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&norm)
            .to_ascii_lowercase();
        let fname = Path::new(&norm)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&norm)
            .to_ascii_lowercase();

        // Declared symbol names inside `target_doc` for resolving AST `call` backlinks.
        let mut defined_symbols: HashSet<String> = HashSet::new();
        for p in &target_doc.pages {
            if matches!(
                p.kind,
                PageKind::Function
                    | PageKind::Struct
                    | PageKind::Class
                    | PageKind::Trait
                    | PageKind::Enum
                    | PageKind::Interface
            ) {
                if let Some(sym) = p.title.split_whitespace().last() {
                    let clean = sym
                        .split('<')
                        .next()
                        .unwrap_or(sym)
                        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .to_ascii_lowercase();
                    if clean.len() >= 3
                        && !matches!(
                            clean.as_str(),
                            "new"
                                | "run"
                                | "get"
                                | "set"
                                | "main"
                                | "init"
                                | "open"
                                | "close"
                                | "read"
                                | "write"
                                | "test"
                                | "build"
                                | "default"
                        )
                    {
                        defined_symbols.insert(clean);
                    }
                }
            }
        }

        let mut incoming = Vec::new();
        for d in self.live_docs() {
            if d.path == norm {
                continue;
            }
            for r in &d.refs {
                let t = r
                    .target
                    .split('#')
                    .next()
                    .unwrap_or(&r.target)
                    .to_ascii_lowercase();
                let is_call_match = if r.kind == "call" && !defined_symbols.is_empty() {
                    let callee = t
                        .rsplit("::")
                        .next()
                        .unwrap_or(&t)
                        .rsplit('.')
                        .next()
                        .unwrap_or(&t);
                    defined_symbols.contains(callee)
                } else {
                    false
                };
                if is_call_match
                    || t == norm.to_ascii_lowercase()
                    || t.ends_with(&format!("/{fname}"))
                    || t == fname
                    || t == stem
                    || t.ends_with(&format!("::{stem}"))
                {
                    incoming.push(r.clone());
                }
            }
        }
        Ok(LinkSummary {
            doc_path: norm,
            outgoing,
            incoming,
        })
    }

    /// Resolved exact repeated blocks discovered directly via BWT/LCP (zero embeddings).
    pub fn duplicates(&self, limit: usize) -> Vec<ResolvedDuplicate> {
        let mut out = Vec::new();
        for seg in &self.segments {
            let sid = seg.segment_id();
            for rb in seg.repeated_blocks() {
                let mut occs = Vec::new();
                for &off in &rb.offsets {
                    if let Some((di, rel)) = seg.resolve_offset(off) {
                        if !self.is_live(sid, di as u32) {
                            continue;
                        }
                        let Some(d) = seg.doc(di) else {
                            continue;
                        };
                        let loc = Self::build_hit_location(seg, d, rel, 1, 0);
                        occs.push((d.path.clone(), loc.page_addr, loc.line));
                    }
                }
                if occs.len() >= 2 {
                    out.push(ResolvedDuplicate {
                        length: rb.length,
                        count: occs.len() as u32,
                        preview: rb.preview.clone(),
                        occurrences: occs,
                    });
                }
            }
        }
        out.sort_by(|a, b| {
            let sa = (a.length as u64) * (a.count.saturating_sub(1) as u64);
            let sb = (b.length as u64) * (b.count.saturating_sub(1) as u64);
            sb.cmp(&sa)
        });
        out.truncate(limit);
        out
    }

    pub fn stats(&self) -> StoreStats {
        // Compute in O(segments + tombstones) using PMV2 header counters so `pagevm --mmap stat`
        // and `doctor` stay zero-decompression on tombstone-free `PVM1` v5 stores!
        let mut live_raw_bytes = 0u64;
        let mut total_pages = 0usize;
        let mut total_lines = 0u64;
        let mut total_est_tokens = 0u64;

        let mut total_pvm_bytes = 0u64;
        let mut fm_index_bytes = 0u64;
        let mut wavelet_bytes = 0u64;
        let mut sampled_sa_bytes = 0u64;
        let mut sampled_isa_bytes = 0u64;
        let mut page_table_compressed_bytes = 0u64;
        let mut repeated_blocks = 0usize;

        for seg in &self.segments {
            let sum = seg.summary();
            live_raw_bytes += sum.raw_bytes;
            total_pages += sum.total_pages;
            total_lines += sum.total_lines;
            total_est_tokens += sum.total_est_tokens;
            repeated_blocks += sum.repeated_blocks_count;

            total_pvm_bytes += seg.file_bytes;
            fm_index_bytes += seg.fm_serialized_bytes;
            page_table_compressed_bytes += seg.meta_compressed_bytes;
            let bd = seg.fm.size_breakdown();
            wavelet_bytes += bd.wavelet_bytes as u64;
            sampled_sa_bytes += bd.sampled_sa_bytes as u64;
            sampled_isa_bytes += bd.sampled_isa_bytes as u64;
        }
        if !self.tombstone_set.is_empty() {
            for &(sid, did) in &self.tombstone_set {
                if let Some(seg) = self.segments.iter().find(|s| s.segment_id() == sid) {
                    if let Some(d) = seg.doc(did as usize) {
                        live_raw_bytes = live_raw_bytes.saturating_sub(d.byte_len as u64);
                        total_pages = total_pages.saturating_sub(d.pages.len());
                        total_lines = total_lines.saturating_sub(d.line_count as u64);
                        total_est_tokens = total_est_tokens.saturating_sub(d.est_tokens as u64);
                    }
                }
            }
        }

        let compression_ratio = if live_raw_bytes > 0 {
            (total_pvm_bytes as f64) / (live_raw_bytes as f64)
        } else {
            0.0
        };
        let fm_only_ratio = if live_raw_bytes > 0 {
            (fm_index_bytes as f64) / (live_raw_bytes as f64)
        } else {
            0.0
        };

        StoreStats {
            store_path: self.root_dir.display().to_string(),
            segment_count: self.segments.len(),
            live_docs: self.manifest.docs.len(),
            tombstoned_docs: self.tombstone_set.len(),
            total_pages,
            total_lines,
            total_est_tokens,
            live_raw_bytes,
            total_pvm_bytes,
            fm_index_bytes,
            wavelet_bytes,
            sampled_sa_bytes,
            sampled_isa_bytes,
            page_table_compressed_bytes,
            compression_ratio,
            fm_only_ratio,
            sa_rate: self.manifest.sa_rate,
            isa_rate: self.manifest.isa_rate,
            repeated_blocks,
            cached_summaries: self.sleep_state.page_summaries.len(),
        }
    }
}

fn trim_to_valid_utf8_snippet(bytes: &[u8]) -> String {
    // Advance past leading UTF-8 continuation bytes (10xxxxxx).
    let mut start = 0usize;
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    let s = String::from_utf8_lossy(&bytes[start..]);
    // Trim partial trailing replacement char if cut mid-codepoint.
    let cleaned = s.trim_end_matches('\u{FFFD}').replace('\r', "");
    cleaned
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ↵ ")
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "that"
            | "this"
            | "with"
            | "from"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
            | "not"
            | "but"
            | "what"
            | "how"
            | "why"
            | "when"
            | "where"
            | "who"
            | "which"
            | "does"
            | "did"
            | "can"
            | "could"
            | "should"
            | "would"
            | "will"
            | "about"
            | "into"
            | "over"
            | "your"
            | "our"
            | "their"
            | "they"
            | "them"
            | "then"
            | "than"
            | "also"
            | "been"
            | "being"
            | "its"
            | "you"
            | "all"
            | "any"
            | "some"
    )
}

/// Extract `(term, is_exact_phrase, weight)` tuples supporting English, code identifiers,
/// quoted exact phrases, and CJK full spans + overlapping bigrams (no tokenizer model required!).
pub fn extract_query_terms(query: &str) -> Vec<(String, bool, f64)> {
    let mut out: Vec<(String, bool, f64)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut remainder = String::new();
    let mut chars = query.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut phrase = String::new();
            for pc in chars.by_ref() {
                if pc == '"' {
                    break;
                }
                phrase.push(pc);
            }
            let p = phrase.trim().to_string();
            if p.len() >= 2 && seen.insert(p.to_ascii_lowercase()) {
                out.push((p, true, 1.5));
            }
        } else {
            remainder.push(ch);
        }
    }

    // Split ASCII identifiers/words and contiguous CJK runs.
    let mut ascii_buf = String::new();
    let mut cjk_buf = String::new();

    let flush_ascii =
        |buf: &mut String, out: &mut Vec<(String, bool, f64)>, seen: &mut HashSet<String>| {
            let tok = buf
                .trim_matches(|c: char| c == '.' || c == '-' || c == ':')
                .to_string();
            buf.clear();
            if tok.len() < 2 {
                return;
            }
            let lower = tok.to_ascii_lowercase();
            if is_stopword(&lower) {
                return;
            }
            let has_code_punct = tok.contains('_') || tok.contains("::") || tok.contains('-');
            let weight = if has_code_punct { 1.4 } else { 1.0 };
            if seen.insert(lower) {
                out.push((tok.clone(), has_code_punct, weight));
            }
            // Also emit sub-tokens for snake_case / path::segments and CamelCase identifiers.
            if has_code_punct {
                for part in tok.split(['_', ':', '-', '.']) {
                    if part.len() >= 3 {
                        let pl = part.to_ascii_lowercase();
                        if !is_stopword(&pl) && seen.insert(pl) {
                            out.push((part.to_string(), false, 0.55));
                        }
                    }
                }
            } else {
                for part in split_camel_case(&tok) {
                    if part.len() >= 3 {
                        let pl = part.to_ascii_lowercase();
                        if !is_stopword(&pl) && seen.insert(pl) {
                            out.push((part, false, 0.55));
                        }
                    }
                }
                // Conservative English inflection stem fallback (weight 0.45 -> sub_terms only,
                // so exact hits pay zero overhead while `loading`/`retries`/`truncation` still match).
                if let Some(stem) = english_stem_fallback(&tok) {
                    let sl = stem.to_ascii_lowercase();
                    if sl.len() >= 4 && !is_stopword(&sl) && seen.insert(sl) {
                        out.push((stem, false, 0.45));
                    }
                }
            }
        };

    let flush_cjk =
        |buf: &mut String, out: &mut Vec<(String, bool, f64)>, seen: &mut HashSet<String>| {
            let raw_run: Vec<char> = buf.chars().collect();
            buf.clear();
            if raw_run.is_empty() {
                return;
            }
            // Split natural-language Chinese clauses on grammatical particles so
            // `"虚拟内存页表是怎么懒加载的"` yields `"虚拟内存页表"` + `"懒加载"`
            // instead of cross-particle noise bigrams (`"表是"`, `"加载的"`).
            let mut clauses: Vec<Vec<char>> = Vec::new();
            let mut cur: Vec<char> = Vec::new();
            for &c in &raw_run {
                if is_cjk_particle(c) {
                    if !cur.is_empty() {
                        clauses.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(c);
                }
            }
            if !cur.is_empty() {
                clauses.push(cur);
            }
            if clauses.is_empty() {
                clauses.push(raw_run);
            }
            for run in clauses {
                if run.len() == 1 {
                    let s: String = run.iter().collect();
                    if !is_cjk_particle(run[0]) && seen.insert(s.clone()) {
                        out.push((s, false, 0.7));
                    }
                    continue;
                }
                if run.len() <= 8 {
                    let full: String = run.iter().collect();
                    if !is_cjk_stop_bigram(&full) && seen.insert(full.clone()) {
                        out.push((full, run.len() >= 3, 1.4));
                    }
                }
                for w in run.windows(2) {
                    let bg: String = w.iter().collect();
                    if is_cjk_stop_bigram(&bg) {
                        continue;
                    }
                    if seen.insert(bg.clone()) {
                        out.push((bg, false, 0.85));
                    }
                }
            }
        };

    for ch in remainder.chars() {
        if is_cjk(ch) {
            if !ascii_buf.is_empty() {
                flush_ascii(&mut ascii_buf, &mut out, &mut seen);
            }
            cjk_buf.push(ch);
        } else if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':') {
            if !cjk_buf.is_empty() {
                flush_cjk(&mut cjk_buf, &mut out, &mut seen);
            }
            ascii_buf.push(ch);
        } else {
            if !ascii_buf.is_empty() {
                flush_ascii(&mut ascii_buf, &mut out, &mut seen);
            }
            if !cjk_buf.is_empty() {
                flush_cjk(&mut cjk_buf, &mut out, &mut seen);
            }
        }
    }
    flush_ascii(&mut ascii_buf, &mut out, &mut seen);
    flush_cjk(&mut cjk_buf, &mut out, &mut seen);

    // Fallback: if all tokens were filtered as stopwords, keep original trimmed query.
    if out.is_empty() {
        let q = query.trim();
        if !q.is_empty() {
            out.push((q.to_string(), false, 1.0));
        }
    }
    out.truncate(24);
    out
}

/// Zero-allocation ASCII case-insensitive substring test (`needle_lower` must be pre-lowercased).
#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let limit = h.len() - n.len();
    for i in 0..=limit {
        if h[i].to_ascii_lowercase() == first
            && h[i + 1..i + n.len()]
                .iter()
                .zip(&n[1..])
                .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
        {
            return true;
        }
    }
    false
}

/// Conservative, zero-dependency English inflection stemmer used only as a low-weight
/// sub-token fallback when exact primary terms miss or return sparse matches.
fn english_stem_fallback(tok: &str) -> Option<String> {
    if !tok.is_ascii() || tok.len() < 5 {
        return None;
    }
    let lower = tok.to_ascii_lowercase();
    if let Some(base) = lower.strip_suffix("ation") {
        if base.len() >= 4 {
            return Some(base.to_string());
        }
    }
    if let Some(base) = lower.strip_suffix("tion") {
        if base.len() >= 4 {
            return Some(base.to_string());
        }
    }
    if let Some(base) = lower.strip_suffix("ies") {
        if base.len() >= 3 {
            return Some(format!("{base}y"));
        }
    }
    if let Some(base) = lower.strip_suffix("ing") {
        if base.len() >= 4 {
            let b = base.as_bytes();
            if b.len() >= 5 && b[b.len() - 1] == b[b.len() - 2] {
                return Some(base[..base.len() - 1].to_string());
            }
            return Some(base.to_string());
        }
    }
    if let Some(base) = lower.strip_suffix("ied") {
        if base.len() >= 3 {
            return Some(format!("{base}y"));
        }
    }
    if let Some(base) = lower.strip_suffix("ed") {
        if base.len() >= 4 {
            let b = base.as_bytes();
            if b.len() >= 5 && b[b.len() - 1] == b[b.len() - 2] {
                return Some(base[..base.len() - 1].to_string());
            }
            return Some(base.to_string());
        }
    }
    if let Some(base) = lower.strip_suffix("es") {
        if base.len() >= 4
            && (base.ends_with('s')
                || base.ends_with('x')
                || base.ends_with('z')
                || base.ends_with("ch")
                || base.ends_with("sh"))
        {
            return Some(base.to_string());
        }
    }
    if let Some(base) = lower.strip_suffix('s') {
        if base.len() >= 4 && !base.ends_with('s') && !base.ends_with('u') {
            return Some(base.to_string());
        }
    }
    None
}

#[inline]
fn is_cjk_particle(c: char) -> bool {
    matches!(
        c,
        '的' | '了'
            | '着'
            | '过'
            | '吗'
            | '呢'
            | '吧'
            | '啊'
            | '呀'
            | '是'
            | '在'
            | '把'
            | '被'
            | '给'
            | '让'
            | '从'
            | '到'
            | '对'
            | '和'
            | '与'
            | '及'
            | '或'
            | '都'
            | '也'
            | '就'
    )
}

#[inline]
fn is_cjk_stop_bigram(bg: &str) -> bool {
    matches!(
        bg,
        "什么"
            | "怎么"
            | "怎样"
            | "如何"
            | "为什"
            | "可以"
            | "是否"
            | "一下"
            | "哪些"
            | "哪里"
            | "以及"
            | "关于"
            | "为什么"
            | "怎么样"
    )
}

/// Split `CamelCase` / `PascalCase` / `HTTPServer` identifiers into component words.
fn split_camel_case(tok: &str) -> Vec<String> {
    let bytes = tok.as_bytes();
    if bytes.len() < 4
        || !bytes.iter().any(|b| b.is_ascii_lowercase())
        || !bytes.iter().any(|b| b.is_ascii_uppercase())
    {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    for i in 1..bytes.len() {
        let prev = bytes[i - 1];
        let cur = bytes[i];
        let next_lower = bytes.get(i + 1).is_some_and(|b| b.is_ascii_lowercase());
        let boundary = (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
            || (prev.is_ascii_uppercase() && cur.is_ascii_uppercase() && next_lower)
            || (prev.is_ascii_alphabetic() && cur.is_ascii_digit());
        if boundary {
            if i > start {
                parts.push(tok[start..i].to_string());
            }
            start = i;
        }
    }
    if start < bytes.len() {
        parts.push(tok[start..].to_string());
    }
    if parts.len() <= 1 {
        Vec::new()
    } else {
        parts
    }
}

/// Extract longest safe top-level literal substring from a regex for FM-Index pre-filtering.
fn extract_regex_literal_anchor(pattern: &str) -> Option<String> {
    if pattern.contains('|') {
        return None;
    }
    let mut best = String::new();
    let mut cur = String::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;

    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            if i + 1 < chars.len() {
                let nxt = chars[i + 1];
                if matches!(nxt, '.' | '_' | '-' | '/' | ':' | '(' | ')' | '[' | ']') {
                    if bracket_depth == 0 && paren_depth == 0 {
                        cur.push(nxt);
                    }
                } else {
                    if cur.len() > best.len() {
                        best = cur.clone();
                    }
                    cur.clear();
                }
                i += 2;
                continue;
            }
            break;
        }
        if c == '[' {
            bracket_depth += 1;
            if cur.len() > best.len() {
                best = cur.clone();
            }
            cur.clear();
            i += 1;
            continue;
        }
        if c == ']' {
            bracket_depth = bracket_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if bracket_depth > 0 {
            i += 1;
            continue;
        }
        if c == '(' {
            paren_depth += 1;
            if cur.len() > best.len() {
                best = cur.clone();
            }
            cur.clear();
            i += 1;
            continue;
        }
        if c == ')' {
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if paren_depth > 0 {
            i += 1;
            continue;
        }
        if matches!(c, '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}') {
            if matches!(c, '*' | '?' | '{') {
                // Preceding char is optional!
                cur.pop();
            }
            if cur.len() > best.len() {
                best = cur.clone();
            }
            cur.clear();
            i += 1;
            continue;
        }
        cur.push(c);
        i += 1;
    }
    if cur.len() > best.len() {
        best = cur;
    }
    if best.len() >= 3 {
        Some(best)
    } else {
        None
    }
}
