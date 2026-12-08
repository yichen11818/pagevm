//! Zero-dependency layout-preserving `.docx` extractor (pure Rust ZIP + `flate2` DEFLATE +
//! WordprocessingML XML → Markdown) and optional `pdftotext` bridge for `.pdf` files.
//!
//! Enabled explicitly via `--extract-docs` (`IndexOptions::extract_docs = true`) so default
//! raw-byte SHA-256 lossless indexing remains untouched.

use std::io::Read;
use std::path::Path;
use std::process::Command;

use crc32fast::Hasher as Crc32;
use flate2::read::DeflateDecoder;

use crate::error::{PageVmError, Result};

const EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
const CD_SIG: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
const LFH_SIG: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
/// Maximum uncompressed `word/document.xml` size (zip-bomb guard: 64 MiB).
const DEFAULT_MAX_XML_BYTES: usize = 64 * 1024 * 1024;

#[inline]
fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// Extract a single file entry from a standard ZIP archive (supports `store=0` and `deflate=8`)
/// with CRC32 verification and strict uncompressed-size zip-bomb protection.
pub fn extract_zip_entry(zip: &[u8], target: &str, max_uncompressed: usize) -> Result<Vec<u8>> {
    if zip.len() < 22 {
        return Err(PageVmError::Format("truncated ZIP/DOCX archive".into()));
    }
    let min_eocd = zip.len().saturating_sub(22 + 65_535);
    let mut eocd_off = None;
    let mut i = zip.len() - 22;
    loop {
        if zip[i..i + 4] == EOCD_SIG {
            let comment_len = read_u16_le(zip, i + 20).unwrap_or(0) as usize;
            if i + 22 + comment_len == zip.len() {
                eocd_off = Some(i);
                break;
            }
        }
        if i == min_eocd {
            break;
        }
        i -= 1;
    }
    let eocd = eocd_off.ok_or_else(|| PageVmError::Format("missing ZIP EOCD record".into()))?;
    let cd_count = read_u16_le(zip, eocd + 10)
        .ok_or_else(|| PageVmError::Format("corrupt ZIP EOCD".into()))? as usize;
    let cd_size = read_u32_le(zip, eocd + 12)
        .ok_or_else(|| PageVmError::Format("corrupt ZIP EOCD".into()))? as usize;
    let cd_offset = read_u32_le(zip, eocd + 16)
        .ok_or_else(|| PageVmError::Format("corrupt ZIP EOCD".into()))?
        as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| PageVmError::Format("ZIP central directory overflow".into()))?;
    if cd_end > zip.len() {
        return Err(PageVmError::Format(
            "ZIP central directory out of bounds".into(),
        ));
    }

    let mut pos = cd_offset;
    for _ in 0..cd_count {
        if pos + 46 > cd_end || zip[pos..pos + 4] != CD_SIG {
            return Err(PageVmError::Format(
                "invalid ZIP central directory entry".into(),
            ));
        }
        let method = read_u16_le(zip, pos + 10).unwrap();
        let expected_crc = read_u32_le(zip, pos + 16).unwrap();
        let comp_size = read_u32_le(zip, pos + 20).unwrap() as usize;
        let uncomp_size = read_u32_le(zip, pos + 24).unwrap() as usize;
        let name_len = read_u16_le(zip, pos + 28).unwrap() as usize;
        let extra_len = read_u16_le(zip, pos + 30).unwrap() as usize;
        let comment_len = read_u16_le(zip, pos + 32).unwrap() as usize;
        let local_off = read_u32_le(zip, pos + 42).unwrap() as usize;

        let name_end = pos + 46 + name_len;
        if name_end > cd_end {
            return Err(PageVmError::Format("truncated ZIP entry filename".into()));
        }
        let name = std::str::from_utf8(&zip[pos + 46..name_end])
            .unwrap_or("")
            .trim_start_matches("./");
        pos = name_end + extra_len + comment_len;

        if name != target {
            continue;
        }
        if uncomp_size > max_uncompressed {
            return Err(PageVmError::Format(format!(
                "ZIP entry '{target}' exceeds uncompressed safety limit ({uncomp_size} > {max_uncompressed})"
            )));
        }
        if local_off + 30 > zip.len() || zip[local_off..local_off + 4] != LFH_SIG {
            return Err(PageVmError::Format("invalid ZIP local file header".into()));
        }
        let l_name_len = read_u16_le(zip, local_off + 26).unwrap() as usize;
        let l_extra_len = read_u16_le(zip, local_off + 28).unwrap() as usize;
        let data_start = local_off
            .checked_add(30)
            .and_then(|v| v.checked_add(l_name_len))
            .and_then(|v| v.checked_add(l_extra_len))
            .ok_or_else(|| PageVmError::Format("ZIP local header overflow".into()))?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| PageVmError::Format("ZIP entry data overflow".into()))?;
        if data_end > zip.len() {
            return Err(PageVmError::Format("truncated ZIP entry payload".into()));
        }
        let raw_payload = &zip[data_start..data_end];
        let out = match method {
            0 => {
                if raw_payload.len() > max_uncompressed {
                    return Err(PageVmError::Format(
                        "stored ZIP entry exceeds safety limit".into(),
                    ));
                }
                raw_payload.to_vec()
            }
            8 => {
                let mut dec = DeflateDecoder::new(raw_payload).take((max_uncompressed + 1) as u64);
                let mut buf = Vec::with_capacity(uncomp_size.min(1024 * 1024));
                dec.read_to_end(&mut buf)?;
                if buf.len() > max_uncompressed {
                    return Err(PageVmError::Format(format!(
                        "deflated ZIP entry '{target}' exceeded safety limit (possible zip bomb)"
                    )));
                }
                buf
            }
            other => {
                return Err(PageVmError::Format(format!(
                    "unsupported ZIP compression method {other}"
                )));
            }
        };
        let mut crc = Crc32::new();
        crc.update(&out);
        let actual_crc = crc.finalize();
        if actual_crc != expected_crc {
            return Err(PageVmError::ChecksumMismatch {
                expected: expected_crc,
                actual: actual_crc,
            });
        }
        return Ok(out);
    }

    Err(PageVmError::NotFound(format!(
        "ZIP entry '{target}' not found"
    )))
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = bytes[i + 1..].iter().position(|&b| b == b';') {
                let semi = i + 1 + semi_rel;
                let ent = &input[i + 1..semi];
                let decoded = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    s if s.starts_with("#x") || s.starts_with("#X") => {
                        u32::from_str_radix(&s[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = semi + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_attr<'a>(tag_inner: &'a str, attr_name: &str) -> Option<&'a str> {
    let bytes = tag_inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && bytes[i] != b'='
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &tag_inner[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            i += 1;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let val = &tag_inner[val_start..i];
        if i < bytes.len() {
            i += 1;
        }
        if name == attr_name || name.ends_with(&format!(":{attr_name}")) {
            return Some(val);
        }
    }
    None
}

fn heading_level_from_style(style: &str) -> Option<usize> {
    let s = style.trim();
    let lower = s.to_ascii_lowercase();
    if lower == "title" {
        return Some(1);
    }
    if lower == "subtitle" {
        return Some(2);
    }
    for prefix in ["heading", "toc", "标题"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits = rest.trim_start_matches([' ', '-', '_']);
            if let Ok(n) = digits.parse::<usize>() {
                if (1..=6).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn tag_local_name(raw_name: &str) -> &str {
    raw_name
        .rsplit_once(':')
        .map(|(_, n)| n)
        .unwrap_or(raw_name)
}

/// Convert WordprocessingML (`word/document.xml`) into clean, heading- & table-preserving Markdown.
pub fn docx_xml_to_markdown(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() / 4);
    let bytes = xml.as_bytes();
    let mut i = 0usize;

    let mut in_p = false;
    let mut in_t = false;
    let mut in_del = false;
    let mut p_heading: Option<usize> = None;
    let mut p_is_list = false;
    let mut p_buf = String::new();

    let mut tbl_depth = 0usize;
    let mut in_tc = false;
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell_paras: Vec<String> = Vec::new();
    let mut cur_table: Vec<Vec<String>> = Vec::new();

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Skip XML comments and CDATA cleanly
            if xml[i..].starts_with("<!--") {
                if let Some(end) = xml[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            if xml[i..].starts_with("<![CDATA[") {
                if let Some(end) = xml[i + 9..].find("]]>") {
                    if in_t && !in_del {
                        p_buf.push_str(&xml[i + 9..i + 9 + end]);
                    }
                    i = i + 9 + end + 3;
                    continue;
                }
                break;
            }
            let Some(gt_rel) = bytes[i + 1..].iter().position(|&b| b == b'>') else {
                break;
            };
            let gt = i + 1 + gt_rel;
            let inner = xml[i + 1..gt].trim();
            i = gt + 1;

            if inner.is_empty() || inner.starts_with('?') || inner.starts_with('!') {
                continue;
            }
            let is_close = inner.starts_with('/');
            let is_self_close = !is_close && inner.ends_with('/');
            let body = inner.trim_start_matches('/').trim_end_matches('/').trim();
            let raw_name = body.split_whitespace().next().unwrap_or("");
            let attrs = body.get(raw_name.len()..).unwrap_or("");
            let local = tag_local_name(raw_name);

            if is_close {
                match local {
                    "t" => in_t = false,
                    "del" | "delText" => in_del = false,
                    "p" if in_p => {
                        in_p = false;
                        let text = p_buf.trim().to_string();
                        if in_tc && tbl_depth == 1 {
                            if !text.is_empty() {
                                cur_cell_paras.push(text.replace('\n', " "));
                            }
                        } else if !text.is_empty() {
                            if let Some(lvl) = p_heading {
                                for _ in 0..lvl {
                                    out.push('#');
                                }
                                out.push(' ');
                                out.push_str(&text.replace('\n', " "));
                                out.push_str("\n\n");
                            } else if p_is_list {
                                out.push_str("- ");
                                out.push_str(&text);
                                out.push('\n');
                            } else {
                                out.push_str(&text);
                                out.push_str("\n\n");
                            }
                        }
                        p_buf.clear();
                        p_heading = None;
                        p_is_list = false;
                    }
                    "tc" if tbl_depth == 1 => {
                        in_tc = false;
                        let cell = cur_cell_paras.join("<br>").replace('|', "\\|");
                        cur_row.push(cell);
                        cur_cell_paras.clear();
                    }
                    "tr" if tbl_depth == 1 => {
                        if !cur_row.is_empty() {
                            cur_table.push(std::mem::take(&mut cur_row));
                        }
                    }
                    "tbl" if tbl_depth > 0 => {
                        if tbl_depth == 1 && !cur_table.is_empty() {
                            flush_markdown_table(&cur_table, &mut out);
                            cur_table.clear();
                        }
                        tbl_depth -= 1;
                    }
                    _ => {}
                }
            } else {
                match local {
                    "tbl" if !is_self_close => {
                        tbl_depth += 1;
                    }
                    "tr" if tbl_depth == 1 && !is_self_close => {
                        cur_row.clear();
                    }
                    "tc" if tbl_depth == 1 && !is_self_close => {
                        in_tc = true;
                        cur_cell_paras.clear();
                    }
                    "p" if !is_self_close => {
                        in_p = true;
                        p_buf.clear();
                        p_heading = None;
                        p_is_list = false;
                    }
                    "pStyle" if in_p => {
                        if let Some(val) = extract_attr(attrs, "val") {
                            p_heading = heading_level_from_style(val);
                        }
                    }
                    "numPr" if in_p => {
                        p_is_list = true;
                    }
                    "del" | "delText" if !is_self_close => {
                        in_del = true;
                    }
                    "t" if in_p && !is_self_close => {
                        in_t = true;
                    }
                    "tab" if in_p && !in_del => {
                        p_buf.push('\t');
                    }
                    "br" | "cr" if in_p && !in_del => {
                        p_buf.push('\n');
                    }
                    _ => {}
                }
            }
        } else {
            let next_lt = bytes[i..]
                .iter()
                .position(|&b| b == b'<')
                .map(|r| i + r)
                .unwrap_or(bytes.len());
            if in_t && !in_del {
                p_buf.push_str(&decode_xml_entities(&xml[i..next_lt]));
            }
            i = next_lt;
        }
    }

    // Normalize trailing whitespace to a single trailing newline.
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

fn flush_markdown_table(rows: &[Vec<String>], out: &mut String) {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if cols == 0 {
        return;
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    let write_row = |r: &[String], dst: &mut String| {
        dst.push('|');
        for c in 0..cols {
            dst.push(' ');
            if let Some(cell) = r.get(c) {
                dst.push_str(cell.trim());
            }
            dst.push_str(" |");
        }
        dst.push('\n');
    };
    write_row(&rows[0], out);
    out.push('|');
    for _ in 0..cols {
        out.push_str(" --- |");
    }
    out.push('\n');
    for r in &rows[1..] {
        write_row(r, out);
    }
    out.push('\n');
}

/// Extract a `.docx` file's bytes into layout-preserving Markdown (`# Headings`, lists, GFM tables).
pub fn extract_docx_to_markdown(docx_bytes: &[u8]) -> Result<String> {
    let xml_bytes = extract_zip_entry(docx_bytes, "word/document.xml", DEFAULT_MAX_XML_BYTES)?;
    let xml = std::str::from_utf8(&xml_bytes)
        .map_err(|_| PageVmError::Format("word/document.xml is not valid UTF-8".into()))?;
    Ok(docx_xml_to_markdown(xml))
}

/// Optional external `pdftotext` bridge for `.pdf` files when `--extract-docs` is requested.
/// Returns `Ok(None)` cleanly if `pdftotext` is not installed on `PATH`.
pub fn extract_pdf_via_pdftotext(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let out = Command::new("pdftotext")
        .arg("-layout")
        .arg("-enc")
        .arg("UTF-8")
        .arg(path)
        .arg("-")
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() || out.stdout.len() > max_bytes {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let cleaned = text.replace('\x0c', "\n\n---\n\n");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("{trimmed}\n").into_bytes())
    }
}
