//! Optional `tree-sitter` AST parser for deeper symbol boundaries & call-graph `CrossRef` edges.
//!
//! Enabled via `--features tree-sitter`. Supported languages (Rust, Python, TypeScript/TSX,
//! JavaScript, Go) get AST-accurate nested methods, multi-line signatures, Rust `impl`/`macro_rules!`,
//! Python decorated defs/classes, TS/JS exports, and outgoing `import` + `call` edges.
//! Unsupported languages or parse failures fall back transparently to the built-in regex parser.

use std::collections::HashSet;

use tree_sitter::{Language, Node, Parser};

use crate::mmu::page_table::{CrossRef, PageEntry, PageKind};
use crate::mmu::parser::estimate_tokens;

const MAX_CALL_REFS_PER_DOC: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TsLang {
    Rust,
    Python,
    TypeScript,
    JavaScript,
    Go,
}

fn select_language(doc_path: &str, lang: &str) -> Option<(TsLang, Language)> {
    match lang {
        "rust" => Some((TsLang::Rust, tree_sitter_rust::LANGUAGE.into())),
        "python" => Some((TsLang::Python, tree_sitter_python::LANGUAGE.into())),
        "typescript" => {
            let lower = doc_path.to_ascii_lowercase();
            let grammar = if lower.ends_with(".tsx") {
                tree_sitter_typescript::LANGUAGE_TSX.into()
            } else {
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
            };
            Some((TsLang::TypeScript, grammar))
        }
        "javascript" => Some((TsLang::JavaScript, tree_sitter_javascript::LANGUAGE.into())),
        "go" => Some((TsLang::Go, tree_sitter_go::LANGUAGE.into())),
        _ => None,
    }
}

/// Attempt to parse `text` with `tree-sitter` for supported source languages.
/// Returns `true` when AST parsing succeeded and populated `pages`/`refs`; `false` to fall back.
pub fn try_parse_ast(
    doc_path: &str,
    lang: &str,
    text: &str,
    pages: &mut Vec<PageEntry>,
    refs: &mut Vec<CrossRef>,
) -> bool {
    let Some((ts_lang, grammar)) = select_language(doc_path, lang) else {
        return false;
    };

    let mut parser = Parser::new();
    if parser.set_language(&grammar).is_err() {
        return false;
    }
    let Some(tree) = parser.parse(text, None) else {
        return false;
    };

    let mut ctx = AstContext {
        doc_path,
        lang: ts_lang,
        text,
        pages,
        refs,
        seen_refs: HashSet::new(),
        call_count: 0,
    };
    ctx.walk_children(tree.root_node(), 0, 1);
    true
}

struct AstContext<'a> {
    doc_path: &'a str,
    lang: TsLang,
    text: &'a str,
    pages: &'a mut Vec<PageEntry>,
    refs: &'a mut Vec<CrossRef>,
    seen_refs: HashSet<(u32, &'static str, String)>,
    call_count: usize,
}

