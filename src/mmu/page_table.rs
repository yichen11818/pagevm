use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;

use crc32fast::Hasher as Crc32;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::error::{PageVmError, Result};
use crate::index::mmap::align_up_8;
use crate::index::{FmIndex, MmapRegion, RepeatedBlock};

pub const PVM_MAGIC: &[u8; 4] = b"PVM1";
/// Current `.pvm` binary format version (v4: 8-byte-aligned FM-Index tables for zero-copy `mmap`).
pub const PVM_VERSION: u32 = 4;
/// Legacy `.pvm` binary format version still supported transparently for read & mmap open.
pub const PVM_VERSION_V3: u32 = 3;
/// Header flag bit indicating the FM-Index starts on an 8-byte boundary with aligned sub-tables.
pub const PVM_FLAG_ALIGNED_FM: u32 = 1;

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

/// In-memory loaded `.pvm` segment.
#[derive(Debug)]
pub struct Segment {
    pub meta: SegmentMeta,
    pub fm: FmIndex,
    pub file_bytes: u64,
    pub meta_compressed_bytes: u64,
    pub fm_serialized_bytes: u64,
}

impl Segment {
    /// Map a global FM-Index coordinate `pos` to `(doc_index, rel_offset_in_doc)`.
    pub fn resolve_offset(&self, pos: u32) -> Option<(usize, u32)> {
        let docs = &self.meta.docs;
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

    /// Serialize this segment into the checksummed `.pvm` binary format (v4).
    /// Uses compact LEB128 varint + delta-encoded Page Table binary codec wrapped in fast gzip,
    /// followed by 0..7 zero padding bytes and an 8-byte-aligned FM-Index section for zero-copy `mmap`.
    pub fn write_pvm<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
    ) -> Result<(u64, u64, u64)> {
        Self::write_pvm_versioned(meta, fm, out, true)
    }

