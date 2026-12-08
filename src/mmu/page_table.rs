use std::collections::BTreeMap;
use std::io::{Read, Write};

use crc32fast::Hasher as Crc32;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::error::{PageVmError, Result};
use crate::index::{FmIndex, RepeatedBlock};

pub const PVM_MAGIC: &[u8; 4] = b"PVM1";
pub const PVM_VERSION: u32 = 2;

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

pub const LINE_ANCHOR_STRIDE: u32 = 32;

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
    /// Byte offset of every `LINE_ANCHOR_STRIDE`-th line (1, 33, 65, ...) for O(1)-bounded line lookup.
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

    /// Serialize this segment into the checksummed `.pvm` binary format.
    pub fn write_pvm<W: Write>(
        meta: &SegmentMeta,
        fm: &FmIndex,
        out: &mut W,
    ) -> Result<(u64, u64, u64)> {
        let meta_json = serde_json::to_vec(meta)?;
        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        gz.write_all(&meta_json)?;
        let meta_blob = gz.finish()?;

        let mut fm_blob = Vec::with_capacity(fm.size_breakdown().total_bytes + 32);
        fm.write_to(&mut fm_blob)?;

        let mut body = Vec::with_capacity(32 + meta_blob.len() + fm_blob.len());
        body.extend_from_slice(PVM_MAGIC);
        body.extend_from_slice(&PVM_VERSION.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // flags
        body.extend_from_slice(&meta.segment_id.to_le_bytes());
        body.extend_from_slice(&meta.raw_bytes.to_le_bytes());
        body.extend_from_slice(&(meta_blob.len() as u64).to_le_bytes());
        body.extend_from_slice(&(fm_blob.len() as u64).to_le_bytes());
        body.extend_from_slice(&meta_blob);
        body.extend_from_slice(&fm_blob);

        let mut hasher = Crc32::new();
        hasher.update(&body);
        let crc = hasher.finalize();

        out.write_all(&body)?;
        out.write_all(&crc.to_le_bytes())?;

        let total = (body.len() + 4) as u64;
        Ok((total, meta_blob.len() as u64, fm_blob.len() as u64))
    }

    /// Read and CRC-verify a `.pvm` binary segment.
    pub fn read_pvm<R: Read>(mut reader: R) -> Result<Self> {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        if buf.len() < 48 {
            return Err(PageVmError::Format(
                "file too short to be a valid .pvm segment".into(),
            ));
        }
        let body_len = buf.len() - 4;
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

        if &buf[0..4] != PVM_MAGIC {
            return Err(PageVmError::Format(
                "invalid magic bytes (expected PVM1)".into(),
            ));
        }
        let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        if version != PVM_VERSION {
            return Err(PageVmError::Format(format!(
                "unsupported .pvm version {version} (expected {PVM_VERSION}; re-index to upgrade)"
            )));
        }
        let meta_len = u64::from_le_bytes(buf[28..36].try_into().unwrap()) as usize;
        let fm_len = u64::from_le_bytes(buf[36..44].try_into().unwrap()) as usize;
        let meta_start = 44usize;
        let fm_start = meta_start.saturating_add(meta_len);
        let fm_end = fm_start.saturating_add(fm_len);
        if fm_end > body_len {
            return Err(PageVmError::Format("truncated .pvm payload".into()));
        }

        let mut gz = GzDecoder::new(&buf[meta_start..fm_start]);
        let mut meta_json = Vec::new();
        gz.read_to_end(&mut meta_json)?;
        let meta: SegmentMeta = serde_json::from_slice(&meta_json)?;

        let mut fm_slice = &buf[fm_start..fm_end];
        let fm = FmIndex::read_from(&mut fm_slice)?;

        Ok(Self {
            meta,
            fm,
            file_bytes: buf.len() as u64,
            meta_compressed_bytes: meta_len as u64,
            fm_serialized_bytes: fm_len as u64,
        })
    }
}
