use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use crc32fast::Hasher as Crc32;
use flate2::read::{DeflateDecoder, GzDecoder};
use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::error::{PageVmError, Result};
use crate::index::mmap::{align_up_8, AlignedBuf};
use crate::index::{FmIndex, MmapRegion, RepeatedBlock};

pub const PVM_MAGIC: &[u8; 4] = b"PVM1";
/// Inner header magic for `PVM1` v5 chunked demand-paged Page Table sections.
pub const PMV2_MAGIC: &[u8; 4] = b"PMV2";
const PMV2_HEADER_LEN: usize = 76; // 44 (PVM1 hdr) + 76 = 120 (8-byte aligned!)
/// Documents grouped per independently deflate-compressed Page Table block in `PVM1` v5.
pub const META_BLOCK_DOCS: usize = 64;
/// Current `.pvm` binary format version (v5: 8-byte-aligned FM-Index + chunked demand-paged Page Table).
pub const PVM_VERSION: u32 = 5;
/// Legacy `.pvm` v4 format version (aligned FM-Index, monolithic gzip Page Table — read transparently).
pub const PVM_VERSION_V4: u32 = 4;
/// Legacy `.pvm` v3 format version (unaligned FM-Index, monolithic gzip Page Table — read transparently).
pub const PVM_VERSION_V3: u32 = 3;
/// Header flag bit indicating the FM-Index starts on an 8-byte boundary with aligned sub-tables.
pub const PVM_FLAG_ALIGNED_FM: u32 = 1;
/// Header flag bit indicating the Page Table (`meta_blob`) uses the `PMV2` demand-paged block directory.
pub const PVM_FLAG_PAGED_META: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    Document,
    Frontmatter,
    Preamble,
    Section,
    ParagraphGroup,
    Function,
    Struct,
    Class,
    Impl,
    Trait,
    Enum,
    Interface,
    Module,
    ConfigSection,
    HtmlSection,
    LogGroup,
}

impl PageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Frontmatter => "frontmatter",
            Self::Preamble => "preamble",
            Self::Section => "section",
            Self::ParagraphGroup => "paragraph_group",
            Self::Function => "function",
            Self::Struct => "struct",
            Self::Class => "class",
            Self::Impl => "impl",
            Self::Trait => "trait",
            Self::Enum => "enum",
            Self::Interface => "interface",
            Self::Module => "module",
            Self::ConfigSection => "config_section",
            Self::HtmlSection => "html_section",
            Self::LogGroup => "log_group",
        }
    }

    fn to_u8(&self) -> u8 {
        match self {
            Self::Document => 0,
            Self::Frontmatter => 1,
            Self::Preamble => 2,
            Self::Section => 3,
            Self::ParagraphGroup => 4,
            Self::Function => 5,
            Self::Struct => 6,
            Self::Class => 7,
            Self::Impl => 8,
            Self::Trait => 9,
            Self::Enum => 10,
            Self::Interface => 11,
            Self::Module => 12,
            Self::ConfigSection => 13,
            Self::HtmlSection => 14,
            Self::LogGroup => 15,
        }
    }

    fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Document),
            1 => Ok(Self::Frontmatter),
            2 => Ok(Self::Preamble),
            3 => Ok(Self::Section),
            4 => Ok(Self::ParagraphGroup),
            5 => Ok(Self::Function),
            6 => Ok(Self::Struct),
            7 => Ok(Self::Class),
            8 => Ok(Self::Impl),
            9 => Ok(Self::Trait),
            10 => Ok(Self::Enum),
            11 => Ok(Self::Interface),
            12 => Ok(Self::Module),
            13 => Ok(Self::ConfigSection),
            14 => Ok(Self::HtmlSection),
            15 => Ok(Self::LogGroup),
            _ => Err(PageVmError::Format(format!("invalid PageKind tag: {v}"))),
        }
    }
}

/// Optional structured metadata extracted from document frontmatter (YAML/TOML) or headers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

impl DocMetadata {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.version.is_none()
            && self.date.is_none()
            && self.author.is_none()
            && self.status.is_none()
            && self.supersedes.is_none()
            && self.tags.is_empty()
            && self.extra.is_empty()
    }
}

/// Cross-document reference (Markdown link, wiki link, code import/use).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossRef {
    pub source_doc: String,
    pub source_line: u32,
    pub target: String,
    pub kind: String, // "link" | "wikilink" | "import" | "supersedes"
}

/// Single logical page inside a document's native structural hierarchy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageEntry {
    /// Local page index within the document (`0` is always the Document root page).
    pub local_id: u32,
    /// Stable virtual address `"{doc_path}#p{local_id}"`.
    pub addr: String,
    pub kind: PageKind,
    pub title: String,
    pub depth: u8,
    pub parent: Option<u32>,
    pub children: Vec<u32>,
    /// Byte offsets relative to the start of the owning document (`[byte_start, byte_end)`).
    pub byte_start: u32,
    pub byte_end: u32,
    /// 1-indexed inclusive line numbers inside the document.
    pub line_start: u32,
    pub line_end: u32,
    /// Estimated LLM token count (ASCII + CJK aware).
    pub est_tokens: u32,
    /// Compact first-line structural preview (without duplicating full page text).
    pub head_hint: String,
}

pub const LINE_ANCHOR_STRIDE: u32 = 16;

/// Document entry inside a `.pvm` segment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocEntry {
    pub doc_id: u32,
    pub path: String,
    pub language: String,
    pub sha256: String,
    /// Global byte start coordinate inside this segment's FM-Index.
    pub fm_start: u32,
    pub byte_len: u32,
    pub line_count: u32,
    pub est_tokens: u32,
    pub mtime_unix: u64,
    pub metadata: DocMetadata,
    pub pages: Vec<PageEntry>,
    pub refs: Vec<CrossRef>,
    /// Byte offset of every `LINE_ANCHOR_STRIDE`-th line (1, 17, 33, ...) for O(1)-bounded line lookup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub line_anchors: Vec<u32>,
}

impl DocEntry {
    /// Return the deepest structural page enclosing document-relative byte offset `rel_offset`.
    pub fn deepest_page_at(&self, rel_offset: u32) -> &PageEntry {
        let mut best = &self.pages[0];
        for p in &self.pages[1..] {
            if rel_offset >= p.byte_start
                && rel_offset < p.byte_end.max(p.byte_start + 1)
                && (p.depth > best.depth
                    || (p.depth == best.depth
                        && (p.byte_end - p.byte_start) < (best.byte_end - best.byte_start)))
            {
                best = p;
            }
        }
        best
    }
}

/// Metadata stored inside a single `.pvm` segment alongside its compressed FM-Index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub segment_id: u64,
    pub created_unix: u64,
    pub raw_bytes: u64,
    pub docs: Vec<DocEntry>,
    pub repeated_blocks: Vec<RepeatedBlock>,
}

