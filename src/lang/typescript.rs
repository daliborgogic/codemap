use crate::lang::{header_before_body, node_text, normalize_signature, ExtractedEdge, ExtractedSymbol, ExtractionResult, LanguageExtractor};
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub struct TypeScriptExtractor;

impl LanguageExtractor for TypeScriptExtractor {
    fn language_name(&self) -> &'static str {
        "typescript"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"]
    }

    fn extract(&self, source: &str, ext: &str) -> Result<ExtractionResult> {
        let is_ts = matches!(ext, "ts" | "tsx" | "mts" | "cts");
        let is_tsx = matches!(ext, "tsx" | "jsx");
        extract_script_with_offset(source, is_ts, is_tsx, 0)
    }
}

/// Parses TS/TSX/JS/JSX source and shifts all symbol line numbers by `line_offset`.
/// Reused directly by `vue_html.rs` for `<script>` / `<script setup>` blocks.
pub fn extract_script_with_offset(
    source: &str,
    is_ts: bool,
    is_tsx: bool,
    line_offset: usize,
) -> Result<ExtractionResult> {
    let mut parser = Parser::new();
    let lang = match (is_ts, is_tsx) {
        (true, true) => tree_sitter_typescript::LANGUAGE_TSX.into(),
        (true, false) => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        (false, _) => tree_sitter_javascript::LANGUAGE.into(),
    };
    parser
        .set_language(&lang)
        .map_err(|e| anyhow!("failed to set TS/JS language: {e}"))?;

    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("failed to parse TS/JS source"))?;
    let root = tree.root_node();

    let mut ctx = TsCtx {
        source,
        line_offset,
        symbols: Vec::new(),
        edges: Vec::new(),
        // local identifier -> (module_specifier, original_or_namespace_name)
        imports: HashMap::new(),
        local_defs: HashSet::new(),
    };

    // Pass 1: collect imports and top-level declarations/exports.
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        ctx.collect_imports_and_decls(child, false);
    }

    // Build set of locally declared symbol names for conservative same-file attribution.
    for sym in &ctx.symbols {
        ctx.local_defs.insert(sym.name.clone());
    }

    // Pass 2: collect calls/extends/implements with full knowledge of imports & local defs.
    let mut cursor2 = root.walk();
    for child in root.children(&mut cursor2) {
        ctx.collect_relations(child, None);
    }

    Ok(ExtractionResult {
        symbols: ctx.symbols,
        edges: ctx.edges,
    })
}

/// Helper exposed for Vue SFC `<template>` component tag resolution.
pub fn collect_import_bindings(source: &str, is_ts: bool, is_tsx: bool) -> HashMap<String, String> {
    let mut parser = Parser::new();
    let lang = match (is_ts, is_tsx) {
        (true, true) => tree_sitter_typescript::LANGUAGE_TSX.into(),
        (true, false) => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        (false, _) => tree_sitter_javascript::LANGUAGE.into(),
    };
    if parser.set_language(&lang).is_err() {
        return HashMap::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return HashMap::new();
    };
    let mut bindings = HashMap::new();
    let mut cursor = tree.root_node().walk();
    for child in tree.root_node().children(&mut cursor) {
        if child.kind() == "import_statement" {
            if let Some(module) = extract_module_specifier(child, source) {
                record_import_clause(child, source, &module, &mut |local, _orig, mod_spec| {
                    bindings.insert(local, mod_spec);
                });
            }
        }
    }
    bindings
}

struct TsCtx<'a> {
    source: &'a str,
    line_offset: usize,
    symbols: Vec<ExtractedSymbol>,
    edges: Vec<ExtractedEdge>,
    imports: HashMap<String, (String, String)>,
    local_defs: HashSet<String>,
}

impl<'a> TsCtx<'a> {
    fn line(&self, row: usize) -> usize {
        self.line_offset + row + 1
    }