impl<'a> AstContext<'a> {
    fn slice(&self, node: Node<'_>) -> &'a str {
        let s = node.start_byte().min(self.text.len());
        let e = node.end_byte().min(self.text.len());
        if s <= e && self.text.is_char_boundary(s) && self.text.is_char_boundary(e) {
            &self.text[s..e]
        } else {
            ""
        }
    }

    fn compact_text(&self, node: Node<'_>, max_chars: usize) -> String {
        let collapsed: String = self
            .slice(node)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        collapsed.chars().take(max_chars).collect()
    }

    fn push_ref(&mut self, line: u32, kind: &'static str, target: String) {
        let clean = target.trim().to_string();
        if clean.is_empty() {
            return;
        }
        if kind == "call"
            && (self.call_count >= MAX_CALL_REFS_PER_DOC || is_noisy_callee(self.lang, &clean))
        {
            return;
        }
        if self.seen_refs.insert((line, kind, clean.clone())) {
            if kind == "call" {
                self.call_count += 1;
            }
            self.refs.push(CrossRef {
                source_doc: self.doc_path.to_string(),
                source_line: line,
                target: clean,
                kind: kind.to_string(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_ast_page(
        &mut self,
        parent_id: u32,
        depth: u8,
        kind: PageKind,
        title: String,
        start_byte: usize,
        end_byte: usize,
        line_start: u32,
        line_end: u32,
    ) -> u32 {
        let s = start_byte.min(self.text.len());
        let mut e = end_byte.min(self.text.len());
        // Include trailing line terminator cleanly when span ends at line end.
        let bytes = self.text.as_bytes();
        if e < bytes.len() && bytes[e] == b'\r' {
            e += 1;
        }
        if e < bytes.len() && bytes[e] == b'\n' {
            e += 1;
        }
        let slice = if s <= e && self.text.is_char_boundary(s) && self.text.is_char_boundary(e) {
            &self.text[s..e]
        } else {
            ""
        };
        let local_id = self.pages.len() as u32;
        self.pages.push(PageEntry {
            local_id,
            addr: format!("{}#p{}", self.doc_path, local_id),
            kind,
            title,
            depth,
            parent: Some(parent_id),
            children: Vec::new(),
            byte_start: s as u32,
            byte_end: e as u32,
            line_start,
            line_end: line_end.max(line_start),
            est_tokens: estimate_tokens(slice),
            head_hint: make_ast_head_hint(slice),
        });
        if let Some(parent) = self.pages.get_mut(parent_id as usize) {
            parent.children.push(local_id);
        }
        local_id
    }

    fn walk_children(&mut self, node: Node<'_>, parent_id: u32, depth: u8) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(child, parent_id, depth);
        }
    }

    fn visit(&mut self, node: Node<'_>, parent_id: u32, depth: u8) {
        match self.lang {
            TsLang::Rust => self.visit_rust(node, parent_id, depth),
            TsLang::Python => self.visit_python(node, parent_id, depth),
            TsLang::TypeScript | TsLang::JavaScript => self.visit_js_ts(node, parent_id, depth),
            TsLang::Go => self.visit_go(node, parent_id, depth),
        }
    }

    fn visit_rust(&mut self, node: Node<'_>, parent_id: u32, depth: u8) {
        match node.kind() {
            "use_declaration" => {
                let raw = self.slice(node);
                let stripped = raw
                    .trim()
                    .trim_start_matches("pub")
                    .trim_start_matches(|c: char| c == '(' || c == ')' || c.is_whitespace());
                let body = stripped
                    .strip_prefix("use ")
                    .or_else(|| raw.find("use ").map(|i| &raw[i + 4..]))
                    .unwrap_or("")
                    .trim_end_matches(';')
                    .trim();
                for target in expand_rust_use(body) {
                    self.push_ref(node.start_position().row as u32 + 1, "import", target);
                }
                return;
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(callee) = extract_rust_callee(self, func) {
                        self.push_ref(node.start_position().row as u32 + 1, "call", callee);
                    }
                }
                self.walk_children(node, parent_id, depth);
                return;
            }
            "function_item" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("anonymous");
                let (s_byte, l_start) = rust_span_with_leading_attrs(node);
                let l_end = node_end_line(node);
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Function,
                    format!("fn {name}"),
                    s_byte,
                    node.end_byte(),
                    l_start,
                    l_end,
                );
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                return;
            }
            "macro_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("macro");
                let (s_byte, l_start) = rust_span_with_leading_attrs(node);
                let l_end = node_end_line(node);
                self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Function,
                    format!("macro {name}"),
                    s_byte,
                    node.end_byte(),
                    l_start,
                    l_end,
                );
                return;
            }
            "struct_item" | "enum_item" => {
                let is_struct = node.kind() == "struct_item";
                let kw = if is_struct { "struct" } else { "enum" };
                let kind = if is_struct {
                    PageKind::Struct
                } else {
                    PageKind::Enum
                };
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("anonymous");
                let (s_byte, l_start) = rust_span_with_leading_attrs(node);
                let l_end = node_end_line(node);
                self.push_ast_page(
                    parent_id,
                    depth,
                    kind,
                    format!("{kw} {name}"),
                    s_byte,
                    node.end_byte(),
                    l_start,
                    l_end,
                );
                return;
            }
            "trait_item" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("anonymous");
                let (s_byte, l_start) = rust_span_with_leading_attrs(node);
                let l_end = node_end_line(node);
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Trait,
                    format!("trait {name}"),
                    s_byte,
                    node.end_byte(),
                    l_start,
                    l_end,
                );
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                return;
            }
            "impl_item" => {
                let tr = node
                    .child_by_field_name("trait")
                    .map(|n| self.compact_text(n, 48));
                let ty = node
                    .child_by_field_name("type")
                    .map(|n| self.compact_text(n, 64))
                    .unwrap_or_default();
                let title = match tr {
                    Some(tr_name) if !tr_name.is_empty() && !ty.is_empty() => {
                        format!("impl {tr_name} for {ty}")
                    }
                    _ if !ty.is_empty() => format!("impl {ty}"),
                    _ => "impl".to_string(),
                };
                let (s_byte, l_start) = rust_span_with_leading_attrs(node);
                let l_end = node_end_line(node);
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Impl,
                    title,
                    s_byte,
                    node.end_byte(),
                    l_start,
                    l_end,
                );
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                return;
            }
            "mod_item" => {
                // Only emit a page for inline `mod foo { ... }` blocks, not `mod foo;` declarations.
                if let Some(body) = node.child_by_field_name("body") {
                    let name = node
                        .child_by_field_name("name")
                        .map(|n| self.slice(n).trim())
                        .unwrap_or("mod");
                    let (s_byte, l_start) = rust_span_with_leading_attrs(node);
                    let l_end = node_end_line(node);
                    let pid = self.push_ast_page(
                        parent_id,
                        depth,
                        PageKind::Module,
                        format!("mod {name}"),
                        s_byte,
                        node.end_byte(),
                        l_start,
                        l_end,
                    );
                    self.walk_children(body, pid, depth.saturating_add(1));
                    return;
                }
            }
            _ => {}
        }
        self.walk_children(node, parent_id, depth);
    }

    fn visit_python(&mut self, node: Node<'_>, parent_id: u32, depth: u8) {
        match node.kind() {
            "import_statement" => {
                let line = node.start_position().row as u32 + 1;
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "dotted_name" {
                        self.push_ref(line, "import", self.slice(ch).to_string());
                    } else if ch.kind() == "aliased_import" {
                        if let Some(name) = ch.child_by_field_name("name") {
                            self.push_ref(line, "import", self.slice(name).to_string());
                        }
                    }
                }
                return;
            }
            "import_from_statement" => {
                let line = node.start_position().row as u32 + 1;
                if let Some(module) = node.child_by_field_name("module_name") {
                    self.push_ref(line, "import", self.slice(module).to_string());
                }
                return;
            }
            "call" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(callee) = extract_python_callee(self, func) {
                        self.push_ref(node.start_position().row as u32 + 1, "call", callee);
                    }
                }
                self.walk_children(node, parent_id, depth);
                return;
            }
            "decorated_definition" => {
                if let Some(def) = node.child_by_field_name("definition") {
                    self.emit_python_def(
                        def,
                        node.start_byte(),
                        node.start_position().row as u32 + 1,
                        node.end_byte(),
                        node_end_line(node),
                        parent_id,
                        depth,
                    );
                    return;
                }
            }
            "class_definition" | "function_definition" => {
                self.emit_python_def(
                    node,
                    node.start_byte(),
                    node.start_position().row as u32 + 1,
                    node.end_byte(),
                    node_end_line(node),
                    parent_id,
                    depth,
                );
                return;
            }
            _ => {}
        }
        self.walk_children(node, parent_id, depth);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_python_def(
        &mut self,
        def_node: Node<'_>,
        start_byte: usize,
        line_start: u32,
        end_byte: usize,
        line_end: u32,
        parent_id: u32,
        depth: u8,
    ) {
        let is_class = def_node.kind() == "class_definition";
        let kw = if is_class { "class" } else { "def" };
        let kind = if is_class {
            PageKind::Class
        } else {
            PageKind::Function
        };
        let name = def_node
            .child_by_field_name("name")
            .map(|n| self.slice(n).trim())
            .unwrap_or("anonymous");
        let pid = self.push_ast_page(
            parent_id,
            depth,
            kind,
            format!("{kw} {name}"),
            start_byte,
            end_byte,
            line_start,
            line_end,
        );
        if let Some(body) = def_node.child_by_field_name("body") {
            self.walk_children(body, pid, depth.saturating_add(1));
        }
    }

    fn visit_js_ts(&mut self, node: Node<'_>, parent_id: u32, depth: u8) {
        match node.kind() {
            "import_statement" => {
                if let Some(src) = node.child_by_field_name("source") {
                    let target = unquote(self.slice(src));
                    self.push_ref(node.start_position().row as u32 + 1, "import", target);
                }
                return;
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(callee) = extract_js_callee(self, func) {
                        self.push_ref(node.start_position().row as u32 + 1, "call", callee);
                    }
                }
                self.walk_children(node, parent_id, depth);
                return;
            }
            "export_statement" => {
                if let Some(decl) = node.child_by_field_name("declaration") {
                    if self.emit_js_ts_decl(
                        decl,
                        node.start_byte(),
                        node.start_position().row as u32 + 1,
                        node.end_byte(),
                        node_end_line(node),
                        parent_id,
                        depth,
                    ) {
                        return;
                    }
                }
            }
            "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "lexical_declaration"
            | "variable_declaration" => {
                if self.emit_js_ts_decl(
                    node,
                    node.start_byte(),
                    node.start_position().row as u32 + 1,
                    node.end_byte(),
                    node_end_line(node),
                    parent_id,
                    depth,
                ) {
                    return;
                }
            }
            "method_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("method");
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Function,
                    format!("fn {name}"),
                    node.start_byte(),
                    node.end_byte(),
                    node.start_position().row as u32 + 1,
                    node_end_line(node),
                );
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                return;
            }
            _ => {}
        }
        self.walk_children(node, parent_id, depth);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_js_ts_decl(
        &mut self,
        decl: Node<'_>,
        start_byte: usize,
        line_start: u32,
        end_byte: usize,
        line_end: u32,
        parent_id: u32,
        depth: u8,
    ) -> bool {
        match decl.kind() {
            "function_declaration" | "generator_function_declaration" => {
                let name = decl
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("anonymous");
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Function,
                    format!("fn {name}"),
                    start_byte,
                    end_byte,
                    line_start,
                    line_end,
                );
                if let Some(body) = decl.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                true
            }
            "class_declaration" | "abstract_class_declaration" => {
                let name = decl
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("anonymous");
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Class,
                    format!("class {name}"),
                    start_byte,
                    end_byte,
                    line_start,
                    line_end,
                );
                if let Some(body) = decl.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                true
            }
            "interface_declaration" => {
                let name = decl
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("interface");
                self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Interface,
                    format!("interface {name}"),
                    start_byte,
                    end_byte,
                    line_start,
                    line_end,
                );
                true
            }
            "type_alias_declaration" => {
                let name = decl
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("type");
                self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Struct,
                    format!("type {name}"),
                    start_byte,
                    end_byte,
                    line_start,
                    line_end,
                );
                true
            }
            "enum_declaration" => {
                let name = decl
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("enum");
                self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Enum,
                    format!("enum {name}"),
                    start_byte,
                    end_byte,
                    line_start,
                    line_end,
                );
                true
            }
            "lexical_declaration" | "variable_declaration" => {
                // Only promote top-level or nested arrow/function bindings (`const foo = (...) => { ... }`).
                let mut matched = false;
                let mut cursor = decl.walk();
                for ch in decl.children(&mut cursor) {
                    if ch.kind() == "variable_declarator" {
                        let Some(val) = ch.child_by_field_name("value") else {
                            continue;
                        };
                        if matches!(
                            val.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        ) {
                            let name = ch
                                .child_by_field_name("name")
                                .map(|n| self.slice(n).trim())
                                .unwrap_or("anonymous");
                            let pid = self.push_ast_page(
                                parent_id,
                                depth,
                                PageKind::Function,
                                format!("fn {name}"),
                                start_byte,
                                end_byte,
                                line_start,
                                line_end,
                            );
                            if let Some(body) = val.child_by_field_name("body") {
                                self.walk_children(body, pid, depth.saturating_add(1));
                            }
                            matched = true;
                        }
                    }
                }
                matched
            }
            _ => false,
        }
    }

    fn visit_go(&mut self, node: Node<'_>, parent_id: u32, depth: u8) {
        match node.kind() {
            "import_spec" => {
                if let Some(path) = node.child_by_field_name("path") {
                    let target = unquote(self.slice(path));
                    self.push_ref(node.start_position().row as u32 + 1, "import", target);
                }
                return;
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(callee) = extract_go_callee(self, func) {
                        self.push_ref(node.start_position().row as u32 + 1, "call", callee);
                    }
                }
                self.walk_children(node, parent_id, depth);
                return;
            }
            "function_declaration" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("func");
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Function,
                    format!("func {name}"),
                    node.start_byte(),
                    node.end_byte(),
                    node.start_position().row as u32 + 1,
                    node_end_line(node),
                );
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                return;
            }
            "method_declaration" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.slice(n).trim())
                    .unwrap_or("method");
                let recv = node
                    .child_by_field_name("receiver")
                    .map(|n| self.compact_text(n, 40))
                    .unwrap_or_default();
                let title = if recv.is_empty() {
                    format!("func {name}")
                } else {
                    format!("func {recv} {name}")
                };
                let pid = self.push_ast_page(
                    parent_id,
                    depth,
                    PageKind::Function,
                    title,
                    node.start_byte(),
                    node.end_byte(),
                    node.start_position().row as u32 + 1,
                    node_end_line(node),
                );
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk_children(body, pid, depth.saturating_add(1));
                }
                return;
            }
            "type_declaration" => {
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    if ch.kind() == "type_spec" {
                        let name = ch
                            .child_by_field_name("name")
                            .map(|n| self.slice(n).trim())
                            .unwrap_or("type");
                        let (kind, kw) = match ch.child_by_field_name("type").map(|n| n.kind()) {
                            Some("struct_type") => (PageKind::Struct, "struct"),
                            Some("interface_type") => (PageKind::Interface, "interface"),
                            _ => (PageKind::Struct, "type"),
                        };
                        self.push_ast_page(
                            parent_id,
                            depth,
                            kind,
                            format!("{kw} {name}"),
                            node.start_byte(),
                            node.end_byte(),
                            node.start_position().row as u32 + 1,
                            node_end_line(node),
                        );
                    }
                }
                return;
            }
            _ => {}
        }
        self.walk_children(node, parent_id, depth);
    }
}