/// Summary counters available in O(1) without decompressing any lazy Page Table block.
#[derive(Debug, Clone, Copy, Default)]
pub struct SegmentMetaSummary {
    pub segment_id: u64,
    pub created_unix: u64,
    pub raw_bytes: u64,
    pub num_docs: usize,
    pub total_pages: usize,
    pub total_lines: u64,
    pub total_est_tokens: u64,
    pub repeated_blocks_count: usize,
}

#[derive(Debug)]
enum MetaStorage {
    Eager(SegmentMeta),
    Lazy(Box<LazySegmentMeta>),
}

#[derive(Debug)]
struct LazySegmentMeta {
    region: Arc<MmapRegion>,
    meta_start: usize,
    summary: SegmentMetaSummary,
    block_size: usize,
    /// Packed little-endian `(fm_start as u64) | ((byte_len as u64) << 32)` per document (8-byte aligned zero-copy).
    doc_spans: AlignedBuf<u64>,
    /// Packed little-endian `(rel_offset as u64) | ((byte_len as u64) << 32)` per deflate block (relative to `meta_start`).
    block_table: AlignedBuf<u64>,
    blocks: Vec<OnceLock<Vec<DocEntry>>>,
    dupes_offset: usize,
    dupes_len: usize,
    repeated_blocks: OnceLock<Vec<RepeatedBlock>>,
}

impl LazySegmentMeta {
    fn from_mmap(region: &Arc<MmapRegion>, meta_start: usize, meta_end: usize) -> Result<Self> {
        let bytes = region.as_bytes();
        let meta_len = meta_end.saturating_sub(meta_start);
        if meta_len < PMV2_HEADER_LEN {
            return Err(PageVmError::Format(
                "truncated PMV2 Page Table header".into(),
            ));
        }
        let m = &bytes[meta_start..meta_end];
        if &m[0..4] != PMV2_MAGIC {
            return Err(PageVmError::Format("invalid PMV2 Page Table magic".into()));
        }
        let segment_id = u64::from_le_bytes(m[4..12].try_into().unwrap());
        let created_unix = u64::from_le_bytes(m[12..20].try_into().unwrap());
        let raw_bytes = u64::from_le_bytes(m[20..28].try_into().unwrap());
        let num_docs = u32::from_le_bytes(m[28..32].try_into().unwrap()) as usize;
        let total_pages = u32::from_le_bytes(m[32..36].try_into().unwrap()) as usize;
        let total_lines = u64::from_le_bytes(m[36..44].try_into().unwrap());
        let total_est_tokens = u64::from_le_bytes(m[44..52].try_into().unwrap());
        let repeated_blocks_count = u32::from_le_bytes(m[52..56].try_into().unwrap()) as usize;
        let block_size = u32::from_le_bytes(m[56..60].try_into().unwrap()) as usize;
        let num_blocks = u32::from_le_bytes(m[60..64].try_into().unwrap()) as usize;
        let dupes_offset = u32::from_le_bytes(m[64..68].try_into().unwrap()) as usize;
        let dupes_len = u32::from_le_bytes(m[68..72].try_into().unwrap()) as usize;

        if num_docs > 0 && block_size == 0 {
            return Err(PageVmError::Format("invalid PMV2 block_size=0".into()));
        }
        let expected_blocks = if num_docs == 0 {
            0
        } else {
            num_docs.div_ceil(block_size)
        };
        if num_blocks != expected_blocks {
            return Err(PageVmError::Format(format!(
                "corrupt PMV2 block count ({num_blocks} vs expected {expected_blocks})"
            )));
        }

        let spans_off = PMV2_HEADER_LEN;
        let spans_bytes = num_docs
            .checked_mul(8)
            .ok_or_else(|| PageVmError::Format("PMV2 doc_spans overflow".into()))?;
        let table_off = spans_off
            .checked_add(spans_bytes)
            .ok_or_else(|| PageVmError::Format("PMV2 table offset overflow".into()))?;
        let table_bytes = num_blocks
            .checked_mul(8)
            .ok_or_else(|| PageVmError::Format("PMV2 block_table overflow".into()))?;
        let data_start = table_off
            .checked_add(table_bytes)
            .ok_or_else(|| PageVmError::Format("PMV2 data offset overflow".into()))?;
        if data_start > meta_len {
            return Err(PageVmError::Format(
                "truncated PMV2 directory tables".into(),
            ));
        }

        let doc_spans = load_u64_table(region, meta_start + spans_off, num_docs)?;
        let block_table = load_u64_table(region, meta_start + table_off, num_blocks)?;

        let mut prev_start = 0u32;
        for (i, &packed) in doc_spans.as_slice().iter().enumerate() {
            let fm_start = packed as u32;
            if i > 0 && fm_start < prev_start {
                return Err(PageVmError::Format(
                    "non-monotonic doc fm_start in PMV2 directory".into(),
                ));
            }
            prev_start = fm_start;
        }
        for &packed in block_table.as_slice() {
            let off = packed as u32 as usize;
            let len = (packed >> 32) as u32 as usize;
            let end = off
                .checked_add(len)
                .ok_or_else(|| PageVmError::Format("PMV2 block offset overflow".into()))?;
            if off < data_start || end > meta_len {
                return Err(PageVmError::Format("PMV2 block out of bounds".into()));
            }
        }
        let dupes_end = dupes_offset
            .checked_add(dupes_len)
            .ok_or_else(|| PageVmError::Format("PMV2 dupes offset overflow".into()))?;
        if dupes_len > 0 && (dupes_offset < data_start || dupes_end > meta_len) {
            return Err(PageVmError::Format("PMV2 dupes slice out of bounds".into()));
        }

        let mut blocks = Vec::with_capacity(num_blocks);
        for _ in 0..num_blocks {
            blocks.push(OnceLock::new());
        }

        Ok(Self {
            region: Arc::clone(region),
            meta_start,
            summary: SegmentMetaSummary {
                segment_id,
                created_unix,
                raw_bytes,
                num_docs,
                total_pages,
                total_lines,
                total_est_tokens,
                repeated_blocks_count,
            },
            block_size: block_size.max(1),
            doc_spans,
            block_table,
            blocks,
            dupes_offset,
            dupes_len,
            repeated_blocks: OnceLock::new(),
        })
    }

    #[inline]
    fn resolve_offset(&self, pos: u32) -> Option<(usize, u32)> {
        let spans = self.doc_spans.as_slice();
        if spans.is_empty() {
            return None;
        }
        let idx = spans.partition_point(|&p| (p as u32) <= pos);
        if idx == 0 {
            return None;
        }
        let packed = spans[idx - 1];
        let fm_start = packed as u32;
        let byte_len = (packed >> 32) as u32;
        let rel = pos - fm_start;
        if rel < byte_len || (byte_len == 0 && rel == 0) {
            Some((idx - 1, rel))
        } else {
            None
        }
    }

    fn decode_block(&self, bidx: usize) -> Vec<DocEntry> {
        let packed = self.block_table.as_slice()[bidx];
        let off = self.meta_start + (packed as u32 as usize);
        let len = (packed >> 32) as u32 as usize;
        let compressed = &self.region.as_bytes()[off..off + len];
        let mut dec = DeflateDecoder::new(compressed);
        let mut raw = Vec::with_capacity(len.saturating_mul(3));
        if dec.read_to_end(&mut raw).is_err() {
            return Vec::new();
        }
        decode_doc_block_bin(&raw).unwrap_or_default()
    }

