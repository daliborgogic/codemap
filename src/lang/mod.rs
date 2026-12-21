pub mod rust;
pub mod sql;
pub mod typescript;
pub mod vue_html;

use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ExtractedSymbol {
    pub name: String,
    pub kind: &'static str,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub parent_index: Option<usize>,
    pub is_exported: bool,
}

#[derive(Debug, Clone)]
pub struct ExtractedEdge {
    pub source_symbol_index: Option<usize>,
    pub target_name: String,
    pub target_module: Option<String>,
    pub kind: &'static str,
    pub same_file: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ExtractionResult {
    pub symbols: Vec<ExtractedSymbol>,
    pub edges: Vec<ExtractedEdge>,
}

pub trait LanguageExtractor: Send + Sync {
    fn language_name(&self) -> &'static str;
    fn extensions(&self) -> &'static [&'static str];
    fn extract(&self, source: &str, ext: &str) -> Result<ExtractionResult>;
}

pub struct GrammarRegistry {
    by_ext: HashMap<&'static str, Arc<dyn LanguageExtractor>>,
}

impl Default for GrammarRegistry {
    fn default() -> Self {
        let mut reg = Self {
            by_ext: HashMap::new(),
        };
        reg.register(Arc::new(typescript::TypeScriptExtractor));
        reg.register(Arc::new(vue_html::VueHtmlExtractor));
        reg.register(Arc::new(rust::RustExtractor));
        reg.register(Arc::new(sql::SqlExtractor));
        reg
    }
}

impl GrammarRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, extractor: Arc<dyn LanguageExtractor>) {
        for ext in extractor.extensions() {
            self.by_ext.insert(ext, Arc::clone(&extractor));
        }
    }

    pub fn lookup(&self, ext: &str) -> Option<&Arc<dyn LanguageExtractor>> {
        self.by_ext.get(ext)
    }

    pub fn is_supported(&self, ext: &str) -> bool {
        self.by_ext.contains_key(ext)
    }
}

/// Collapses internal whitespace/newlines and truncates long signatures cleanly.
pub fn normalize_signature(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len + 8));
    let mut prev_ws = false;
    for ch in raw.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    let out = out.trim_end_matches(|c: char| c == '{' || c == ';' || c.is_whitespace());
    if out.chars().count() <= max_len {
        out.to_string()
    } else {
        let mut truncated: String = out.chars().take(max_len.saturating_sub(3)).collect();
        truncated.push_str("...");
        truncated
    }
}

pub fn node_text<'a>(node: tree_sitter::Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

pub fn header_before_body(source: &str, start_byte: usize, body_start_byte: Option<usize>, fallback_end_byte: usize) -> String {
    let end = body_start_byte.unwrap_or(fallback_end_byte).min(source.len());
    let start = start_byte.min(end);
    normalize_signature(&source[start..end], 220)
}
