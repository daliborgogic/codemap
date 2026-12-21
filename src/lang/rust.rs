use crate::lang::{header_before_body, node_text, normalize_signature, ExtractedEdge, ExtractedSymbol, ExtractionResult, LanguageExtractor};
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub struct RustExtractor;

impl LanguageExtractor for RustExtractor {
    fn language_name(&self) -> &'static str {
        "rust"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn extract(&self, source: &str, _ext: &str) -> Result<ExtractionResult> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .map_err(|e| anyhow!("failed to set Rust language: {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse Rust source"))?;
        let root = tree.root_node();

        let mut ctx = RsCtx {
            source,
            symbols: Vec::new(),
            edges: Vec::new(),
            use_map: HashMap::new(),
            local_defs: HashSet::new(),
        };

        // Pass 1: collect `use`, `mod`, and item definitions recursively (including inline mod blocks).
        ctx.collect_items(root, None);

        for sym in &ctx.symbols {
            ctx.local_defs.insert(sym.name.clone());
        }

        // Pass 2: collect calls and trait impl edges conservatively.
        ctx.collect_relations(root, None);

        Ok(ExtractionResult {
            symbols: ctx.symbols,
            edges: ctx.edges,
        })
    }
}

struct RsCtx<'a> {
    source: &'a str,
    symbols: Vec<ExtractedSymbol>,
    edges: Vec<ExtractedEdge>,
    // local alias -> full module path (e.g. `sync_repo` -> `crate::index::sync::sync_repo`)
    use_map: HashMap<String, String>,
    local_defs: HashSet<String>,
}