    #[inline]
    fn doc(&self, idx: usize) -> Option<&DocEntry> {
        if idx >= self.summary.num_docs {
            return None;
        }
        let bidx = idx / self.block_size;
        let slot = idx % self.block_size;
        let block = self.blocks[bidx].get_or_init(|| self.decode_block(bidx));
        block.get(slot)
    }

    fn preload_all_blocks(&self) {
        let pending: Vec<usize> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, cell)| if cell.get().is_none() { Some(i) } else { None })
            .collect();
        if pending.is_empty() {
            return;
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if workers <= 1 || pending.len() < 4 {
            for bidx in pending {
                let _ = self.blocks[bidx].get_or_init(|| self.decode_block(bidx));
            }
            return;
        }
        let chunk_len = pending.len().div_ceil(workers);
        std::thread::scope(|s| {
            for chunk in pending.chunks(chunk_len) {
                s.spawn(move || {
                    for &bidx in chunk {
                        let _ = self.blocks[bidx].get_or_init(|| self.decode_block(bidx));
                    }
                });
            }
        });
    }

    fn repeated_blocks(&self) -> &[RepeatedBlock] {
        self.repeated_blocks.get_or_init(|| {
            if self.dupes_len == 0 {
                return Vec::new();
            }
            let off = self.meta_start + self.dupes_offset;
            let compressed = &self.region.as_bytes()[off..off + self.dupes_len];
            let mut dec = DeflateDecoder::new(compressed);
            let mut raw = Vec::with_capacity(self.dupes_len.saturating_mul(3));
            if dec.read_to_end(&mut raw).is_err() {
                return Vec::new();
            }
            let mut cur = BinCursor::new(&raw);
            decode_dupes_bin(&mut cur).unwrap_or_default()
        })
    }

    fn loaded_blocks(&self) -> (usize, usize) {
        let loaded = self.blocks.iter().filter(|c| c.get().is_some()).count();
        (loaded, self.blocks.len())
    }
}