fn node_end_line(node: Node<'_>) -> u32 {
    let start_row = node.start_position().row as u32 + 1;
    let end = node.end_position();
    let end_row = if end.column == 0 && end.row > node.start_position().row {
        end.row as u32
    } else {
        end.row as u32 + 1
    };
    end_row.max(start_row)
}

/// Include contiguous preceding `#[...]` Rust attribute items attached to a symbol.
fn rust_span_with_leading_attrs(node: Node<'_>) -> (usize, u32) {
    let mut start_byte = node.start_byte();
    let mut start_row = node.start_position().row;
    let mut cur = node;
    while let Some(prev) = cur.prev_sibling() {
        if prev.kind() == "attribute_item" && prev.end_position().row + 1 >= start_row {
            start_byte = prev.start_byte();
            start_row = prev.start_position().row;
            cur = prev;
        } else {
            break;
        }
    }
    (start_byte, start_row as u32 + 1)
}

fn make_ast_head_hint(slice: &str) -> String {
    for line in slice.lines() {
        let t = line.trim();
        if !t.is_empty() && !t.starts_with("//") && !t.starts_with('#') {
            return t.chars().take(100).collect();
        }
    }
    slice
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().chars().take(100).collect())
        .unwrap_or_default()
}

fn unquote(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .to_string()
}

