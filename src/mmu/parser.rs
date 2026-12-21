use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use crate::mmu::page_table::{CrossRef, DocMetadata, PageEntry, PageKind, LINE_ANCHOR_STRIDE};

macro_rules! static_re {
    ($pat:expr) => {{
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new($pat).expect("valid static regex"))
    }};
}

/// Soft threshold above which an unstructured leaf section is subdivided strictly
/// on paragraph (`\n\n`) boundaries as child pages (never mid-sentence, parent remains intact).
const MAX_LEAF_SECTION_BYTES: usize = 12 * 1024;
const TARGET_PARA_GROUP_BYTES: usize = 4 * 1024;

/// CJK-aware lightweight LLM token count estimator (branch-lean UTF-8 byte scan).
pub fn estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_bytes = 0usize;
    let mut non_ascii_chars = 0usize;
    for &b in text.as_bytes() {
        if b < 0x80 {
            ascii_bytes += 1;
        } else if (b & 0b1100_0000) != 0b1000_0000 {
            non_ascii_chars += 1;
        }
    }
    // ~4 ASCII chars/token; CJK ideographs average ~1.3-1.5 tokens per 2 chars (~0.75-1.0 token/char).
    let est = ascii_bytes.div_ceil(4) + (non_ascii_chars * 3).div_ceil(4);
    est.max(1) as u32
}

pub fn detect_language(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("md" | "markdown" | "mdx") => "markdown",
        Some("rst") => "rst",
        Some("rs") => "rust",
        Some("py" | "pyi") => "python",
        Some("ts" | "tsx" | "mts") => "typescript",
        Some("js" | "jsx" | "mjs" | "cjs") => "javascript",
        Some("go") => "go",
        Some("java" | "kt" | "kts") => "java",
        Some("c" | "h") => "c",
        Some("cpp" | "cc" | "cxx" | "hpp" | "hh") => "cpp",
        Some("cs") => "csharp",
        Some("rb") => "ruby",
        Some("sh" | "bash" | "zsh" | "ps1") => "shell",
        Some("json" | "jsonc") => "json",
        Some("yaml" | "yml") => "yaml",
        Some("toml") => "toml",
        Some("ini" | "cfg" | "conf" | "env") => "ini",
        Some("html" | "htm") => "html",
        Some("xml" | "svg") => "xml",
        Some("sql") => "sql",
        Some("log") => "log",
        Some("csv" | "tsv") => "csv",
        _ => "text",
    }
}

pub struct ParsedDoc {
    pub language: String,
    pub line_count: u32,
    pub est_tokens: u32,
    pub metadata: DocMetadata,
    pub pages: Vec<PageEntry>,
    pub refs: Vec<CrossRef>,
    pub line_anchors: Vec<u32>,
}

/// Line slice descriptor with exact byte span inside the raw document.
#[derive(Clone, Copy)]
struct LineSpan {
    line_no: u32, // 1-indexed
    start: usize,
    end: usize, // excluding newline
    end_with_nl: usize,
}

fn split_lines(text: &str) -> Vec<LineSpan> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut line_no = 1u32;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            pos += 1;
        }
        let mut end = pos;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        let end_with_nl = if pos < bytes.len() { pos + 1 } else { pos };
        out.push(LineSpan {
            line_no,
            start,
            end,
            end_with_nl,
        });
        pos = end_with_nl;
        line_no += 1;
    }
    out
}

fn make_head_hint(slice: &str) -> String {
    for line in slice.lines() {
        let t = line.trim();
        if !t.is_empty() && !t.starts_with("---") && !t.starts_with("```") {
            let truncated: String = t.chars().take(100).collect();
            return truncated;
        }
    }
    String::new()
}

/// Active code/structural parser backend reported by `pagevm doctor`.
pub fn active_parser_backend() -> &'static str {
    #[cfg(feature = "tree-sitter")]
    {
        "tree-sitter AST (rust, python, ts/tsx, js, go) + regex fallback"
    }
    #[cfg(not(feature = "tree-sitter"))]
    {
        "regex (built-in, zero-C)"
    }
}