    /// Serialize in legacy unaligned `PVM1` v3 layout (retained for backward-compatibility tests).
    pub fn write_pvm_v3<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
    ) -> Result<(u64, u64, u64)> {
        Self::write_pvm_versioned(meta, fm, out, false)
    }

    fn write_pvm_versioned<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
        aligned_v4: bool,
    ) -> Result<(u64, u64, u64)> {
        let mut raw_meta = Vec::with_capacity(meta.docs.len() * 128 + 64);
        encode_meta_bin(meta, &mut raw_meta);

        let mut gz = GzEncoder::new(Vec::with_capacity(raw_meta.len() / 2), Compression::new(4));
        gz.write_all(&raw_meta)?;
        let meta_blob = gz.finish()?;
        drop(raw_meta);

        let pad_len = if aligned_v4 {
            align_up_8(44 + meta_blob.len()) - (44 + meta_blob.len())
        } else {
            0
        };
        let pad_bytes = [0u8; 8];

        let est_fm = if aligned_v4 {
            fm.aligned_size_breakdown().total_bytes
        } else {
            fm.size_breakdown().total_bytes
        };
        let mut fm_blob = Vec::with_capacity(est_fm + 32);
        if aligned_v4 {
            fm.write_aligned_to(&mut fm_blob)?;
        } else {
            fm.write_to(&mut fm_blob)?;
        }

        let version = if aligned_v4 {
            PVM_VERSION
        } else {
            PVM_VERSION_V3
        };
        let flags = if aligned_v4 { PVM_FLAG_ALIGNED_FM } else { 0 };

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
    ) -> Result<(usize, usize, usize, usize, bool)> {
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
        let aligned = match version {
            PVM_VERSION_V3 => false,
            PVM_VERSION => (flags & PVM_FLAG_ALIGNED_FM) != 0,
            _ => {
                return Err(PageVmError::Format(format!(
                    "unsupported .pvm version {version} (expected {PVM_VERSION_V3} or {PVM_VERSION}; re-index to upgrade)"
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
        Ok((meta_start, meta_end, fm_start, fm_end, aligned))
    }

    /// Read and CRC-verify a `.pvm` binary segment (supports both `PVM1` v3 and v4).
    pub fn read_pvm<R: Read>(mut reader: R) -> Result<Self> {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        let (meta_start, meta_end, fm_start, fm_end, aligned) =
            Self::parse_header_layout(&buf, true)?;
        let meta_len = meta_end - meta_start;
        let fm_len = fm_end - fm_start;

        let mut gz = GzDecoder::new(&buf[meta_start..meta_end]);
        let mut raw_meta = Vec::with_capacity(meta_len.saturating_mul(3));
        gz.read_to_end(&mut raw_meta)?;
        let meta = decode_meta_bin(&raw_meta)?;

        let mut fm_slice = &buf[fm_start..fm_end];
        let fm = if aligned {
            FmIndex::read_aligned_from(&mut fm_slice)?
        } else {
            FmIndex::read_from(&mut fm_slice)?
        };

        Ok(Self {
            meta,
            fm,
            file_bytes: buf.len() as u64,
            meta_compressed_bytes: meta_len as u64,
            fm_serialized_bytes: fm_len as u64,
        })
    }

    /// Open a `.pvm` segment via read-only OS `mmap`.
    /// On `PVM1` v4 files (little-endian), `FmIndex` superblocks, bitvector payloads, and sampled
    /// SA/ISA word arrays are borrowed zero-copy directly from OS page cache with full structural
    /// validation. Trailing CRC32 verification is controlled by `verify_crc`.
    /// Legacy `PVM1` v3 files are opened seamlessly via safe unaligned copy fallback.
    pub fn open_mmap(path: &Path, verify_crc: bool) -> Result<Self> {
        let region = MmapRegion::open(path)?;
        let bytes = region.as_bytes();
        let (meta_start, meta_end, fm_start, fm_end, aligned) =
            Self::parse_header_layout(bytes, verify_crc)?;
        let meta_len = meta_end - meta_start;
        let fm_len = fm_end - fm_start;

        let mut gz = GzDecoder::new(&bytes[meta_start..meta_end]);
        let mut raw_meta = Vec::with_capacity(meta_len.saturating_mul(3));
        gz.read_to_end(&mut raw_meta)?;
        let meta = decode_meta_bin(&raw_meta)?;

        let fm = FmIndex::from_mmap(&region, fm_start, fm_end, aligned)?;

        Ok(Self {
            meta,
            fm,
            file_bytes: bytes.len() as u64,
            meta_compressed_bytes: meta_len as u64,
            fm_serialized_bytes: fm_len as u64,
        })
    }

    /// Map ONLY the `FmIndex` section of a `.pvm` file, skipping Page Table gzip decompression.
    /// Ideal for zero-tombstone single-shot `count()` queries.
    pub fn open_mmap_fm_only(path: &Path, verify_crc: bool) -> Result<FmIndex> {
        let region = MmapRegion::open(path)?;
        let bytes = region.as_bytes();
        let (_, _, fm_start, fm_end, aligned) = Self::parse_header_layout(bytes, verify_crc)?;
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

fn encode_meta_bin(meta: &SegmentMeta, out: &mut Vec<u8>) {
    write_var_u64(out, meta.segment_id);
    write_var_u64(out, meta.created_unix);
    write_var_u64(out, meta.raw_bytes);

    write_var_u64(out, meta.docs.len() as u64);
    let mut prev_fm_end = 0i64;
    for d in &meta.docs {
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

        let fm_delta = (d.fm_start as i64) - prev_fm_end;
        write_var_u64(out, zigzag_enc(fm_delta));
        prev_fm_end = (d.fm_start as i64) + (d.byte_len as i64);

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

    // LCP repeated blocks.
    write_var_u64(out, meta.repeated_blocks.len() as u64);
    for rb in &meta.repeated_blocks {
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

fn decode_meta_bin(buf: &[u8]) -> Result<SegmentMeta> {
    let mut cur = BinCursor::new(buf);
    let segment_id = cur.read_var_u64()?;
    let created_unix = cur.read_var_u64()?;
    let raw_bytes = cur.read_var_u64()?;

    let num_docs = cur.read_var_u64()? as usize;
    let mut docs = Vec::with_capacity(num_docs);
    let mut prev_fm_end = 0i64;

    for _ in 0..num_docs {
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
        let fm_start = (prev_fm_end + fm_delta) as u32;
        let byte_len = cur.read_var_u64()? as u32;
        prev_fm_end = (fm_start as i64) + (byte_len as i64);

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
        // Reconstruct `children` adjacency lists deterministically from `parent`.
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

        docs.push(DocEntry {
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
        });
    }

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

    Ok(SegmentMeta {
        segment_id,
        created_unix,
        raw_bytes,
        docs,
        repeated_blocks,
    })
}