/// Expand simple Rust `use foo::bar::{A, B}` into clean module/item reference paths.
fn expand_rust_use(body: &str) -> Vec<String> {
    let body = body.trim();
    if body.is_empty() {
        return Vec::new();
    }
    if let Some(brace_pos) = body.find('{') {
        let prefix = body[..brace_pos].trim().trim_end_matches("::");
        let inner = body[brace_pos + 1..].trim_end_matches('}').trim();
        let mut out = Vec::new();
        for part in inner.split(',') {
            let item = part.split(" as ").next().unwrap_or("").trim();
            if item.is_empty() || item == "self" || item == "*" || item.contains('{') {
                continue;
            }
            if prefix.is_empty() {
                out.push(item.to_string());
            } else {
                out.push(format!("{prefix}::{item}"));
            }
        }
        if out.is_empty() && !prefix.is_empty() {
            out.push(prefix.to_string());
        }
        out
    } else {
        let target = body.split(" as ").next().unwrap_or(body).trim();
        if target.is_empty() {
            Vec::new()
        } else {
            vec![target.to_string()]
        }
    }
}

fn extract_rust_callee(ctx: &AstContext<'_>, func: Node<'_>) -> Option<String> {
    match func.kind() {
        "identifier" | "scoped_identifier" => Some(ctx.compact_text(func, 80)),
        "field_expression" => func
            .child_by_field_name("field")
            .map(|f| ctx.slice(f).trim().to_string()),
        "generic_function" => func
            .child_by_field_name("function")
            .and_then(|f| extract_rust_callee(ctx, f)),
        _ => None,
    }
}