/// Parse a UTF-8 document into a zero-chunk native hierarchical Page Table with zero LLM calls.
pub fn parse_document(doc_path: &str, raw_bytes: &[u8]) -> ParsedDoc {
    let text = String::from_utf8_lossy(raw_bytes);
    let language = detect_language(doc_path);
    let lines = split_lines(&text);
    let line_count = lines.len().max(1) as u32;
    let total_bytes = raw_bytes.len();
    let est_tokens = estimate_tokens(&text);

    let mut metadata = DocMetadata::default();
    let mut refs = Vec::new();
    let mut pages = Vec::new();

    let default_title = Path::new(doc_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(doc_path)
        .to_string();

    // Page 0 is always the intact Document root page.
    pages.push(PageEntry {
        local_id: 0,
        addr: format!("{doc_path}#p0"),
        kind: PageKind::Document,
        title: default_title,
        depth: 0,
        parent: None,
        children: Vec::new(),
        byte_start: 0,
        byte_end: total_bytes as u32,
        line_start: 1,
        line_end: line_count,
        est_tokens,
        head_hint: make_head_hint(&text),
    });

    if lines.is_empty() {
        return ParsedDoc {
            language: language.to_string(),
            line_count: 0,
            est_tokens: 0,
            metadata,
            pages,
            refs,
            line_anchors: Vec::new(),
        };
    }

    #[cfg(feature = "tree-sitter")]
    let parsed_by_ast =
        crate::mmu::ts_parser::try_parse_ast(doc_path, language, &text, &mut pages, &mut refs);
    #[cfg(not(feature = "tree-sitter"))]
    let parsed_by_ast = false;

    if !parsed_by_ast {
        match language {
            "markdown" => parse_markdown(
                doc_path,
                &text,
                &lines,
                &mut metadata,
                &mut pages,
                &mut refs,
            ),
            "rust" | "typescript" | "javascript" | "go" | "java" | "c" | "cpp" | "csharp" => {
                parse_brace_code(doc_path, language, &text, &lines, &mut pages, &mut refs);
            }
            "python" => parse_python(doc_path, &text, &lines, &mut pages, &mut refs),
            "toml" | "ini" => parse_ini_toml(doc_path, &text, &lines, &mut pages),
            "yaml" => parse_yaml(doc_path, &text, &lines, &mut pages),
            "json" => parse_json(doc_path, &text, &lines, &mut pages),
            "sql" => parse_sql(doc_path, &text, &lines, &mut pages),
            "html" => parse_html(doc_path, &text, &lines, &mut pages, &mut refs),
            _ => {}
        }
    }

    if let Some(ref title) = metadata.title {
        if !title.is_empty() {
            pages[0].title = title.clone();
        }
    }
    if let Some(ref sup) = metadata.supersedes {
        refs.push(CrossRef {
            source_doc: doc_path.to_string(),
            source_line: 1,
            target: sup.clone(),
            kind: "supersedes".to_string(),
        });
    }

    // Subdivide oversized leaf pages strictly on blank-line paragraph boundaries so
    // LLM working memory can page-in manageable units while keeping parent pages whole.
    subdivide_large_leaves(doc_path, &text, &lines, &mut pages);

    let line_anchors: Vec<u32> = lines
        .iter()
        .step_by(LINE_ANCHOR_STRIDE as usize)
        .map(|l| l.start as u32)
        .collect();

    ParsedDoc {
        language: language.to_string(),
        line_count,
        est_tokens,
        metadata,
        pages,
        refs,
        line_anchors,
    }
}

/// Push an unclosed structural page whose span will be finalized later via `finalize_page_span`,
/// avoiding redundant O(sections * doc_bytes) provisional token scans.
#[allow(clippy::too_many_arguments)]
fn push_open_page(
    doc_path: &str,
    pages: &mut Vec<PageEntry>,
    parent_id: u32,
    kind: PageKind,
    title: String,
    depth: u8,
    byte_start: usize,
    line_start: u32,
) -> u32 {
    let local_id = pages.len() as u32;
    pages.push(PageEntry {
        local_id,
        addr: format!("{doc_path}#p{local_id}"),
        kind,
        title,
        depth,
        parent: Some(parent_id),
        children: Vec::new(),
        byte_start: byte_start as u32,
        byte_end: byte_start as u32,
        line_start,
        line_end: line_start,
        est_tokens: 0,
        head_hint: String::new(),
    });
    pages[parent_id as usize].children.push(local_id);
    local_id
}

#[allow(clippy::too_many_arguments)]
fn push_page(
    doc_path: &str,
    pages: &mut Vec<PageEntry>,
    parent_id: u32,
    kind: PageKind,
    title: String,
    depth: u8,
    byte_start: usize,
    byte_end: usize,
    line_start: u32,
    line_end: u32,
    text: &str,
) -> u32 {
    let local_id = pages.len() as u32;
    let slice = text
        .get(byte_start.min(text.len())..byte_end.min(text.len()))
        .unwrap_or("");
    pages.push(PageEntry {
        local_id,
        addr: format!("{doc_path}#p{local_id}"),
        kind,
        title,
        depth,
        parent: Some(parent_id),
        children: Vec::new(),
        byte_start: byte_start as u32,
        byte_end: byte_end as u32,
        line_start,
        line_end,
        est_tokens: estimate_tokens(slice),
        head_hint: make_head_hint(slice),
    });
    pages[parent_id as usize].children.push(local_id);
    local_id
}

fn parse_markdown(
    doc_path: &str,
    text: &str,
    lines: &[LineSpan],
    meta: &mut DocMetadata,
    pages: &mut Vec<PageEntry>,
    refs: &mut Vec<CrossRef>,
) {
    let mut start_idx = 0usize;

    // 1. Optional YAML frontmatter (`---` ... `---`).
    if lines.first().map(|l| text[l.start..l.end].trim()) == Some("---") {
        for (i, l) in lines.iter().enumerate().skip(1).take(80) {
            let trimmed = text[l.start..l.end].trim();
            if trimmed == "---" || trimmed == "..." {
                for fl in &lines[1..i] {
                    let row = text[fl.start..fl.end].trim();
                    if let Some((k, v)) = row.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                        if val.is_empty() {
                            continue;
                        }
                        match key.as_str() {
                            "title" => meta.title = Some(val),
                            "version" => meta.version = Some(val),
                            "date" | "updated" | "effective_date" => meta.date = Some(val),
                            "author" | "owner" => meta.author = Some(val),
                            "status" => meta.status = Some(val),
                            "supersedes" | "replaces" => meta.supersedes = Some(val),
                            "tags" => {
                                meta.tags = val
                                    .trim_matches(|c| c == '[' || c == ']')
                                    .split(',')
                                    .map(|s| {
                                        s.trim().trim_matches('"').trim_matches('\'').to_string()
                                    })
                                    .filter(|s| !s.is_empty())
                                    .collect();
                            }
                            _ => {
                                meta.extra.insert(key, val);
                            }
                        }
                    }
                }
                push_page(
                    doc_path,
                    pages,
                    0,
                    PageKind::Frontmatter,
                    "Frontmatter".to_string(),
                    1,
                    lines[0].start,
                    l.end_with_nl,
                    lines[0].line_no,
                    l.line_no,
                    text,
                );
                start_idx = i + 1;
                break;
            }
        }
    }

    // 2. Scan ATX headings outside fenced code blocks + collect Markdown/Wiki links.
    struct HeadingMark {
        level: u8,
        title: String,
        line_idx: usize,
    }
    let mut headings: Vec<HeadingMark> = Vec::new();
    let mut in_fence: Option<char> = None;

    let md_link_re = static_re!(r"\[[^\]]+\]\(([^)#\s]+(?:#[^)\s]+)?)\)");
    let wiki_link_re = static_re!(r"\[\[([^\]|]+)(?:\|[^\]]+)?\]\]");

    for (idx, l) in lines.iter().enumerate().skip(start_idx) {
        let raw_line = &text[l.start..l.end];
        let trimmed = raw_line.trim_start();
        if let Some(fc) = in_fence {
            if (fc == '`' && trimmed.starts_with("```"))
                || (fc == '~' && trimmed.starts_with("~~~"))
            {
                in_fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            continue;
        }

        // Cross-references (fast substring guard skips regex engine on plain prose lines)
        if raw_line.contains("](") {
            for cap in md_link_re.captures_iter(raw_line) {
                let target = cap[1].trim();
                if !target.starts_with("http://")
                    && !target.starts_with("https://")
                    && !target.starts_with("mailto:")
                {
                    refs.push(CrossRef {
                        source_doc: doc_path.to_string(),
                        source_line: l.line_no,
                        target: target.to_string(),
                        kind: "link".to_string(),
                    });
                }
            }
        }
        if raw_line.contains("[[") {
            for cap in wiki_link_re.captures_iter(raw_line) {
                refs.push(CrossRef {
                    source_doc: doc_path.to_string(),
                    source_line: l.line_no,
                    target: cap[1].trim().to_string(),
                    kind: "wikilink".to_string(),
                });
            }
        }

        // ATX Heading (`# Title`)
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim().to_string();
                if !title.is_empty() {
                    if meta.title.is_none() && hashes == 1 {
                        meta.title = Some(title.clone());
                    }
                    headings.push(HeadingMark {
                        level: hashes as u8,
                        title,
                        line_idx: idx,
                    });
                }
            }
        }
    }

    if headings.is_empty() {
        return;
    }

    // Preamble before first heading if non-blank.
    let first_h_idx = headings[0].line_idx;
    if first_h_idx > start_idx {
        let p_start = lines[start_idx].start;
        let p_end = lines[first_h_idx].start;
        if !text[p_start..p_end].trim().is_empty() {
            push_page(
                doc_path,
                pages,
                0,
                PageKind::Preamble,
                "Preamble".to_string(),
                1,
                p_start,
                p_end,
                lines[start_idx].line_no,
                lines[first_h_idx - 1].line_no,
                text,
            );
        }
    }

    // Build nested heading tree via monotonic stack of `(heading_level, page_id)`.
    let mut stack: Vec<(u8, u32)> = Vec::new();
    let doc_end_byte = text.len();
    let doc_end_line = lines.last().unwrap().line_no;

    for h in &headings {
        while let Some(&(top_lvl, top_id)) = stack.last() {
            if top_lvl >= h.level {
                stack.pop();
                let close_byte = lines[h.line_idx].start;
                let close_line = lines[h.line_idx - 1].line_no;
                finalize_page_span(pages, top_id, close_byte, close_line, text);
            } else {
                break;
            }
        }
        let parent_id = stack.last().map(|x| x.1).unwrap_or(0);
        let depth = (stack.len() + 1).min(255) as u8;
        let b_start = lines[h.line_idx].start;
        let l_start = lines[h.line_idx].line_no;
        let pid = push_open_page(
            doc_path,
            pages,
            parent_id,
            PageKind::Section,
            h.title.clone(),
            depth,
            b_start,
            l_start,
        );
        stack.push((h.level, pid));
    }

    while let Some((_, pid)) = stack.pop() {
        finalize_page_span(pages, pid, doc_end_byte, doc_end_line, text);
    }
}

