use crate::lang::typescript::{collect_import_bindings, extract_script_with_offset};
use crate::lang::{node_text, normalize_signature, ExtractedEdge, ExtractedSymbol, ExtractionResult, LanguageExtractor};
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub struct VueHtmlExtractor;

impl LanguageExtractor for VueHtmlExtractor {
    fn language_name(&self) -> &'static str {
        "vue_html"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["vue", "html", "htm"]
    }

    fn extract(&self, source: &str, ext: &str) -> Result<ExtractionResult> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_html::LANGUAGE.into())
            .map_err(|e| anyhow!("failed to set HTML language: {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse HTML/Vue source"))?;

        let mut result = ExtractionResult::default();
        let mut import_bindings: HashMap<String, String> = HashMap::new();
        let mut template_roots: Vec<Node<'_>> = Vec::new();
        let is_vue = ext == "vue";

        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "script_element" {
                process_script_element(
                    node,
                    source,
                    is_vue,
                    &mut result,
                    &mut import_bindings,
                )?;
                continue;
            }
            if is_vue
                && node.kind() == "element"
                && tag_name(node, source).as_deref() == Some("template")
                && node.parent().is_some_and(|p| p.kind() == "document")
            {
                template_roots.push(node);
                continue;
            }
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                stack.push(ch);
            }
        }

        if is_vue {
            let mut seen_tags: HashSet<String> = HashSet::new();
            for tpl in template_roots {
                collect_template_components(
                    tpl,
                    source,
                    &import_bindings,
                    &mut seen_tags,
                    &mut result.edges,
                );
            }
        }

        // Keep deterministic order by start_line
        result.symbols.sort_by_key(|s| (s.start_line, s.end_line));
        Ok(result)
    }
}

fn process_script_element(
    node: Node<'_>,
    source: &str,
    is_vue: bool,
    result: &mut ExtractionResult,
    import_bindings: &mut HashMap<String, String>,
) -> Result<()> {
    let mut is_ts = false;
    let mut is_tsx = false;
    let mut is_setup = false;
    let mut src_attr: Option<String> = None;
    let mut raw_text_node: Option<Node<'_>> = None;

    let mut c = node.walk();
    for ch in node.children(&mut c) {
        match ch.kind() {
            "start_tag" => {
                let mut tc = ch.walk();
                for attr in ch.children(&mut tc) {
                    if attr.kind() != "attribute" {
                        continue;
                    }
                    let attr_name = attr
                        .named_child(0)
                        .map(|n| node_text(n, source).to_lowercase())
                        .unwrap_or_default();
                    let attr_val = extract_attr_value(attr, source);
                    match attr_name.as_str() {
                        "lang" => {
                            let val = attr_val.unwrap_or_default().to_lowercase();
                            if val == "ts" || val == "typescript" {
                                is_ts = true;
                            } else if val == "tsx" {
                                is_ts = true;
                                is_tsx = true;
                            } else if val == "jsx" {
                                is_tsx = true;
                            }
                        }
                        "setup" => {
                            is_setup = true;
                        }
                        "src" => {
                            src_attr = attr_val;
                        }
                        _ => {}
                    }
                }
            }
            "raw_text" => {
                raw_text_node = Some(ch);
            }
            _ => {}
        }
    }

    if let Some(src) = src_attr {
        if !src.is_empty() && !src.starts_with("http://") && !src.starts_with("https://") && !src.starts_with("//") {
            result.edges.push(ExtractedEdge {
                source_symbol_index: None,
                target_name: src.clone(),
                target_module: Some(src),
                kind: "imports",
                same_file: false,
            });
        }
    }

    let Some(raw) = raw_text_node else {
        return Ok(());
    };
    let script_src = node_text(raw, source);
    if script_src.trim().is_empty() {
        return Ok(());
    }

    let line_offset = raw.start_position().row;
    let sub = extract_script_with_offset(script_src, is_ts, is_tsx, line_offset)?;

    let sym_base = result.symbols.len();
    for mut sym in sub.symbols {
        sym.parent_index = sym.parent_index.map(|p| p + sym_base);
        result.symbols.push(sym);
    }
    for mut edge in sub.edges {
        edge.source_symbol_index = edge.source_symbol_index.map(|i| i + sym_base);
        result.edges.push(edge);
    }

    if is_vue {
        let bindings = collect_import_bindings(script_src, is_ts, is_tsx);
        for (k, v) in bindings {
            import_bindings.insert(k, v);
        }

        if is_setup {
            collect_vue_setup_macros(script_src, line_offset, &mut result.symbols);
        }
    }

    Ok(())
}