fn extract_python_callee(ctx: &AstContext<'_>, func: Node<'_>) -> Option<String> {
    match func.kind() {
        "identifier" => Some(ctx.slice(func).trim().to_string()),
        "attribute" => {
            let attr = func
                .child_by_field_name("attribute")
                .map(|a| ctx.slice(a).trim())?;
            if let Some(obj) = func.child_by_field_name("object") {
                if obj.kind() == "identifier" {
                    let obj_s = ctx.slice(obj).trim();
                    if obj_s != "self" && obj_s != "cls" {
                        return Some(format!("{obj_s}.{attr}"));
                    }
                }
            }
            Some(attr.to_string())
        }
        _ => None,
    }
}

fn extract_js_callee(ctx: &AstContext<'_>, func: Node<'_>) -> Option<String> {
    match func.kind() {
        "identifier" => Some(ctx.slice(func).trim().to_string()),
        "member_expression" => {
            let prop = func
                .child_by_field_name("property")
                .map(|p| ctx.slice(p).trim())?;
            if let Some(obj) = func.child_by_field_name("object") {
                if obj.kind() == "identifier" {
                    let obj_s = ctx.slice(obj).trim();
                    if obj_s != "this" {
                        return Some(format!("{obj_s}.{prop}"));
                    }
                }
            }
            Some(prop.to_string())
        }
        _ => None,
    }
}