fn finalize_page_span(
    pages: &mut [PageEntry],
    page_id: u32,
    byte_end: usize,
    line_end: u32,
    text: &str,
) {
    let p = &mut pages[page_id as usize];
    p.byte_end = byte_end as u32;
    p.line_end = line_end.max(p.line_start);
    let s = (p.byte_start as usize).min(text.len());
    let e = (p.byte_end as usize).min(text.len());
    if e >= s {
        let slice = &text[s..e];
        p.est_tokens = estimate_tokens(slice);
        p.head_hint = make_head_hint(slice);
    }
}

fn parse_brace_code(
    doc_path: &str,
    lang: &str,
    text: &str,
    lines: &[LineSpan],
    pages: &mut Vec<PageEntry>,
    refs: &mut Vec<CrossRef>,
) {
    let decl_re = match lang {
        "rust" => static_re!(
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(fn|struct|enum|trait|impl|mod)\s+([A-Za-z0-9_<>:]+)"
        ),
        "go" => static_re!(r"^(func|type)\s+(?:\([^)]*\)\s*)?([A-Za-z0-9_]+)"),
        "typescript" | "javascript" => static_re!(
            r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:(function|class|interface|type|enum)\s+([A-Za-z0-9_$]+)|(const|let)\s+([A-Za-z0-9_$]+)\s*=\s*(?:async\s*)?(?:\([^)]*\)|[A-Za-z0-9_$]+)\s*(?::[^=]+)?=>\s*\{)"
        ),
        _ => static_re!(
            r"^(?:public|private|protected|internal|static|final|abstract|virtual|inline|\s)*(class|struct|interface|enum|namespace)\s+([A-Za-z0-9_]+)"
        ),
    };
    let import_re = match lang {
        "rust" => static_re!(r"^\s*(?:pub\s+)?use\s+([A-Za-z0-9_:]+)"),
        "typescript" | "javascript" => static_re!(r#"from\s+["']([^"']+)["']"#),
        "go" => static_re!(r#"^\s*(?:import\s+)?"([^"]+)""#),
        _ => static_re!(r#"^\s*#include\s+[<"]([^>"]+)[>"]"#),
    };

    let mut brace_depth: i32 = 0;
    let mut open_stack: Vec<(i32, u32)> = Vec::new(); // (target_close_depth, page_id)
    let mut in_block_comment = false;

    for l in lines {
        let raw = &text[l.start..l.end];
        let trimmed = raw.trim();

        let maybe_import = !in_block_comment
            && match lang {
                "rust" => trimmed.starts_with("use ") || trimmed.starts_with("pub use "),
                "typescript" | "javascript" => raw.contains("from "),
                "go" => trimmed.starts_with('"') || trimmed.starts_with("import \""),
                _ => trimmed.starts_with("#include"),
            };
        if maybe_import {
            if let Some(cap) = import_re.captures(raw) {
                refs.push(CrossRef {
                    source_doc: doc_path.to_string(),
                    source_line: l.line_no,
                    target: cap[1].to_string(),
                    kind: "import".to_string(),
                });
            }
        }

        let depth_before = brace_depth;
        if !in_block_comment && brace_depth <= 1 {
            if let Some(cap) = decl_re.captures(trimmed) {
                let (kw, name) = if let (Some(k), Some(n)) = (cap.get(1), cap.get(2)) {
                    (k.as_str(), n.as_str())
                } else if let (Some(_), Some(n)) = (cap.get(3), cap.get(4)) {
                    ("fn", n.as_str())
                } else {
                    continue;
                };
                let kind = match kw {
                    "fn" | "func" | "function" => PageKind::Function,
                    "struct" => PageKind::Struct,
                    "class" => PageKind::Class,
                    "impl" => PageKind::Impl,
                    "trait" => PageKind::Trait,
                    "enum" => PageKind::Enum,
                    "interface" => PageKind::Interface,
                    "mod" | "namespace" => PageKind::Module,
                    _ => PageKind::Struct,
                };
                // Skip forward declarations / single-line signatures without block unless ending in `;` inside trait.
                let is_block = trimmed.contains('{') || !trimmed.ends_with(';');
                if is_block {
                    let parent_id = open_stack.last().map(|x| x.1).unwrap_or(0);
                    let depth = (open_stack.len() + 1).min(255) as u8;
                    let pid = push_open_page(
                        doc_path,
                        pages,
                        parent_id,
                        kind,
                        format!("{kw} {name}"),
                        depth,
                        l.start,
                        l.line_no,
                    );
                    open_stack.push((depth_before, pid));
                }
            }
        }

        // Lightweight brace counter ignoring line/block comments and quoted strings.
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        let mut in_str: Option<u8> = None;
        while i < bytes.len() {
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(q) = in_str {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    in_str = None;
                }
                i += 1;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            match bytes[i] {
                b'"' | b'`' => in_str = Some(bytes[i]),
                b'{' => brace_depth += 1,
                b'}' => {
                    brace_depth = (brace_depth - 1).max(0);
                    while let Some(&(target, pid)) = open_stack.last() {
                        if brace_depth <= target {
                            open_stack.pop();
                            finalize_page_span(pages, pid, l.end_with_nl, l.line_no, text);
                        } else {
                            break;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    let doc_end = text.len();
    let doc_end_line = lines.last().unwrap().line_no;
    while let Some((_, pid)) = open_stack.pop() {
        finalize_page_span(pages, pid, doc_end, doc_end_line, text);
    }
}

fn parse_python(
    doc_path: &str,
    text: &str,
    lines: &[LineSpan],
    pages: &mut Vec<PageEntry>,
    refs: &mut Vec<CrossRef>,
) {
    let decl_re = static_re!(r"^(?:async\s+)?(def|class)\s+([A-Za-z0-9_]+)");
    let imp_re = static_re!(r"^\s*(?:from\s+([A-Za-z0-9_.]+)\s+import|import\s+([A-Za-z0-9_.]+))");
    let mut stack: Vec<(usize, u32)> = Vec::new(); // (indent_spaces, page_id)

    for (idx, l) in lines.iter().enumerate() {
        let raw = &text[l.start..l.end];
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .map(|b| if b == b'\t' { 4 } else { 1 })
            .sum::<usize>();

        while let Some(&(top_indent, pid)) = stack.last() {
            if indent <= top_indent {
                stack.pop();
                let prev_l = &lines[idx.saturating_sub(1)];
                finalize_page_span(pages, pid, prev_l.end_with_nl, prev_l.line_no, text);
            } else {
                break;
            }
        }

        if trimmed.starts_with("import ") || trimmed.starts_with("from ") {
            if let Some(cap) = imp_re.captures(raw) {
                let target = cap.get(1).or_else(|| cap.get(2)).unwrap().as_str();
                refs.push(CrossRef {
                    source_doc: doc_path.to_string(),
                    source_line: l.line_no,
                    target: target.to_string(),
                    kind: "import".to_string(),
                });
            }
        }

        if trimmed.starts_with("def ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("async def ")
        {
            if let Some(cap) = decl_re.captures(trimmed) {
                let kw = &cap[1];
                let name = &cap[2];
                let kind = if kw == "class" {
                    PageKind::Class
                } else {
                    PageKind::Function
                };
                let parent_id = stack.last().map(|x| x.1).unwrap_or(0);
                let depth = (stack.len() + 1).min(255) as u8;
                let pid = push_open_page(
                    doc_path,
                    pages,
                    parent_id,
                    kind,
                    format!("{kw} {name}"),
                    depth,
                    l.start,
                    l.line_no,
                );
                stack.push((indent, pid));
            }
        }
    }

    let doc_end = text.len();
    let doc_end_line = lines.last().unwrap().line_no;
    while let Some((_, pid)) = stack.pop() {
        finalize_page_span(pages, pid, doc_end, doc_end_line, text);
    }
}

fn parse_ini_toml(doc_path: &str, text: &str, lines: &[LineSpan], pages: &mut Vec<PageEntry>) {
    let sec_re = static_re!(r"^\s*\[{1,2}([^\]\n]+)\]{1,2}\s*$");
    let mut current: Option<u32> = None;
    for (idx, l) in lines.iter().enumerate() {
        let raw = &text[l.start..l.end];
        if !raw.contains('[') {
            continue;
        }
        if let Some(cap) = sec_re.captures(raw) {
            if let Some(pid) = current.take() {
                finalize_page_span(pages, pid, l.start, lines[idx - 1].line_no, text);
            }
            let pid = push_open_page(
                doc_path,
                pages,
                0,
                PageKind::ConfigSection,
                format!("[{}]", cap[1].trim()),
                1,
                l.start,
                l.line_no,
            );
            current = Some(pid);
        }
    }
    if let Some(pid) = current {
        finalize_page_span(pages, pid, text.len(), lines.last().unwrap().line_no, text);
    }
}

fn parse_yaml(doc_path: &str, text: &str, lines: &[LineSpan], pages: &mut Vec<PageEntry>) {
    let key_re = static_re!(r"^([A-Za-z0-9_.-]+):(?:\s|$)");
    let mut current: Option<u32> = None;
    for (idx, l) in lines.iter().enumerate() {
        let raw = &text[l.start..l.end];
        if raw.is_empty() || raw.starts_with(' ') || raw.starts_with('\t') || raw.starts_with('#') {
            continue;
        }
        if let Some(cap) = key_re.captures(raw) {
            if let Some(pid) = current.take() {
                finalize_page_span(pages, pid, l.start, lines[idx - 1].line_no, text);
            }
            let pid = push_open_page(
                doc_path,
                pages,
                0,
                PageKind::ConfigSection,
                cap[1].to_string(),
                1,
                l.start,
                l.line_no,
            );
            current = Some(pid);
        }
    }
    if let Some(pid) = current {
        finalize_page_span(pages, pid, text.len(), lines.last().unwrap().line_no, text);
    }
}

fn parse_json(doc_path: &str, text: &str, lines: &[LineSpan], pages: &mut Vec<PageEntry>) {
    // Skip minified single-line JSON files.
    if lines.len() <= 2 {
        return;
    }
    let key_re = static_re!(r#"^\s{1,4}"([^"\\]{1,80})"\s*:"#);
    let mut brace_depth: i32 = 0;
    let mut current: Option<u32> = None;

    for (idx, l) in lines.iter().enumerate() {
        let raw = &text[l.start..l.end];
        if brace_depth == 1 && raw.contains(':') {
            if let Some(cap) = key_re.captures(raw) {
                if let Some(pid) = current.take() {
                    finalize_page_span(pages, pid, l.start, lines[idx - 1].line_no, text);
                }
                let pid = push_open_page(
                    doc_path,
                    pages,
                    0,
                    PageKind::ConfigSection,
                    format!("\"{}\"", &cap[1]),
                    1,
                    l.start,
                    l.line_no,
                );
                current = Some(pid);
                if pages.len() > 256 {
                    // Cap huge translation/data maps to keep page tables compact.
                    break;
                }
            }
        }
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        let mut in_str = false;
        while i < bytes.len() {
            if in_str {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    in_str = false;
                }
            } else {
                match bytes[i] {
                    b'"' => in_str = true,
                    b'{' => brace_depth += 1,
                    b'}' => {
                        brace_depth = (brace_depth - 1).max(0);
                        if brace_depth == 0 {
                            if let Some(pid) = current.take() {
                                finalize_page_span(
                                    pages,
                                    pid,
                                    l.start,
                                    lines[idx.saturating_sub(1)].line_no,
                                    text,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
    }
    if let Some(pid) = current {
        finalize_page_span(pages, pid, text.len(), lines.last().unwrap().line_no, text);
    }
}

fn parse_sql(doc_path: &str, text: &str, lines: &[LineSpan], pages: &mut Vec<PageEntry>) {
    let ddl_re = static_re!(
        r"(?i)^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP(?:ORARY)?\s+)?(?:UNIQUE\s+)?(?:MATERIALIZED\s+)?(TABLE|VIEW|INDEX|FUNCTION|PROCEDURE|TRIGGER|TYPE|SCHEMA)\s+(?:IF\s+NOT\s+EXISTS\s+)?([A-Za-z0-9_.\x60\x22]+)"
    );
    let mut current: Option<u32> = None;
    for (idx, l) in lines.iter().enumerate() {
        let raw = &text[l.start..l.end];
        let trimmed = raw.trim_start();
        if trimmed.len() >= 10 && trimmed[..6].eq_ignore_ascii_case("create") {
            if let Some(cap) = ddl_re.captures(raw) {
                if let Some(pid) = current.take() {
                    finalize_page_span(pages, pid, l.start, lines[idx - 1].line_no, text);
                }
                let kind_kw = cap[1].to_ascii_uppercase();
                let name = cap[2].trim_matches(|c| c == '"' || c == '`');
                let pkind = match kind_kw.as_str() {
                    "FUNCTION" | "PROCEDURE" | "TRIGGER" => PageKind::Function,
                    "TABLE" | "VIEW" | "TYPE" => PageKind::Struct,
                    _ => PageKind::ConfigSection,
                };
                let pid = push_open_page(
                    doc_path,
                    pages,
                    0,
                    pkind,
                    format!("{kind_kw} {name}"),
                    1,
                    l.start,
                    l.line_no,
                );
                current = Some(pid);
            }
        }
    }
    if let Some(pid) = current {
        finalize_page_span(pages, pid, text.len(), lines.last().unwrap().line_no, text);
    }
}

fn parse_html(
    doc_path: &str,
    text: &str,
    lines: &[LineSpan],
    pages: &mut Vec<PageEntry>,
    refs: &mut Vec<CrossRef>,
) {
    let h_re = static_re!(r"(?i)<h([1-6])[^>]*>([^<]+)</h[1-6]>");
    let a_re = static_re!(r#"(?i)href=["']([^"'#]+)["']"#);
    let mut current: Option<u32> = None;

    for (idx, l) in lines.iter().enumerate() {
        let raw = &text[l.start..l.end];
        if !raw.contains('<') && !raw.contains("href") && !raw.contains("HREF") {
            continue;
        }
        for cap in a_re.captures_iter(raw) {
            let t = cap[1].trim();
            if !t.starts_with("http://") && !t.starts_with("https://") {
                refs.push(CrossRef {
                    source_doc: doc_path.to_string(),
                    source_line: l.line_no,
                    target: t.to_string(),
                    kind: "link".to_string(),
                });
            }
        }
        if let Some(cap) = h_re.captures(raw) {
            if let Some(pid) = current.take() {
                finalize_page_span(
                    pages,
                    pid,
                    l.start,
                    lines[idx.saturating_sub(1)].line_no,
                    text,
                );
            }
            let title = cap[2].trim().to_string();
            let pid = push_open_page(
                doc_path,
                pages,
                0,
                PageKind::HtmlSection,
                title,
                1,
                l.start,
                l.line_no,
            );
            current = Some(pid);
        }
    }
    if let Some(pid) = current {
        finalize_page_span(pages, pid, text.len(), lines.last().unwrap().line_no, text);
    }
}

/// Detect opening/closing CommonMark fenced code block marker (`>= 3` backticks or tildes).
fn update_md_fence(line: &str, open_fence: &mut Option<(u8, usize)>) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3 || (bytes[0] != b'`' && bytes[0] != b'~') {
        return false;
    }
    let ch = bytes[0];
    let run = bytes.iter().take_while(|&&b| b == ch).count();
    if run < 3 {
        return false;
    }
    match *open_fence {
        None => {
            // Backtick info strings cannot contain backticks per CommonMark.
            if ch == b'`' && bytes[run..].contains(&b'`') {
                return false;
            }
            *open_fence = Some((ch, run));
            false
        }
        Some((open_ch, open_len)) => {
            if ch == open_ch
                && run >= open_len
                && bytes[run..].iter().all(|b| b.is_ascii_whitespace())
            {
                *open_fence = None;
                true // just closed a fence
            } else {
                false
            }
        }
    }
}

/// If a leaf page exceeds `MAX_LEAF_SECTION_BYTES`, add child `ParagraphGroup` pages
/// split cleanly at blank-line boundaries outside Markdown fenced code blocks
/// (never mid-line, mid-sentence, or mid-code-fence).
fn subdivide_large_leaves(
    doc_path: &str,
    text: &str,
    lines: &[LineSpan],
    pages: &mut Vec<PageEntry>,
) {
    let lower = doc_path.to_ascii_lowercase();
    let is_markdown =
        lower.ends_with(".md") || lower.ends_with(".mdx") || lower.ends_with(".markdown");
    // Hard safety cap so a pathological unclosed 100 KiB fence still produces bounded pages.
    let hard_fence_cap = MAX_LEAF_SECTION_BYTES * 4;

    let initial_len = pages.len();
    for pid in 0..initial_len {
        let (is_leaf, b_start, b_end, depth, title) = {
            let p = &pages[pid];
            (
                p.children.is_empty(),
                p.byte_start as usize,
                p.byte_end as usize,
                p.depth,
                p.title.clone(),
            )
        };
        if !is_leaf || b_end.saturating_sub(b_start) <= MAX_LEAF_SECTION_BYTES {
            continue;
        }
        let first_line_idx = lines.partition_point(|l| l.start < b_start);
        let last_line_idx = lines.partition_point(|l| l.start < b_end);
        if last_line_idx <= first_line_idx + 2 {
            continue;
        }

        let mut grp_start_idx = first_line_idx;
        let mut grp_num = 1usize;
        let mut open_fence: Option<(u8, usize)> = None;

        for idx in first_line_idx..last_line_idx {
            let line_str = &text[lines[idx].start..lines[idx].end];
            let just_closed_fence = if is_markdown {
                update_md_fence(line_str, &mut open_fence)
            } else {
                false
            };
            let in_fence = open_fence.is_some();
            let cur_len = lines[idx]
                .end_with_nl
                .saturating_sub(lines[grp_start_idx].start);
            let is_blank = line_str.trim().is_empty();
            let is_last = idx + 1 == last_line_idx;
            let should_split = if is_last {
                true
            } else if in_fence {
                cur_len >= hard_fence_cap
            } else {
                (cur_len >= TARGET_PARA_GROUP_BYTES && (is_blank || just_closed_fence))
                    || cur_len >= MAX_LEAF_SECTION_BYTES
            };
            if should_split {
                let gs = lines[grp_start_idx].start;
                let ge = lines[idx].end_with_nl.min(b_end);
                if ge > gs {
                    let kind = if doc_path.ends_with(".log") {
                        PageKind::LogGroup
                    } else {
                        PageKind::ParagraphGroup
                    };
                    push_page(
                        doc_path,
                        pages,
                        pid as u32,
                        kind,
                        format!("{title} [part {grp_num}]"),
                        depth.saturating_add(1),
                        gs,
                        ge,
                        lines[grp_start_idx].line_no,
                        lines[idx].line_no,
                        text,
                    );
                    grp_num += 1;
                }
                grp_start_idx = idx + 1;
            }
        }
    }
}