impl<'a> RsCtx<'a> {
    fn is_pub(&self, node: Node<'_>) -> bool {
        let mut c = node.walk();
        let found = node
            .children(&mut c)
            .any(|ch| ch.kind() == "visibility_modifier");
        found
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
            start_line: node.start_position().row + 1,
            end_line: node.end_position().row + 1,
            parent_index,
            is_exported,
        });
        idx
    }

    fn collect_items(&mut self, scope: Node<'_>, parent_idx: Option<usize>) {
        let mut c = scope.walk();
        for node in scope.children(&mut c) {
            match node.kind() {
                "function_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let body = node.child_by_field_name("body").map(|n| n.start_byte());
                        let sig = header_before_body(self.source, node.start_byte(), body, node.end_byte());
                        let kind = if parent_idx.is_some() { "method" } else { "function" };
                        self.push_symbol(name, kind, sig, node, parent_idx, self.is_pub(node));
                    }
                }
                "function_signature_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let sig = normalize_signature(node_text(node, self.source), 220);
                        self.push_symbol(name, "method", sig, node, parent_idx, true);
                    }
                }
                "struct_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let body = node.child_by_field_name("body").map(|n| n.start_byte());
                        let sig = header_before_body(self.source, node.start_byte(), body, node.end_byte());
                        self.push_symbol(name, "struct", sig, node, parent_idx, self.is_pub(node));
                    }
                }
                "enum_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let body = node.child_by_field_name("body").map(|n| n.start_byte());
                        let sig = header_before_body(self.source, node.start_byte(), body, node.end_byte());
                        self.push_symbol(name, "enum", sig, node, parent_idx, self.is_pub(node));
                    }
                }
                "trait_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let body = node.child_by_field_name("body");
                        let sig = header_before_body(
                            self.source,
                            node.start_byte(),
                            body.map(|n| n.start_byte()),
                            node.end_byte(),
                        );
                        let trait_idx = self.push_symbol(name, "trait", sig, node, parent_idx, self.is_pub(node));
                        if let Some(b) = body {
                            self.collect_items(b, Some(trait_idx));
                        }
                    }
                }
                "impl_item" => {
                    let body = node.child_by_field_name("body");
                    let sig = header_before_body(
                        self.source,
                        node.start_byte(),
                        body.map(|n| n.start_byte()),
                        node.end_byte(),
                    );
                    let ty_name = node
                        .child_by_field_name("type")
                        .map(|n| short_type_name(node_text(n, self.source)))
                        .unwrap_or_else(|| "impl".to_string());
                    let trait_name = node
                        .child_by_field_name("trait")
                        .map(|n| short_type_name(node_text(n, self.source)));
                    let label = match &trait_name {
                        Some(tr) => format!("{tr} for {ty_name}"),
                        None => ty_name,
                    };
                    let impl_idx = self.push_symbol(label, "impl", sig, node, parent_idx, false);
                    if let Some(b) = body {
                        self.collect_items(b, Some(impl_idx));
                    }
                }
                "type_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let sig = normalize_signature(node_text(node, self.source), 220);
                        self.push_symbol(name, "type", sig, node, parent_idx, self.is_pub(node));
                    }
                }
                "const_item" | "static_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let raw = node_text(node, self.source);
                        let sig = raw.split('=').next().unwrap_or(raw);
                        self.push_symbol(
                            name,
                            "const",
                            normalize_signature(sig, 220),
                            node,
                            parent_idx,
                            self.is_pub(node),
                        );
                    }
                }
                "macro_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        let sig = format!("macro_rules! {name}");
                        self.push_symbol(name, "macro", sig, node, parent_idx, false);
                    }
                }
                "mod_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = node_text(name_node, self.source).to_string();
                        if let Some(body) = node.child_by_field_name("body") {
                            let sig = header_before_body(
                                self.source,
                                node.start_byte(),
                                Some(body.start_byte()),
                                node.end_byte(),
                            );
                            let mod_idx = self.push_symbol(name, "mod", sig, node, parent_idx, self.is_pub(node));
                            self.collect_items(body, Some(mod_idx));
                        } else {
                            let sig = normalize_signature(node_text(node, self.source), 220);
                            self.push_symbol(name.clone(), "mod", sig, node, parent_idx, self.is_pub(node));
                            self.use_map.insert(name.clone(), format!("mod::{name}"));
                            self.edges.push(ExtractedEdge {
                                source_symbol_index: parent_idx,
                                target_name: name.clone(),
                                target_module: Some(format!("mod::{name}")),
                                kind: "imports",
                                same_file: false,
                            });
                        }
                    }
                }
                "use_declaration" => {
                    if let Some(arg) = node.child_by_field_name("argument") {
                        let mut imports = Vec::new();
                        flatten_use_tree(arg, self.source, "", &mut imports);
                        for (local, full_path) in imports {
                            let orig = full_path
                                .rsplit("::")
                                .next()
                                .unwrap_or(&local)
                                .to_string();
                            self.use_map.insert(local, full_path.clone());
                            self.edges.push(ExtractedEdge {
                                source_symbol_index: parent_idx,
                                target_name: orig,
                                target_module: Some(full_path),
                                kind: "imports",
                                same_file: false,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn find_symbol_index_at(&self, node: Node<'_>) -> Option<usize> {
        let start = node.start_position().row + 1;
        let end = node.end_position().row + 1;
        self.symbols
            .iter()
            .enumerate()
            .find(|(_, s)| s.start_line == start && s.end_line == end)
            .map(|(i, _)| i)
    }

    fn collect_relations(&mut self, node: Node<'_>, current_sym: Option<usize>) {
        let sym_for_node = match node.kind() {
            "function_item" | "impl_item" | "trait_item" | "mod_item" => {
                self.find_symbol_index_at(node).or(current_sym)
            }
            _ => current_sym,
        };

        if node.kind() == "impl_item" {
            if let Some(tr_node) = node.child_by_field_name("trait") {
                let raw_trait = strip_generics(node_text(tr_node, self.source));
                let target_name = short_type_name(&raw_trait);
                let target_module = self.resolve_path_to_module(&raw_trait);
                let same_file = target_module.is_none() && self.local_defs.contains(&target_name);
                self.edges.push(ExtractedEdge {
                    source_symbol_index: sym_for_node,
                    target_name,
                    target_module,
                    kind: "implements",
                    same_file,
                });
            }
        }

        if node.kind() == "call_expression" {
            if let Some(func) = node.child_by_field_name("function") {
                self.record_call(func, sym_for_node);
            }
        }

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            self.collect_relations(ch, sym_for_node);
        }
    }

    fn record_call(&mut self, func: Node<'_>, sym_idx: Option<usize>) {
        match func.kind() {
            "identifier" => {
                let name = node_text(func, self.source).to_string();
                let target_module = self.use_map.get(&name).cloned();
                let same_file = target_module.is_none() && self.local_defs.contains(&name);
                self.edges.push(ExtractedEdge {
                    source_symbol_index: sym_idx,
                    target_name: name,
                    target_module,
                    kind: "calls",
                    same_file,
                });
            }
            "scoped_identifier" => {
                let full = strip_generics(node_text(func, self.source));
                let target_name = full.rsplit("::").next().unwrap_or(&full).to_string();
                let target_module = self.resolve_path_to_module(&full);
                let same_file = target_module.is_none()
                    && (full.starts_with("Self::") || self.local_defs.contains(&target_name));
                self.edges.push(ExtractedEdge {
                    source_symbol_index: sym_idx,
                    target_name,
                    target_module,
                    kind: "calls",
                    same_file,
                });
            }
            "field_expression" => {
                // Method calls like `x.foo()` cannot be resolved reliably without type info;
                // leave target_module = None so target_file_id stays NULL.
                if let Some(field) = func.child_by_field_name("field") {
                    let name = node_text(field, self.source).to_string();
                    self.edges.push(ExtractedEdge {
                        source_symbol_index: sym_idx,
                        target_name: name,
                        target_module: None,
                        kind: "calls",
                        same_file: false,
                    });
                }
            }
            _ => {}
        }
    }

    fn resolve_path_to_module(&self, raw_path: &str) -> Option<String> {
        let path = raw_path.trim();
        if path.starts_with("crate::") || path.starts_with("super::") || path.starts_with("self::") {
            return Some(path.to_string());
        }
        let first = path.split("::").next()?;
        if let Some(mapped) = self.use_map.get(first) {
            if let Some(rest) = path.strip_prefix(first) {
                return Some(format!("{mapped}{rest}"));
            }
            return Some(mapped.clone());
        }
        None
    }
}

fn strip_generics(raw: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 && !ch.is_whitespace() => out.push(ch),
            _ => {}
        }
    }
    out
}

fn short_type_name(raw: &str) -> String {
    let stripped = strip_generics(raw);
    stripped
        .trim_start_matches('&')
        .rsplit("::")
        .next()
        .unwrap_or(&stripped)
        .to_string()
}

fn flatten_use_tree(node: Node<'_>, source: &str, prefix: &str, out: &mut Vec<(String, String)>) {
    match node.kind() {
        "identifier" | "crate" | "super" | "self" => {
            let part = node_text(node, source);
            let full = join_path(prefix, part);
            out.push((part.to_string(), full));
        }
        "scoped_identifier" => {
            let full = join_path(prefix, &node_text(node, source).replace(' ', ""));
            let local = full.rsplit("::").next().unwrap_or(&full).to_string();
            out.push((local, full));
        }
        "use_as_clause" => {
            let path_node = node.child_by_field_name("path");
            let alias_node = node.child_by_field_name("alias");
            if let (Some(p), Some(a)) = (path_node, alias_node) {
                let full = join_path(prefix, &node_text(p, source).replace(' ', ""));
                let local = node_text(a, source).to_string();
                out.push((local, full));
            }
        }
        "scoped_use_list" => {
            let sub_prefix = node
                .child_by_field_name("path")
                .map(|p| join_path(prefix, &node_text(p, source).replace(' ', "")))
                .unwrap_or_else(|| prefix.to_string());
            if let Some(list) = node.child_by_field_name("list") {
                let mut c = list.walk();
                for ch in list.children(&mut c) {
                    if !matches!(ch.kind(), "{" | "}" | ",") {
                        flatten_use_tree(ch, source, &sub_prefix, out);
                    }
                }
            }
        }
        "use_list" => {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    flatten_use_tree(ch, source, prefix, out);
                }
            }
        }
        "use_wildcard" => {
            let raw = node_text(node, source).replace(' ', "");
            let full = join_path(prefix, &raw);
            out.push(("*".to_string(), full));
        }
        _ => {}
    }
}

fn join_path(prefix: &str, part: &str) -> String {
    if prefix.is_empty() {
        part.to_string()
    } else {
        format!("{prefix}::{part}")
    }
}