fn collect_vue_setup_macros(script: &str, line_offset: usize, symbols: &mut Vec<ExtractedSymbol>) {
    let macros = ["defineProps", "defineEmits", "defineModel", "defineExpose"];
    for (idx, line) in script.lines().enumerate() {
        let trimmed = line.trim();
        for macro_name in macros {
            let call_prefix = format!("{macro_name}(");
            let generic_prefix = format!("{macro_name}<");
            if trimmed.starts_with(&call_prefix) || trimmed.starts_with(&generic_prefix) {
                let line_no = line_offset + idx + 1;
                let already_present = symbols.iter().any(|s| s.start_line == line_no && s.name == macro_name);
                if !already_present {
                    symbols.push(ExtractedSymbol {
                        name: macro_name.to_string(),
                        kind: "const",
                        signature: normalize_signature(trimmed, 180),
                        start_line: line_no,
                        end_line: line_no,
                        parent_index: None,
                        is_exported: true,
                    });
                }
            }
        }
    }
}

fn collect_template_components(
    node: Node<'_>,
    source: &str,
    import_bindings: &HashMap<String, String>,
    seen: &mut HashSet<String>,
    edges: &mut Vec<ExtractedEdge>,
) {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "element" {
            if let Some(name) = tag_name(cur, source) {
                if name != "template" && name != "slot" && name != "component" && name != "transition" && name != "keep-alive" && is_custom_component_tag(&name) {
                    let pascal = kebab_to_pascal(&name);
                    if seen.insert(pascal.clone()) {
                        let module = import_bindings
                            .get(&pascal)
                            .or_else(|| import_bindings.get(&name))
                            .cloned();
                        edges.push(ExtractedEdge {
                            source_symbol_index: None,
                            target_name: pascal,
                            target_module: module,
                            kind: "references",
                            same_file: false,
                        });
                    }
                }
            }
        }
        let mut c = cur.walk();
        for ch in cur.children(&mut c) {
            stack.push(ch);
        }
    }
}

fn is_custom_component_tag(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase()) || name.contains('-')
}

fn kebab_to_pascal(name: &str) -> String {
    if name.starts_with(|c: char| c.is_ascii_uppercase()) && !name.contains('-') {
        return name.to_string();
    }
    name.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect()
}

fn tag_name(element: Node<'_>, source: &str) -> Option<String> {
    let mut c = element.walk();
    for ch in element.children(&mut c) {
        if matches!(ch.kind(), "start_tag" | "self_closing_tag") {
            let mut tc = ch.walk();
            for t in ch.children(&mut tc) {
                if t.kind() == "tag_name" {
                    return Some(node_text(t, source).to_string());
                }
            }
        }
    }
    None
}

fn extract_attr_value(attr: Node<'_>, source: &str) -> Option<String> {
    let mut c = attr.walk();
    for ch in attr.children(&mut c) {
        match ch.kind() {
            "quoted_attribute_value" => {
                let raw = node_text(ch, source);
                return Some(raw.trim_matches(|c| c == '"' || c == '\'').to_string());
            }
            "attribute_value" => {
                return Some(node_text(ch, source).trim().to_string());
            }
            _ => {}
        }
    }
    None
}