fn load_u64_table(
    region: &Arc<MmapRegion>,
    offset: usize,
    count: usize,
) -> Result<AlignedBuf<u64>> {
    if count == 0 {
        return Ok(AlignedBuf::empty());
    }
    #[cfg(target_endian = "little")]
    {
        // SAFETY: Any bit pattern is a valid `u64`; alignment & bounds checked in `try_from_mmap`.
        if let Some(mapped) = unsafe { AlignedBuf::<u64>::try_from_mmap(region, offset, count)? } {
            return Ok(mapped);
        }
    }
    let bytes = region.as_bytes();
    let end = offset
        .checked_add(count * 8)
        .ok_or_else(|| PageVmError::Format("u64 table overflow".into()))?;
    if end > bytes.len() {
        return Err(PageVmError::Format("truncated u64 table".into()));
    }
    let mut vec = Vec::with_capacity(count);
    for chunk in bytes[offset..end].chunks_exact(8) {
        vec.push(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    Ok(AlignedBuf::from_vec(vec))
}

fn summarize_meta(meta: &SegmentMeta) -> SegmentMetaSummary {
    let mut total_pages = 0usize;
    let mut total_lines = 0u64;
    let mut total_est_tokens = 0u64;
    for d in &meta.docs {
        total_pages += d.pages.len();
        total_lines += d.line_count as u64;
        total_est_tokens += d.est_tokens as u64;
    }
    SegmentMetaSummary {
        segment_id: meta.segment_id,
        created_unix: meta.created_unix,
        raw_bytes: meta.raw_bytes,
        num_docs: meta.docs.len(),
        total_pages,
        total_lines,
        total_est_tokens,
        repeated_blocks_count: meta.repeated_blocks.len(),
    }
}

/// In-memory loaded (or demand-paged `mmap`) `.pvm` segment.
#[derive(Debug)]
pub struct Segment {
    meta: MetaStorage,
    summary: SegmentMetaSummary,
    pub fm: FmIndex,
    pub file_bytes: u64,
    pub meta_compressed_bytes: u64,
    pub fm_serialized_bytes: u64,
}

impl Segment {
    /// Wrap an already-built `SegmentMeta` and `FmIndex` (eager in-memory storage).
    pub fn from_eager(
        meta: SegmentMeta,
        fm: FmIndex,
        file_bytes: u64,
        meta_compressed_bytes: u64,
        fm_serialized_bytes: u64,
    ) -> Self {
        let summary = summarize_meta(&meta);
        Self {
            meta: MetaStorage::Eager(meta),
            summary,
            fm,
            file_bytes,
            meta_compressed_bytes,
            fm_serialized_bytes,
        }
    }

    #[inline]
    pub fn segment_id(&self) -> u64 {
        self.summary.segment_id
    }

    #[inline]
    pub fn doc_count(&self) -> usize {
        self.summary.num_docs
    }

    #[inline]
    pub fn summary(&self) -> SegmentMetaSummary {
        self.summary
    }

    /// True when this segment's Page Table is backed by `PVM1` v5 demand-paged `mmap` blocks.
    #[inline]
    pub fn is_meta_lazy(&self) -> bool {
        matches!(self.meta, MetaStorage::Lazy(_))
    }

    /// Return `(inflated_blocks, total_blocks)` for lazy `PVM1` v5 Page Tables (`(1, 1)` when eager).
    pub fn loaded_meta_blocks(&self) -> (usize, usize) {
        match &self.meta {
            MetaStorage::Eager(_) => (1, 1),
            MetaStorage::Lazy(lazy) => lazy.loaded_blocks(),
        }
    }

    /// Borrow document `idx` (`0..doc_count()`), lazily inflating only its 64-doc block if needed.
    #[inline]
    pub fn doc(&self, idx: usize) -> Option<&DocEntry> {
        match &self.meta {
            MetaStorage::Eager(m) => m.docs.get(idx),
            MetaStorage::Lazy(lazy) => lazy.doc(idx),
        }
    }

    /// Inflate any remaining uncached lazy Page Table blocks in parallel (`std::thread::scope`).
    pub fn preload_all_docs(&self) {
        if let MetaStorage::Lazy(lazy) = &self.meta {
            lazy.preload_all_blocks();
        }
    }

    /// Iterate over all documents in index order (inflating blocks on demand).
    pub fn iter_docs(&self) -> impl Iterator<Item = &DocEntry> {
        (0..self.summary.num_docs).filter_map(|i| self.doc(i))
    }

    /// Borrow LCP repeated blocks (lazily inflated on first access for `PVM1` v5 `mmap`).
    pub fn repeated_blocks(&self) -> &[RepeatedBlock] {
        match &self.meta {
            MetaStorage::Eager(m) => &m.repeated_blocks,
            MetaStorage::Lazy(lazy) => lazy.repeated_blocks(),
        }
    }

    /// Materialize an owned [`SegmentMeta`] snapshot (used for serialization/tests).
    pub fn materialize_meta(&self) -> SegmentMeta {
        match &self.meta {
            MetaStorage::Eager(m) => m.clone(),
            MetaStorage::Lazy(lazy) => {
                lazy.preload_all_blocks();
                let docs = (0..self.summary.num_docs)
                    .filter_map(|i| lazy.doc(i).cloned())
                    .collect();
                SegmentMeta {
                    segment_id: self.summary.segment_id,
                    created_unix: self.summary.created_unix,
                    raw_bytes: self.summary.raw_bytes,
                    docs,
                    repeated_blocks: lazy.repeated_blocks().to_vec(),
                }
            }
        }
    }

    /// Map a global FM-Index coordinate `pos` to `(doc_index, rel_offset_in_doc)` without
    /// decompressing any Page Table block on `PVM1` v5 `mmap` segments.
    pub fn resolve_offset(&self, pos: u32) -> Option<(usize, u32)> {
        match &self.meta {
            MetaStorage::Eager(m) => {
                let docs = &m.docs;
                if docs.is_empty() {
                    return None;
                }
                let idx = docs.partition_point(|d| d.fm_start <= pos);
                if idx == 0 {
                    return None;
                }
                let d = &docs[idx - 1];
                let rel = pos - d.fm_start;
                if rel < d.byte_len || (d.byte_len == 0 && rel == 0) {
                    Some((idx - 1, rel))
                } else {
                    None
                }
            }
            MetaStorage::Lazy(lazy) => lazy.resolve_offset(pos),
        }
    }

    /// Serialize this segment into the checksummed `.pvm` binary format (v5).
    /// Uses `PMV2` chunked raw-deflate Page Table blocks (`64` docs/block) with an 8-byte-aligned
    /// zero-copy `(fm_start, byte_len)` directory, followed by 0..7 zero pad bytes and an
    /// 8-byte-aligned FM-Index section for instant sub-millisecond `mmap` opening.
    pub fn write_pvm<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
    ) -> Result<(u64, u64, u64)> {
        Self::write_pvm_versioned(meta, fm, out, PVM_VERSION)
    }

    /// Serialize in legacy `PVM1` v4 layout (aligned FM-Index, monolithic gzip Page Table).
    pub fn write_pvm_v4<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
    ) -> Result<(u64, u64, u64)> {
        Self::write_pvm_versioned(meta, fm, out, PVM_VERSION_V4)
    }

    /// Serialize in legacy unaligned `PVM1` v3 layout (retained for backward-compatibility tests).
    pub fn write_pvm_v3<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
    ) -> Result<(u64, u64, u64)> {
        Self::write_pvm_versioned(meta, fm, out, PVM_VERSION_V3)
    }

    fn write_pvm_versioned<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
        version: u32,
    ) -> Result<(u64, u64, u64)> {
        let aligned = version >= PVM_VERSION_V4;
        let paged_meta = version >= PVM_VERSION;

        let meta_blob = if paged_meta {
            encode_meta_v5(meta)?
        } else {
            let mut raw_meta = Vec::with_capacity(meta.docs.len() * 128 + 64);
            encode_meta_bin(meta, &mut raw_meta);
            let mut gz =
                GzEncoder::new(Vec::with_capacity(raw_meta.len() / 2), Compression::new(4));
            gz.write_all(&raw_meta)?;
            gz.finish()?
        };

        let pad_len = if aligned {
            align_up_8(44 + meta_blob.len()) - (44 + meta_blob.len())
        } else {
            0
        };
        let pad_bytes = [0u8; 8];

        let est_fm = if aligned {
            fm.aligned_size_breakdown().total_bytes
        } else {
            fm.size_breakdown().total_bytes
        };
        let mut fm_blob = Vec::with_capacity(est_fm + 32);
        if aligned {
            fm.write_aligned_to(&mut fm_blob)?;
        } else {
            fm.write_to(&mut fm_blob)?;
        }

        let mut flags = 0u32;
        if aligned {
            flags |= PVM_FLAG_ALIGNED_FM;
        }
        if paged_meta {
            flags |= PVM_FLAG_PAGED_META;
        }

        let mut hdr = [0u8; 44];
        hdr[0..4].copy_from_slice(PVM_MAGIC);
        hdr[4..8].copy_from_slice(&version.to_le_bytes());
        hdr[8..12].copy_from_slice(&flags.to_le_bytes());
        hdr[12..20].copy_from_slice(&meta.segment_id.to_le_bytes());
        hdr[20..28].copy_from_slice(&meta.raw_bytes.to_le_bytes());
        hdr[28..36].copy_from_slice(&(meta_blob.len() as u64).to_le_bytes());
        hdr[36..44].copy_from_slice(&(fm_blob.len() as u64).to_le_bytes());

        // Stream header + meta + pad + fm directly without allocating a duplicate combined buffer.
        let mut hasher = Crc32::new();
        hasher.update(&hdr);
        hasher.update(&meta_blob);
        if pad_len > 0 {
            hasher.update(&pad_bytes[..pad_len]);
        }
        hasher.update(&fm_blob);
        let crc = hasher.finalize();

        out.write_all(&hdr)?;
        out.write_all(&meta_blob)?;
        if pad_len > 0 {
            out.write_all(&pad_bytes[..pad_len])?;
        }
        out.write_all(&fm_blob)?;
        out.write_all(&crc.to_le_bytes())?;

        let total = (44 + meta_blob.len() + pad_len + fm_blob.len() + 4) as u64;
        Ok((total, meta_blob.len() as u64, fm_blob.len() as u64))
    }

    fn parse_header_layout(
        buf: &[u8],
        verify_crc: bool,
    ) -> Result<(usize, usize, usize, usize, bool, bool)> {
        if buf.len() < 48 {
            return Err(PageVmError::Format(
                "file too short to be a valid .pvm segment".into(),
            ));
        }
        let body_len = buf.len() - 4;
        if verify_crc {
            let expected_crc = u32::from_le_bytes(buf[body_len..].try_into().unwrap());
            let mut hasher = Crc32::new();
            hasher.update(&buf[..body_len]);
            let actual_crc = hasher.finalize();
            if expected_crc != actual_crc {
                return Err(PageVmError::ChecksumMismatch {
                    expected: expected_crc,
                    actual: actual_crc,
                });
            }
        }
        if &buf[0..4] != PVM_MAGIC {
            return Err(PageVmError::Format(
                "invalid magic bytes (expected PVM1)".into(),
            ));
        }
        let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let flags = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let (aligned, paged_meta) = match version {
            PVM_VERSION_V3 => (false, false),
            PVM_VERSION_V4 => ((flags & PVM_FLAG_ALIGNED_FM) != 0, false),
            PVM_VERSION => (
                (flags & PVM_FLAG_ALIGNED_FM) != 0,
                (flags & PVM_FLAG_PAGED_META) != 0,
            ),
            _ => {
                return Err(PageVmError::Format(format!(
                    "unsupported .pvm version {version} (expected {PVM_VERSION_V3}..={PVM_VERSION}; re-index to upgrade)"
                )));
            }
        };
        let meta_len = u64::from_le_bytes(buf[28..36].try_into().unwrap()) as usize;
        let fm_len = u64::from_le_bytes(buf[36..44].try_into().unwrap()) as usize;
        let meta_start = 44usize;
        let meta_end = meta_start
            .checked_add(meta_len)
            .ok_or_else(|| PageVmError::Format("meta length overflow in .pvm header".into()))?;
        let fm_start = if aligned {
            align_up_8(meta_end)
        } else {
            meta_end
        };
        let fm_end = fm_start
            .checked_add(fm_len)
            .ok_or_else(|| PageVmError::Format("FM length overflow in .pvm header".into()))?;
        if fm_end > body_len {
            return Err(PageVmError::Format("truncated .pvm payload".into()));
        }
        Ok((meta_start, meta_end, fm_start, fm_end, aligned, paged_meta))
    }

    /// Read and CRC-verify a `.pvm` binary segment (supports `PVM1` v3, v4, and v5).
    pub fn read_pvm<R: Read>(mut reader: R) -> Result<Self> {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        let (meta_start, meta_end, fm_start, fm_end, aligned, paged_meta) =
            Self::parse_header_layout(&buf, true)?;
        let meta_len = meta_end - meta_start;
        let fm_len = fm_end - fm_start;

        let meta = if paged_meta {
            decode_meta_v5(&buf[meta_start..meta_end])?
        } else {
            let mut gz = GzDecoder::new(&buf[meta_start..meta_end]);
            let mut raw_meta = Vec::with_capacity(meta_len.saturating_mul(3));
            gz.read_to_end(&mut raw_meta)?;
            decode_meta_bin(&raw_meta)?
        };

        let mut fm_slice = &buf[fm_start..fm_end];
        let fm = if aligned {
            FmIndex::read_aligned_from(&mut fm_slice)?
        } else {
            FmIndex::read_from(&mut fm_slice)?
        };

        Ok(Self::from_eager(
            meta,
            fm,
            buf.len() as u64,
            meta_len as u64,
            fm_len as u64,
        ))
    }

    /// Open a `.pvm` segment via read-only OS `mmap`.
    /// On `PVM1` v5 files, BOTH the `FmIndex` AND the `PMV2` Page Table directory are mapped
    /// zero-copy with **zero decompression at open time** (`64`-doc deflate blocks inflate lazily
    /// on first access into lock-free `OnceLock` slots). Trailing CRC32 is controlled by `verify_crc`.
    /// Legacy `PVM1` v3 and v4 files open seamlessly without re-indexing.
    pub fn open_mmap(path: &Path, verify_crc: bool) -> Result<Self> {
        let region = MmapRegion::open(path)?;
        let bytes = region.as_bytes();
        let (meta_start, meta_end, fm_start, fm_end, aligned, paged_meta) =
            Self::parse_header_layout(bytes, verify_crc)?;
        let meta_len = meta_end - meta_start;
        let fm_len = fm_end - fm_start;

        let fm = FmIndex::from_mmap(&region, fm_start, fm_end, aligned)?;

        if paged_meta {
            let lazy = LazySegmentMeta::from_mmap(&region, meta_start, meta_end)?;
            let summary = lazy.summary;
            Ok(Self {
                meta: MetaStorage::Lazy(Box::new(lazy)),
                summary,
                fm,
                file_bytes: bytes.len() as u64,
                meta_compressed_bytes: meta_len as u64,
                fm_serialized_bytes: fm_len as u64,
            })
        } else {
            let mut gz = GzDecoder::new(&bytes[meta_start..meta_end]);
            let mut raw_meta = Vec::with_capacity(meta_len.saturating_mul(3));
            gz.read_to_end(&mut raw_meta)?;
            let meta = decode_meta_bin(&raw_meta)?;
            Ok(Self::from_eager(
                meta,
                fm,
                bytes.len() as u64,
                meta_len as u64,
                fm_len as u64,
            ))
        }
    }

    /// Map ONLY the `FmIndex` section of a `.pvm` file, skipping Page Table decoding completely.
    pub fn open_mmap_fm_only(path: &Path, verify_crc: bool) -> Result<FmIndex> {
        let region = MmapRegion::open(path)?;
        let bytes = region.as_bytes();
        let (_, _, fm_start, fm_end, aligned, _) = Self::parse_header_layout(bytes, verify_crc)?;
        FmIndex::from_mmap(&region, fm_start, fm_end, aligned)
    }
}