fn extract_go_callee(ctx: &AstContext<'_>, func: Node<'_>) -> Option<String> {
    match func.kind() {
        "identifier" => Some(ctx.slice(func).trim().to_string()),
        "selector_expression" => {
            let field = func
                .child_by_field_name("field")
                .map(|f| ctx.slice(f).trim())?;
            if let Some(op) = func.child_by_field_name("operand") {
                if op.kind() == "identifier" {
                    return Some(format!("{}.{field}", ctx.slice(op).trim()));
                }
            }
            Some(field.to_string())
        }
        _ => None,
    }
}

fn is_noisy_callee(lang: TsLang, target: &str) -> bool {
    let leaf = target
        .rsplit("::")
        .next()
        .unwrap_or(target)
        .rsplit('.')
        .next()
        .unwrap_or(target);
    if leaf.len() < 3 {
        return true;
    }
    match lang {
        TsLang::Rust => matches!(
            leaf,
            "unwrap"
                | "expect"
                | "clone"
                | "to_string"
                | "to_owned"
                | "as_str"
                | "as_bytes"
                | "as_ref"
                | "as_mut"
                | "len"
                | "is_empty"
                | "push"
                | "pop"
                | "iter"
                | "into_iter"
                | "collect"
                | "map"
                | "filter"
                | "filter_map"
                | "and_then"
                | "unwrap_or"
                | "unwrap_or_else"
                | "unwrap_or_default"
                | "into"
                | "from"
                | "default"
                | "insert"
                | "get"
                | "contains"
                | "extend"
                | "sort"
                | "dedup"
                | "trim"
                | "split"
                | "starts_with"
                | "ends_with"
                | "min"
                | "max"
                | "saturating_add"
                | "saturating_sub"
                | "lock"
                | "ok"
                | "err"
                | "some"
                | "none"
                | "new"
        ),
        TsLang::Python => matches!(
            leaf,
            "len"
                | "str"
                | "int"
                | "float"
                | "bool"
                | "list"
                | "dict"
                | "set"
                | "tuple"
                | "print"
                | "range"
                | "enumerate"
                | "zip"
                | "min"
                | "max"
                | "sum"
                | "any"
                | "all"
                | "sorted"
                | "isinstance"
                | "type"
                | "super"
                | "open"
                | "repr"
                | "getattr"
                | "hasattr"
                | "setattr"
                | "append"
                | "extend"
                | "strip"
                | "split"
                | "join"
                | "get"
                | "items"
                | "keys"
                | "values"
                | "format"
        ),
        TsLang::TypeScript | TsLang::JavaScript => {
            target.starts_with("console.")
                || matches!(
                    leaf,
                    "push"
                        | "pop"
                        | "map"
                        | "filter"
                        | "forEach"
                        | "reduce"
                        | "slice"
                        | "splice"
                        | "join"
                        | "split"
                        | "trim"
                        | "toString"
                        | "keys"
                        | "values"
                        | "entries"
                        | "includes"
                        | "indexOf"
                        | "startsWith"
                        | "endsWith"
                        | "replace"
                        | "match"
                        | "parse"
                        | "stringify"
                        | "setTimeout"
                        | "clearTimeout"
                        | "resolve"
                        | "reject"
                        | "then"
                        | "catch"
                )
        }
        TsLang::Go => {
            target.starts_with("fmt.")
                || matches!(
                    leaf,
                    "len"
                        | "cap"
                        | "make"
                        | "new"
                        | "append"
                        | "copy"
                        | "delete"
                        | "close"
                        | "panic"
                        | "recover"
                        | "min"
                        | "max"
                )
        }
    }
}