    fn push_symbol(
        &mut self,
        name: String,
        kind: &'static str,
        signature: String,
        node: Node<'_>,
        parent_index: Option<usize>,
        is_exported: bool,
    ) -> usize {
        let idx = self.symbols.len();
        self.symbols.push(ExtractedSymbol {
            name,
            kind,
            signature,
            start_line: self.line(node.start_position().row),
            end_line: self.line(node.end_position().row),
            parent_index,
            is_exported,
        });
        idx
    }

    fn collect_imports_and_decls(&mut self, node: Node<'_>, exported: bool) {
        match node.kind() {
            "import_statement" => {
                if let Some(module) = extract_module_specifier(node, self.source) {
                    let mut had_binding = false;
                    let mut found: Vec<(String, String, String)> = Vec::new();
                    record_import_clause(node, self.source, &module, &mut |local, orig, mod_spec| {
                        found.push((local, orig, mod_spec));
                    });
                    for (local, orig, mod_spec) in found {
                        had_binding = true;
                        self.imports
                            .insert(local, (mod_spec.clone(), orig.clone()));
                        self.edges.push(ExtractedEdge {
                            source_symbol_index: None,
                            target_name: orig,
                            target_module: Some(mod_spec),
                            kind: "imports",
                            same_file: false,
                        });
                    }
                    if !had_binding {
                        self.edges.push(ExtractedEdge {
                            source_symbol_index: None,
                            target_name: module.clone(),
                            target_module: Some(module),
                            kind: "imports",
                            same_file: false,
                        });
                    }
                }
            }
            "export_statement" => {
                if let Some(module) = extract_module_specifier(node, self.source) {
                    let mut found = Vec::new();
                    record_export_clause(node, self.source, &module, &mut |orig, mod_spec| {
                        found.push((orig, mod_spec));
                    });
                    if found.is_empty() {
                        self.edges.push(ExtractedEdge {
                            source_symbol_index: None,
                            target_name: "*".to_string(),
                            target_module: Some(module),
                            kind: "imports",
                            same_file: false,
                        });
                    } else {
                        for (orig, mod_spec) in found {
                            self.edges.push(ExtractedEdge {
                                source_symbol_index: None,
                                target_name: orig,
                                target_module: Some(mod_spec),
                                kind: "imports",
                                same_file: false,
                            });
                        }
                    }
                }
                if let Some(decl) = node.child_by_field_name("declaration") {
                    self.collect_imports_and_decls(decl, true);
                } else {
                    let mut c = node.walk();
                    for ch in node.children(&mut c) {
                        if matches!(
                            ch.kind(),
                            "function_declaration"
                                | "generator_function_declaration"
                                | "class_declaration"
                                | "abstract_class_declaration"
                                | "interface_declaration"
                                | "type_alias_declaration"
                                | "enum_declaration"
                                | "lexical_declaration"
                                | "variable_declaration"
                        ) {
                            self.collect_imports_and_decls(ch, true);
                        }
                    }
                }
            }
            "function_declaration" | "generator_function_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, self.source).to_string();
                    let body = node.child_by_field_name("body").map(|n| n.start_byte());
                    let sig = header_before_body(self.source, node.start_byte(), body, node.end_byte());
                    let prefix = if exported { format!("export {sig}") } else { sig };
                    self.push_symbol(name, "function", normalize_signature(&prefix, 220), node, None, exported);
                }
            }
            "class_declaration" | "abstract_class_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, self.source).to_string();
                    let body_node = node.child_by_field_name("body");
                    let sig = header_before_body(
                        self.source,
                        node.start_byte(),
                        body_node.map(|n| n.start_byte()),
                        node.end_byte(),
                    );
                    let prefix = if exported { format!("export {sig}") } else { sig };
                    let class_idx = self.push_symbol(
                        name,
                        "class",
                        normalize_signature(&prefix, 220),
                        node,
                        None,
                        exported,
                    );
                    if let Some(body) = body_node {
                        let mut c = body.walk();
                        for member in body.children(&mut c) {
                            self.collect_class_member(member, class_idx);
                        }
                    }
                }
            }
            "interface_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, self.source).to_string();
                    let body = node.child_by_field_name("body").map(|n| n.start_byte());
                    let sig = header_before_body(self.source, node.start_byte(), body, node.end_byte());
                    let prefix = if exported { format!("export {sig}") } else { sig };
                    self.push_symbol(name, "interface", normalize_signature(&prefix, 220), node, None, exported);
                }
            }
            "type_alias_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, self.source).to_string();
                    let sig = normalize_signature(node_text(node, self.source), 220);
                    let prefix = if exported { format!("export {sig}") } else { sig };
                    self.push_symbol(name, "type", normalize_signature(&prefix, 220), node, None, exported);
                }
            }
            "enum_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, self.source).to_string();
                    let body = node.child_by_field_name("body").map(|n| n.start_byte());
                    let sig = header_before_body(self.source, node.start_byte(), body, node.end_byte());
                    let prefix = if exported { format!("export {sig}") } else { sig };
                    self.push_symbol(name, "enum", normalize_signature(&prefix, 220), node, None, exported);
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "variable_declarator" {
                        self.collect_variable_declarator(ch, node, exported);
                    }
                }
            }
            "expression_statement" => {
                if let Some(expr) = node.child(0) {
                    self.maybe_collect_route(expr);
                    self.maybe_collect_require_bare(expr);
                }
            }
            _ => {}
        }
    }

    fn collect_class_member(&mut self, member: Node<'_>, class_idx: usize) {
        match member.kind() {
            "method_definition" | "abstract_method_signature" | "method_signature" => {
                let name = member
                    .child_by_field_name("name")
                    .map(|n| node_text(n, self.source).to_string())
                    .unwrap_or_default();
                if name.is_empty() {
                    return;
                }
                let body = member.child_by_field_name("body").map(|n| n.start_byte());
                let sig = header_before_body(self.source, member.start_byte(), body, member.end_byte());
                let is_private = sig.starts_with("private ") || name.starts_with('#');
                self.push_symbol(name, "method", sig, member, Some(class_idx), !is_private);
            }
            "public_field_definition" => {
                if let Some(value) = member.child_by_field_name("value") {
                    if matches!(value.kind(), "arrow_function" | "function_expression") {
                        if let Some(name_node) = member.child_by_field_name("name") {
                            let name = node_text(name_node, self.source).to_string();
                            let body = value.child_by_field_name("body").map(|n| n.start_byte());
                            let sig = header_before_body(self.source, member.start_byte(), body, member.end_byte());
                            let exported = !sig.starts_with("private ");
                            self.push_symbol(name, "method", sig, member, Some(class_idx), exported);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn collect_variable_declarator(&mut self, decl: Node<'_>, stmt: Node<'_>, exported: bool) {
        let Some(name_node) = decl.child_by_field_name("name") else {
            return;
        };
        let value = decl.child_by_field_name("value");

        // Handle CommonJS require: const foo = require('./foo') or const { a, b } = require('./bar')
        if let Some(val) = value {
            if let Some(mod_spec) = extract_require_module(val, self.source) {
                match name_node.kind() {
                    "identifier" => {
                        let local = node_text(name_node, self.source).to_string();
                        self.imports.insert(local.clone(), (mod_spec.clone(), "*".to_string()));
                        self.edges.push(ExtractedEdge {
                            source_symbol_index: None,
                            target_name: local,
                            target_module: Some(mod_spec),
                            kind: "imports",
                            same_file: false,
                        });
                    }
                    "object_pattern" => {
                        let mut c = name_node.walk();
                        for prop in name_node.children(&mut c) {
                            match prop.kind() {
                                "shorthand_property_identifier_pattern" => {
                                    let ident = node_text(prop, self.source).to_string();
                                    self.imports.insert(ident.clone(), (mod_spec.clone(), ident.clone()));
                                    self.edges.push(ExtractedEdge {
                                        source_symbol_index: None,
                                        target_name: ident,
                                        target_module: Some(mod_spec.clone()),
                                        kind: "imports",
                                        same_file: false,
                                    });
                                }
                                "pair_pattern" => {
                                    if let (Some(k), Some(v)) = (prop.child_by_field_name("key"), prop.child_by_field_name("value")) {
                                        let orig = node_text(k, self.source).to_string();
                                        let local = node_text(v, self.source).to_string();
                                        self.imports.insert(local, (mod_spec.clone(), orig.clone()));
                                        self.edges.push(ExtractedEdge {
                                            source_symbol_index: None,
                                            target_name: orig,
                                            target_module: Some(mod_spec.clone()),
                                            kind: "imports",
                                            same_file: false,
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if !exported {
                    return;
                }
            }
        }

        if name_node.kind() != "identifier" {
            return;
        }
        let name = node_text(name_node, self.source).to_string();

        if let Some(val) = value {
            if matches!(val.kind(), "arrow_function" | "function_expression") {
                let body = val.child_by_field_name("body").map(|n| n.start_byte());
                let sig = header_before_body(self.source, stmt.start_byte(), body, decl.end_byte());
                let sig = sig.trim_end_matches("=>").trim().to_string();
                let prefix = if exported { format!("export {sig}") } else { sig };
                self.push_symbol(name, "function", normalize_signature(&prefix, 220), decl, None, exported);
                return;
            }
        }

        // Keep top-level const declarations (exported always, non-exported if concise/useful)
        let is_const = node_text(stmt, self.source).trim_start().starts_with("const ");
        if exported || is_const {
            let type_ann = decl.child_by_field_name("type");
            let sig = if let Some(t) = type_ann {
                format!(
                    "{}const {}{}",
                    if exported { "export " } else { "" },
                    name,
                    node_text(t, self.source)
                )
            } else if let Some(val) = value {
                let preview = if matches!(val.kind(), "object" | "array" | "call_expression") {
                    match val.kind() {
                        "call_expression" => {
                            let callee = val
                                .child_by_field_name("function")
                                .map(|n| node_text(n, self.source))
                                .unwrap_or("...");
                            format!("{callee}(...)")
                        }
                        "object" => "{ ... }".to_string(),
                        "array" => "[...]".to_string(),
                        _ => "...".to_string(),
                    }
                } else {
                    normalize_signature(node_text(val, self.source), 80)
                };
                format!("{}const {name} = {preview}", if exported { "export " } else { "" })
            } else {
                format!("{}const {name}", if exported { "export " } else { "" })
            };
            self.push_symbol(name, "const", normalize_signature(&sig, 220), decl, None, exported);
        }
    }

    fn maybe_collect_route(&mut self, expr: Node<'_>) {
        if expr.kind() != "call_expression" {
            return;
        }
        let Some(func) = expr.child_by_field_name("function") else {
            return;
        };
        if func.kind() != "member_expression" {
            return;
        }
        let Some(prop) = func.child_by_field_name("property") else {
            return;
        };
        let method = node_text(prop, self.source);
        if !matches!(method, "get" | "post" | "put" | "delete" | "patch" | "all" | "use") {
            return;
        }
        let Some(args) = expr.child_by_field_name("arguments") else {
            return;
        };
        let Some(first_arg) = args.named_child(0) else {
            return;
        };
        if !matches!(first_arg.kind(), "string" | "template_string") {
            return;
        }
        let route_path = unquote(node_text(first_arg, self.source));
        if !route_path.starts_with('/') {
            return;
        }
        let obj = func
            .child_by_field_name("object")
            .map(|n| node_text(n, self.source))
            .unwrap_or("app");
        let name = format!("{} {}", method.to_uppercase(), route_path);
        let sig = format!("{obj}.{method}(\"{route_path}\", ...)");
        self.push_symbol(name, "route", sig, expr, None, true);
    }

    fn maybe_collect_require_bare(&mut self, expr: Node<'_>) {
        if let Some(mod_spec) = extract_require_module(expr, self.source) {
            self.edges.push(ExtractedEdge {
                source_symbol_index: None,
                target_name: mod_spec.clone(),
                target_module: Some(mod_spec),
                kind: "imports",
                same_file: false,
            });
        }
    }

    fn find_symbol_index_at(&self, node: Node<'_>) -> Option<usize> {
        let start = self.line(node.start_position().row);
        let end = self.line(node.end_position().row);
        self.symbols
            .iter()
            .enumerate()
            .find(|(_, s)| s.start_line == start && s.end_line == end)
            .map(|(i, _)| i)
    }

    fn collect_relations(&mut self, node: Node<'_>, current_sym: Option<usize>) {
        let sym_for_node = match node.kind() {
            "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "method_definition"
            | "variable_declarator" => self.find_symbol_index_at(node).or(current_sym),
            _ => current_sym,
        };

        match node.kind() {
            "class_heritage" | "extends_clause" | "implements_clause" => {
                let kind = if node.kind() == "implements_clause" {
                    "implements"
                } else {
                    "extends"
                };
                self.collect_heritage_types(node, kind, sym_for_node);
                return;
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if func.kind() == "import" {
                        if let Some(args) = node.child_by_field_name("arguments") {
                            if let Some(arg) = args.named_child(0) {
                                if matches!(arg.kind(), "string" | "template_string") {
                                    let mod_spec = unquote(node_text(arg, self.source));
                                    if !mod_spec.is_empty() {
                                        self.edges.push(ExtractedEdge {
                                            source_symbol_index: sym_for_node,
                                            target_name: mod_spec.clone(),
                                            target_module: Some(mod_spec),
                                            kind: "imports",
                                            same_file: false,
                                        });
                                    }
                                }
                            }
                        }
                    } else {
                        self.record_call_target(func, sym_for_node);
                    }
                }
            }
            _ => {}
        }

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            self.collect_relations(ch, sym_for_node);
        }
    }

    fn collect_heritage_types(&mut self, node: Node<'_>, default_kind: &'static str, sym_idx: Option<usize>) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "extends_clause" => self.collect_heritage_types(ch, "extends", sym_idx),
                "implements_clause" => self.collect_heritage_types(ch, "implements", sym_idx),
                "identifier" | "type_identifier" => {
                    let target = node_text(ch, self.source).to_string();
                    self.push_resolved_edge(sym_idx, target, default_kind);
                }
                "generic_type" => {
                    if let Some(t) = ch.child_by_field_name("name") {
                        let target = node_text(t, self.source).to_string();
                        self.push_resolved_edge(sym_idx, target, default_kind);
                    }
                }
                "expression_with_type_arguments" => {
                    if let Some(val) = ch.named_child(0) {
                        let target = node_text(val, self.source).to_string();
                        self.push_resolved_edge(sym_idx, target, default_kind);
                    }
                }
                _ => {}
            }
        }
    }

    fn record_call_target(&mut self, func: Node<'_>, sym_idx: Option<usize>) {
        match func.kind() {
            "identifier" => {
                let callee = node_text(func, self.source).to_string();
                if callee == "require" {
                    return;
                }
                self.push_resolved_edge(sym_idx, callee, "calls");
            }
            "member_expression" => {
                let obj = func.child_by_field_name("object");
                let prop = func.child_by_field_name("property");
                if let (Some(obj_node), Some(prop_node)) = (obj, prop) {
                    let prop_name = node_text(prop_node, self.source).to_string();
                    if obj_node.kind() == "identifier" {
                        let obj_name = node_text(obj_node, self.source);
                        // Namespace import call: ns.foo() -> resolved to ns's module!
                        if let Some((mod_spec, _)) = self.imports.get(obj_name) {
                            self.edges.push(ExtractedEdge {
                                source_symbol_index: sym_idx,
                                target_name: prop_name,
                                target_module: Some(mod_spec.clone()),
                                kind: "calls",
                                same_file: false,
                            });
                            return;
                        }
                    } else if obj_node.kind() == "this" && self.local_defs.contains(&prop_name) {
                        self.edges.push(ExtractedEdge {
                            source_symbol_index: sym_idx,
                            target_name: prop_name,
                            target_module: None,
                            kind: "calls",
                            same_file: true,
                        });
                        return;
                    }
                    // Dynamic method call on unknown receiver: keep unresolved (target_file_id = NULL)
                    self.edges.push(ExtractedEdge {
                        source_symbol_index: sym_idx,
                        target_name: prop_name,
                        target_module: None,
                        kind: "calls",
                        same_file: false,
                    });
                }
            }
            _ => {}
        }
    }

    fn push_resolved_edge(&mut self, sym_idx: Option<usize>, name: String, kind: &'static str) {
        if let Some((mod_spec, orig)) = self.imports.get(&name) {
            let target = if orig == "*" { name } else { orig.clone() };
            self.edges.push(ExtractedEdge {
                source_symbol_index: sym_idx,
                target_name: target,
                target_module: Some(mod_spec.clone()),
                kind,
                same_file: false,
            });
        } else if self.local_defs.contains(&name) {
            self.edges.push(ExtractedEdge {
                source_symbol_index: sym_idx,
                target_name: name,
                target_module: None,
                kind,
                same_file: true,
            });
        } else {
            self.edges.push(ExtractedEdge {
                source_symbol_index: sym_idx,
                target_name: name,
                target_module: None,
                kind,
                same_file: false,
            });
        }
    }
}

fn unquote(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .to_string()
}

fn extract_module_specifier(node: Node<'_>, source: &str) -> Option<String> {
    if let Some(src) = node.child_by_field_name("source") {
        let s = unquote(node_text(src, source));
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn extract_require_module(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "call_expression" {
        return None;
    }
    let func = node.child_by_field_name("function")?;
    if node_text(func, source) != "require" {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let first = args.named_child(0)?;
    if matches!(first.kind(), "string" | "template_string") {
        let s = unquote(node_text(first, source));
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn record_import_clause(
    import_node: Node<'_>,
    source: &str,
    module: &str,
    on_binding: &mut impl FnMut(String, String, String),
) {
    let mut c = import_node.walk();
    for ch in import_node.children(&mut c) {
        if ch.kind() == "import_clause" {
            let mut ic = ch.walk();
            for item in ch.children(&mut ic) {
                match item.kind() {
                    "identifier" => {
                        let local = node_text(item, source).to_string();
                        on_binding(local, "default".to_string(), module.to_string());
                    }
                    "namespace_import" => {
                        if let Some(id) = item.named_child(0) {
                            let local = node_text(id, source).to_string();
                            on_binding(local, "*".to_string(), module.to_string());
                        }
                    }
                    "named_imports" => {
                        let mut nc = item.walk();
                        for spec in item.children(&mut nc) {
                            if spec.kind() == "import_specifier" {
                                let name = spec
                                    .child_by_field_name("name")
                                    .map(|n| node_text(n, source).to_string());
                                let alias = spec
                                    .child_by_field_name("alias")
                                    .map(|n| node_text(n, source).to_string());
                                if let Some(orig) = name {
                                    let local = alias.unwrap_or_else(|| orig.clone());
                                    on_binding(local, orig, module.to_string());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn record_export_clause(
    export_node: Node<'_>,
    source: &str,
    module: &str,
    on_export: &mut impl FnMut(String, String),
) {
    let mut c = export_node.walk();
    for ch in export_node.children(&mut c) {
        if ch.kind() == "export_clause" {
            let mut ec = ch.walk();
            for spec in ch.children(&mut ec) {
                if spec.kind() == "export_specifier" {
                    if let Some(name) = spec.child_by_field_name("name") {
                        on_export(node_text(name, source).to_string(), module.to_string());
                    }
                }
            }
        }
    }
}