// ---------------------------------------------------------------------------
// Compact binary LEB128 varint + delta codec for SegmentMeta (PVM1 v3)
// ---------------------------------------------------------------------------

#[inline]
fn write_var_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn zigzag_enc(delta: i64) -> u64 {
    ((delta << 1) ^ (delta >> 63)) as u64
}

#[inline]
fn zigzag_dec(v: u64) -> i64 {
    ((v >> 1) as i64) ^ (-((v & 1) as i64))
}

#[inline]
fn write_str(out: &mut Vec<u8>, s: &str) {
    write_var_u64(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn ref_kind_to_u8(k: &str) -> u8 {
    match k {
        "link" => 0,
        "wikilink" => 1,
        "import" => 2,
        "supersedes" => 3,
        _ => 255,
    }
}

fn lang_to_u8(l: &str) -> u8 {
    match l {
        "markdown" => 0,
        "rust" => 1,
        "python" => 2,
        "typescript" => 3,
        "javascript" => 4,
        "go" => 5,
        "java" => 6,
        "c" => 7,
        "cpp" => 8,
        "csharp" => 9,
        "json" => 10,
        "yaml" => 11,
        "toml" => 12,
        "ini" => 13,
        "html" => 14,
        "sql" => 15,
        "shell" => 16,
        "text" => 17,
        _ => 255,
    }
}

fn u8_to_lang(tag: u8) -> Option<&'static str> {
    Some(match tag {
        0 => "markdown",
        1 => "rust",
        2 => "python",
        3 => "typescript",
        4 => "javascript",
        5 => "go",
        6 => "java",
        7 => "c",
        8 => "cpp",
        9 => "csharp",
        10 => "json",
        11 => "yaml",
        12 => "toml",
        13 => "ini",
        14 => "html",
        15 => "sql",
        16 => "shell",
        17 => "text",
        _ => return None,
    })
}

fn encode_hex32(hex: &str) -> Option<[u8; 32]> {
    let b = hex.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in b.chunks_exact(2).enumerate() {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn decode_hex32(raw: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in raw {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

fn encode_doc_bin(d: &DocEntry, prev_fm_end: &mut i64, out: &mut Vec<u8>) {
    write_var_u64(out, d.doc_id as u64);
    write_str(out, &d.path);
    let ltag = lang_to_u8(&d.language);
    out.push(ltag);
    if ltag == 255 {
        write_str(out, &d.language);
    }
    if let Some(raw32) = encode_hex32(&d.sha256) {
        out.push(1);
        out.extend_from_slice(&raw32);
    } else {
        out.push(0);
        write_str(out, &d.sha256);
    }

    let fm_delta = (d.fm_start as i64) - *prev_fm_end;
    write_var_u64(out, zigzag_enc(fm_delta));
    *prev_fm_end = (d.fm_start as i64) + (d.byte_len as i64);

    write_var_u64(out, d.byte_len as u64);
    write_var_u64(out, d.line_count as u64);
    write_var_u64(out, d.est_tokens as u64);
    write_var_u64(out, d.mtime_unix);

    // 1-byte bitmask for optional DocMetadata (costs just 1 byte on plain code files).
    let m = &d.metadata;
    let mut mflags = 0u8;
    if m.title.is_some() {
        mflags |= 1 << 0;
    }
    if m.version.is_some() {
        mflags |= 1 << 1;
    }
    if m.date.is_some() {
        mflags |= 1 << 2;
    }
    if m.author.is_some() {
        mflags |= 1 << 3;
    }
    if m.status.is_some() {
        mflags |= 1 << 4;
    }
    if m.supersedes.is_some() {
        mflags |= 1 << 5;
    }
    if !m.tags.is_empty() {
        mflags |= 1 << 6;
    }
    if !m.extra.is_empty() {
        mflags |= 1 << 7;
    }
    out.push(mflags);
    if let Some(ref s) = m.title {
        write_str(out, s);
    }
    if let Some(ref s) = m.version {
        write_str(out, s);
    }
    if let Some(ref s) = m.date {
        write_str(out, s);
    }
    if let Some(ref s) = m.author {
        write_str(out, s);
    }
    if let Some(ref s) = m.status {
        write_str(out, s);
    }
    if let Some(ref s) = m.supersedes {
        write_str(out, s);
    }
    if !m.tags.is_empty() {
        write_var_u64(out, m.tags.len() as u64);
        for t in &m.tags {
            write_str(out, t);
        }
    }
    if !m.extra.is_empty() {
        write_var_u64(out, m.extra.len() as u64);
        for (k, v) in &m.extra {
            write_str(out, k);
            write_str(out, v);
        }
    }

    // Pages: omit redundant `addr` and `children` (rebuilt deterministically on load).
    write_var_u64(out, d.pages.len() as u64);
    let mut prev_bs = 0i64;
    let mut prev_ls = 0i64;
    for p in &d.pages {
        out.push(p.kind.to_u8());
        out.push(p.depth);
        write_var_u64(out, p.parent.map(|x| x as u64 + 1).unwrap_or(0));
        write_str(out, &p.title);
        write_var_u64(out, zigzag_enc((p.byte_start as i64) - prev_bs));
        prev_bs = p.byte_start as i64;
        write_var_u64(out, p.byte_end.saturating_sub(p.byte_start) as u64);
        write_var_u64(out, zigzag_enc((p.line_start as i64) - prev_ls));
        prev_ls = p.line_start as i64;
        write_var_u64(out, p.line_end.saturating_sub(p.line_start) as u64);
        write_var_u64(out, p.est_tokens as u64);
        write_str(out, &p.head_hint);
    }

    // CrossRefs: omit redundant `source_doc` (always equals `d.path`).
    write_var_u64(out, d.refs.len() as u64);
    for r in &d.refs {
        write_var_u64(out, r.source_line as u64);
        let ktag = ref_kind_to_u8(&r.kind);
        out.push(ktag);
        if ktag == 255 {
            write_str(out, &r.kind);
        }
        write_str(out, &r.target);
    }

    // Delta-varint sparse line anchors (monotonically increasing byte offsets).
    write_var_u64(out, d.line_anchors.len() as u64);
    let mut prev_anc = 0u32;
    for &anc in &d.line_anchors {
        write_var_u64(out, anc.saturating_sub(prev_anc) as u64);
        prev_anc = anc;
    }
}

fn encode_dupes_bin(repeated_blocks: &[RepeatedBlock], out: &mut Vec<u8>) {
    write_var_u64(out, repeated_blocks.len() as u64);
    for rb in repeated_blocks {
        write_var_u64(out, rb.length as u64);
        write_var_u64(out, rb.count as u64);
        write_var_u64(out, rb.offsets.len() as u64);
        let mut prev_off = 0u32;
        for &off in &rb.offsets {
            write_var_u64(out, off.saturating_sub(prev_off) as u64);
            prev_off = off;
        }
        write_str(out, &rb.preview);
    }
}

fn encode_meta_bin(meta: &SegmentMeta, out: &mut Vec<u8>) {
    write_var_u64(out, meta.segment_id);
    write_var_u64(out, meta.created_unix);
    write_var_u64(out, meta.raw_bytes);

    write_var_u64(out, meta.docs.len() as u64);
    let mut prev_fm_end = 0i64;
    for d in &meta.docs {
        encode_doc_bin(d, &mut prev_fm_end, out);
    }

    encode_dupes_bin(&meta.repeated_blocks, out);
}

fn encode_meta_v5(meta: &SegmentMeta) -> Result<Vec<u8>> {
    let summary = summarize_meta(meta);
    let block_size = META_BLOCK_DOCS;
    let num_docs = meta.docs.len();
    let num_blocks = if num_docs == 0 {
        0
    } else {
        num_docs.div_ceil(block_size)
    };

    let mut comp_blocks: Vec<Vec<u8>> = Vec::with_capacity(num_blocks);
    let mut raw_scratch = Vec::with_capacity(block_size * 256);
    for chunk in meta.docs.chunks(block_size) {
        raw_scratch.clear();
        write_var_u64(&mut raw_scratch, chunk.len() as u64);
        let mut prev_fm_end = 0i64;
        for d in chunk {
            encode_doc_bin(d, &mut prev_fm_end, &mut raw_scratch);
        }
        let mut enc = DeflateEncoder::new(
            Vec::with_capacity(raw_scratch.len() / 2),
            Compression::new(4),
        );
        enc.write_all(&raw_scratch)?;
        comp_blocks.push(enc.finish()?);
    }

    let dupes_comp = if meta.repeated_blocks.is_empty() {
        Vec::new()
    } else {
        raw_scratch.clear();
        encode_dupes_bin(&meta.repeated_blocks, &mut raw_scratch);
        let mut enc = DeflateEncoder::new(
            Vec::with_capacity(raw_scratch.len() / 2),
            Compression::new(4),
        );
        enc.write_all(&raw_scratch)?;
        enc.finish()?
    };

    let dir_bytes = PMV2_HEADER_LEN + num_docs * 8 + num_blocks * 8;
    let payload_bytes: usize =
        comp_blocks.iter().map(|b| b.len()).sum::<usize>() + dupes_comp.len();
    let mut out = Vec::with_capacity(dir_bytes + payload_bytes);

    let mut cur_off = dir_bytes;
    let mut block_entries: Vec<u64> = Vec::with_capacity(num_blocks);
    for b in &comp_blocks {
        let off_u32 = u32::try_from(cur_off)
            .map_err(|_| PageVmError::Format("PMV2 block offset exceeds u32".into()))?;
        let len_u32 = u32::try_from(b.len())
            .map_err(|_| PageVmError::Format("PMV2 block length exceeds u32".into()))?;
        block_entries.push((off_u32 as u64) | ((len_u32 as u64) << 32));
        cur_off += b.len();
    }
    let dupes_off_u32 = u32::try_from(cur_off)
        .map_err(|_| PageVmError::Format("PMV2 dupes offset exceeds u32".into()))?;
    let dupes_len_u32 = u32::try_from(dupes_comp.len())
        .map_err(|_| PageVmError::Format("PMV2 dupes length exceeds u32".into()))?;

    let mut hdr = [0u8; PMV2_HEADER_LEN];
    hdr[0..4].copy_from_slice(PMV2_MAGIC);
    hdr[4..12].copy_from_slice(&summary.segment_id.to_le_bytes());
    hdr[12..20].copy_from_slice(&summary.created_unix.to_le_bytes());
    hdr[20..28].copy_from_slice(&summary.raw_bytes.to_le_bytes());
    hdr[28..32].copy_from_slice(&(num_docs as u32).to_le_bytes());
    hdr[32..36].copy_from_slice(&(summary.total_pages as u32).to_le_bytes());
    hdr[36..44].copy_from_slice(&summary.total_lines.to_le_bytes());
    hdr[44..52].copy_from_slice(&summary.total_est_tokens.to_le_bytes());
    hdr[52..56].copy_from_slice(&(summary.repeated_blocks_count as u32).to_le_bytes());
    hdr[56..60].copy_from_slice(&(block_size as u32).to_le_bytes());
    hdr[60..64].copy_from_slice(&(num_blocks as u32).to_le_bytes());
    hdr[64..68].copy_from_slice(&dupes_off_u32.to_le_bytes());
    hdr[68..72].copy_from_slice(&dupes_len_u32.to_le_bytes());
    hdr[72..76].copy_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&hdr);

    for d in &meta.docs {
        let packed = (d.fm_start as u64) | ((d.byte_len as u64) << 32);
        out.extend_from_slice(&packed.to_le_bytes());
    }
    for entry in block_entries {
        out.extend_from_slice(&entry.to_le_bytes());
    }
    for b in comp_blocks {
        out.extend_from_slice(&b);
    }
    out.extend_from_slice(&dupes_comp);
    Ok(out)
}

struct BinCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| PageVmError::Format("unexpected EOF in Page Table".into()))?;
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| PageVmError::Format("length overflow in Page Table".into()))?;
        if end > self.buf.len() {
            return Err(PageVmError::Format("unexpected EOF in Page Table".into()));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    #[inline]
    fn read_var_u64(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            out |= ((b & 0x7F) as u64)
                .checked_shl(shift)
                .ok_or_else(|| PageVmError::Format("varint overflow in Page Table".into()))?;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift >= 64 {
                return Err(PageVmError::Format("varint too long in Page Table".into()));
            }
        }
    }

    #[inline]
    fn read_str(&mut self) -> Result<String> {
        let len = self.read_var_u64()? as usize;
        let raw = self.read_bytes(len)?;
        std::str::from_utf8(raw)
            .map(|s| s.to_string())
            .map_err(|_| PageVmError::Format("invalid UTF-8 string in Page Table".into()))
    }
}

fn decode_doc_bin(cur: &mut BinCursor<'_>, prev_fm_end: &mut i64) -> Result<DocEntry> {
    let doc_id = cur.read_var_u64()? as u32;
    let path = cur.read_str()?;
    let ltag = cur.read_u8()?;
    let language = match u8_to_lang(ltag) {
        Some(s) => s.to_string(),
        None => cur.read_str()?,
    };
    let sha_mode = cur.read_u8()?;
    let sha256 = if sha_mode == 1 {
        decode_hex32(cur.read_bytes(32)?)
    } else {
        cur.read_str()?
    };

    let fm_delta = zigzag_dec(cur.read_var_u64()?);
    let fm_start = (*prev_fm_end + fm_delta) as u32;
    let byte_len = cur.read_var_u64()? as u32;
    *prev_fm_end = (fm_start as i64) + (byte_len as i64);

    let line_count = cur.read_var_u64()? as u32;
    let est_tokens = cur.read_var_u64()? as u32;
    let mtime_unix = cur.read_var_u64()?;

    let mflags = cur.read_u8()?;
    let mut metadata = DocMetadata::default();
    if (mflags & (1 << 0)) != 0 {
        metadata.title = Some(cur.read_str()?);
    }
    if (mflags & (1 << 1)) != 0 {
        metadata.version = Some(cur.read_str()?);
    }
    if (mflags & (1 << 2)) != 0 {
        metadata.date = Some(cur.read_str()?);
    }
    if (mflags & (1 << 3)) != 0 {
        metadata.author = Some(cur.read_str()?);
    }
    if (mflags & (1 << 4)) != 0 {
        metadata.status = Some(cur.read_str()?);
    }
    if (mflags & (1 << 5)) != 0 {
        metadata.supersedes = Some(cur.read_str()?);
    }
    if (mflags & (1 << 6)) != 0 {
        let n = cur.read_var_u64()? as usize;
        let mut tags = Vec::with_capacity(n);
        for _ in 0..n {
            tags.push(cur.read_str()?);
        }
        metadata.tags = tags;
    }
    if (mflags & (1 << 7)) != 0 {
        let n = cur.read_var_u64()? as usize;
        for _ in 0..n {
            let k = cur.read_str()?;
            let v = cur.read_str()?;
            metadata.extra.insert(k, v);
        }
    }

    let num_pages = cur.read_var_u64()? as usize;
    let mut pages = Vec::with_capacity(num_pages);
    let mut prev_bs = 0i64;
    let mut prev_ls = 0i64;
    for i in 0..num_pages {
        let kind = PageKind::from_u8(cur.read_u8()?)?;
        let depth = cur.read_u8()?;
        let parent_enc = cur.read_var_u64()?;
        let parent = if parent_enc == 0 {
            None
        } else {
            Some((parent_enc - 1) as u32)
        };
        let title = cur.read_str()?;
        let byte_start = (prev_bs + zigzag_dec(cur.read_var_u64()?)) as u32;
        prev_bs = byte_start as i64;
        let byte_span = cur.read_var_u64()? as u32;
        let line_start = (prev_ls + zigzag_dec(cur.read_var_u64()?)) as u32;
        prev_ls = line_start as i64;
        let line_span = cur.read_var_u64()? as u32;
        let p_est_tokens = cur.read_var_u64()? as u32;
        let head_hint = cur.read_str()?;

        pages.push(PageEntry {
            local_id: i as u32,
            addr: format!("{path}#p{i}"),
            kind,
            title,
            depth,
            parent,
            children: Vec::new(),
            byte_start,
            byte_end: byte_start.saturating_add(byte_span),
            line_start,
            line_end: line_start.saturating_add(line_span),
            est_tokens: p_est_tokens,
            head_hint,
        });
    }
    for i in 0..pages.len() {
        if let Some(pid) = pages[i].parent {
            if (pid as usize) < pages.len() {
                pages[pid as usize].children.push(i as u32);
            }
        }
    }

    let num_refs = cur.read_var_u64()? as usize;
    let mut refs = Vec::with_capacity(num_refs);
    for _ in 0..num_refs {
        let source_line = cur.read_var_u64()? as u32;
        let ktag = cur.read_u8()?;
        let kind = match ktag {
            0 => "link".to_string(),
            1 => "wikilink".to_string(),
            2 => "import".to_string(),
            3 => "supersedes".to_string(),
            _ => cur.read_str()?,
        };
        let target = cur.read_str()?;
        refs.push(CrossRef {
            source_doc: path.clone(),
            source_line,
            target,
            kind,
        });
    }

    let num_anc = cur.read_var_u64()? as usize;
    let mut line_anchors = Vec::with_capacity(num_anc);
    let mut acc_anc = 0u32;
    for _ in 0..num_anc {
        acc_anc = acc_anc.saturating_add(cur.read_var_u64()? as u32);
        line_anchors.push(acc_anc);
    }

    Ok(DocEntry {
        doc_id,
        path,
        language,
        sha256,
        fm_start,
        byte_len,
        line_count,
        est_tokens,
        mtime_unix,
        metadata,
        pages,
        refs,
        line_anchors,
    })
}

fn decode_doc_block_bin(buf: &[u8]) -> Result<Vec<DocEntry>> {
    let mut cur = BinCursor::new(buf);
    let n = cur.read_var_u64()? as usize;
    let mut docs = Vec::with_capacity(n);
    let mut prev_fm_end = 0i64;
    for _ in 0..n {
        docs.push(decode_doc_bin(&mut cur, &mut prev_fm_end)?);
    }
    Ok(docs)
}

fn decode_dupes_bin(cur: &mut BinCursor<'_>) -> Result<Vec<RepeatedBlock>> {
    let num_dupes = cur.read_var_u64()? as usize;
    let mut repeated_blocks = Vec::with_capacity(num_dupes);
    for _ in 0..num_dupes {
        let length = cur.read_var_u64()? as u32;
        let count = cur.read_var_u64()? as u32;
        let n_off = cur.read_var_u64()? as usize;
        let mut offsets = Vec::with_capacity(n_off);
        let mut acc_off = 0u32;
        for _ in 0..n_off {
            acc_off = acc_off.saturating_add(cur.read_var_u64()? as u32);
            offsets.push(acc_off);
        }
        let preview = cur.read_str()?;
        repeated_blocks.push(RepeatedBlock {
            length,
            count,
            offsets,
            preview,
        });
    }
    Ok(repeated_blocks)
}

fn decode_meta_bin(buf: &[u8]) -> Result<SegmentMeta> {
    let mut cur = BinCursor::new(buf);
    let segment_id = cur.read_var_u64()?;
    let created_unix = cur.read_var_u64()?;
    let raw_bytes = cur.read_var_u64()?;

    let num_docs = cur.read_var_u64()? as usize;
    let mut docs = Vec::with_capacity(num_docs);
    let mut prev_fm_end = 0i64;
    for _ in 0..num_docs {
        docs.push(decode_doc_bin(&mut cur, &mut prev_fm_end)?);
    }

    let repeated_blocks = decode_dupes_bin(&mut cur)?;
    Ok(SegmentMeta {
        segment_id,
        created_unix,
        raw_bytes,
        docs,
        repeated_blocks,
    })
}

fn decode_meta_v5(buf: &[u8]) -> Result<SegmentMeta> {
    if buf.len() < PMV2_HEADER_LEN || &buf[0..4] != PMV2_MAGIC {
        return Err(PageVmError::Format("invalid PMV2 Page Table header".into()));
    }
    let segment_id = u64::from_le_bytes(buf[4..12].try_into().unwrap());
    let created_unix = u64::from_le_bytes(buf[12..20].try_into().unwrap());
    let raw_bytes = u64::from_le_bytes(buf[20..28].try_into().unwrap());
    let num_docs = u32::from_le_bytes(buf[28..32].try_into().unwrap()) as usize;
    let block_size = u32::from_le_bytes(buf[56..60].try_into().unwrap()) as usize;
    let num_blocks = u32::from_le_bytes(buf[60..64].try_into().unwrap()) as usize;
    let dupes_offset = u32::from_le_bytes(buf[64..68].try_into().unwrap()) as usize;
    let dupes_len = u32::from_le_bytes(buf[68..72].try_into().unwrap()) as usize;

    let expected_blocks = if num_docs == 0 {
        0
    } else if block_size == 0 {
        return Err(PageVmError::Format("invalid PMV2 block_size=0".into()));
    } else {
        num_docs.div_ceil(block_size)
    };
    if num_blocks != expected_blocks {
        return Err(PageVmError::Format("corrupt PMV2 block count".into()));
    }

    let table_off = PMV2_HEADER_LEN
        .checked_add(
            num_docs
                .checked_mul(8)
                .ok_or_else(|| PageVmError::Format("PMV2 doc_spans overflow".into()))?,
        )
        .ok_or_else(|| PageVmError::Format("PMV2 offset overflow".into()))?;
    let data_start = table_off
        .checked_add(
            num_blocks
                .checked_mul(8)
                .ok_or_else(|| PageVmError::Format("PMV2 block_table overflow".into()))?,
        )
        .ok_or_else(|| PageVmError::Format("PMV2 data start overflow".into()))?;
    if data_start > buf.len() {
        return Err(PageVmError::Format(
            "truncated PMV2 directory tables".into(),
        ));
    }

    let mut docs = Vec::with_capacity(num_docs);
    for bidx in 0..num_blocks {
        let p = table_off + bidx * 8;
        let packed = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
        let off = packed as u32 as usize;
        let len = (packed >> 32) as u32 as usize;
        let end = off
            .checked_add(len)
            .ok_or_else(|| PageVmError::Format("PMV2 block overflow".into()))?;
        if off < data_start || end > buf.len() {
            return Err(PageVmError::Format("PMV2 block out of bounds".into()));
        }
        let mut dec = DeflateDecoder::new(&buf[off..end]);
        let mut raw = Vec::with_capacity(len.saturating_mul(3));
        dec.read_to_end(&mut raw)?;
        docs.extend(decode_doc_block_bin(&raw)?);
    }

    let repeated_blocks = if dupes_len == 0 {
        Vec::new()
    } else {
        let end = dupes_offset
            .checked_add(dupes_len)
            .ok_or_else(|| PageVmError::Format("PMV2 dupes overflow".into()))?;
        if dupes_offset < data_start || end > buf.len() {
            return Err(PageVmError::Format("PMV2 dupes out of bounds".into()));
        }
        let mut dec = DeflateDecoder::new(&buf[dupes_offset..end]);
        let mut raw = Vec::with_capacity(dupes_len.saturating_mul(3));
        dec.read_to_end(&mut raw)?;
        let mut cur = BinCursor::new(&raw);
        decode_dupes_bin(&mut cur)?
    };

    Ok(SegmentMeta {
        segment_id,
        created_unix,
        raw_bytes,
        docs,
        repeated_blocks,
    })
}
