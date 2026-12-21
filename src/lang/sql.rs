use crate::lang::{node_text, normalize_signature, ExtractedEdge, ExtractedSymbol, ExtractionResult, LanguageExtractor};
use anyhow::{anyhow, Result};
use std::collections::HashSet;
use tree_sitter::{Node, Parser};

pub struct SqlExtractor;

impl LanguageExtractor for SqlExtractor {
    fn language_name(&self) -> &'static str {
        "sql"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["sql"]
    }

    fn extract(&self, source: &str, _ext: &str) -> Result<ExtractionResult> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_sequel::LANGUAGE.into())
            .map_err(|e| anyhow!("failed to set SQL language: {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse SQL source"))?;

        let mut symbols: Vec<ExtractedSymbol> = Vec::new();
        let mut edges: Vec<ExtractedEdge> = Vec::new();
        let mut seen_at_line: HashSet<(usize, String)> = HashSet::new();

        // Walk AST statements from tree-sitter-sequel.
        let root = tree.root_node();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            match node.kind() {
                "statement" => {
                    let mut sc = node.walk();
                    for ch in node.children(&mut sc) {
                        extract_sql_node(ch, source, &mut symbols, &mut edges, &mut seen_at_line);
                    }
                }
                _ => {
                    extract_sql_node(node, source, &mut symbols, &mut edges, &mut seen_at_line);
                }
            }
        }

        // Supplement with statement-span scanner for SQLite DDL forms that tree-sitter-sequel
        // may parse into ERROR nodes (notably `CREATE VIRTUAL TABLE ... USING fts5(...)`,
        // SQLite `CREATE TRIGGER ... BEGIN ... END;`, or `CREATE [UNIQUE] INDEX ... ON ...`).
        scan_sqlite_ddl_statements(source, &mut symbols, &mut edges, &mut seen_at_line);

        symbols.sort_by_key(|s| (s.start_line, s.end_line));
        Ok(ExtractionResult { symbols, edges })
    }
}

fn extract_sql_node(
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ExtractedSymbol>,
    edges: &mut Vec<ExtractedEdge>,
    seen: &mut HashSet<(usize, String)>,
) {
    let raw = node_text(node, source);
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(node.kind(), "comment" | "marginalia" | ";") {
        return;
    }

    let start_line = node.start_position().row + 1;
    let end_line = node.end_position().row + 1;

    match node.kind() {
        "create_table" => {
            if let Some(info) = parse_create_ddl(trimmed) {
                if seen.insert((start_line, info.name.to_lowercase())) {
                    let sym_idx = symbols.len();
                    symbols.push(ExtractedSymbol {
                        name: info.name,
                        kind: info.kind,
                        signature: info.signature,
                        start_line,
                        end_line,
                        parent_index: None,
                        is_exported: true,
                    });
                    for target in info.references {
                        edges.push(ExtractedEdge {
                            source_symbol_index: Some(sym_idx),
                            target_name: target,
                            target_module: None,
                            kind: "references",
                            same_file: false,
                        });
                    }
                }
            }
        }
        "create_index" => {
            if let Some(info) = parse_create_ddl(trimmed) {
                if seen.insert((start_line, info.name.to_lowercase())) {
                    let sym_idx = symbols.len();
                    symbols.push(ExtractedSymbol {
                        name: info.name,
                        kind: info.kind,
                        signature: info.signature,
                        start_line,
                        end_line,
                        parent_index: None,
                        is_exported: true,
                    });
                    for target in info.references {
                        edges.push(ExtractedEdge {
                            source_symbol_index: Some(sym_idx),
                            target_name: target,
                            target_module: None,
                            kind: "references",
                            same_file: false,
                        });
                    }
                }
            }
        }
        "create_trigger" => {
            if let Some(info) = parse_create_ddl(trimmed) {
                if seen.insert((start_line, info.name.to_lowercase())) {
                    let sym_idx = symbols.len();
                    symbols.push(ExtractedSymbol {
                        name: info.name,
                        kind: "trigger",
                        signature: info.signature,
                        start_line,
                        end_line,
                        parent_index: None,
                        is_exported: true,
                    });
                    for target in info.references {
                        edges.push(ExtractedEdge {
                            source_symbol_index: Some(sym_idx),
                            target_name: target,
                            target_module: None,
                            kind: "references",
                            same_file: false,
                        });
                    }
                }
            }
        }
        "create_view" | "create_materialized_view" => {
            if let Some(info) = parse_create_ddl(trimmed) {
                if seen.insert((start_line, info.name.to_lowercase())) {
                    symbols.push(ExtractedSymbol {
                        name: info.name,
                        kind: "view",
                        signature: info.signature,
                        start_line,
                        end_line,
                        parent_index: None,
                        is_exported: true,
                    });
                }
            }
        }
        _ => {}
    }
}

struct DdlInfo {
    name: String,
    kind: &'static str,
    signature: String,
    references: Vec<String>,
}

fn scan_sqlite_ddl_statements(
    source: &str,
    symbols: &mut Vec<ExtractedSymbol>,
    edges: &mut Vec<ExtractedEdge>,
    seen: &mut HashSet<(usize, String)>,
) {
    for (stmt, start_line, end_line) in split_sql_statements(source) {
        let trimmed = strip_leading_comments(&stmt).trim();
        let upper = trimmed.to_ascii_uppercase();
        if !upper.starts_with("CREATE ") {
            continue;
        }
        if let Some(info) = parse_create_ddl(trimmed) {
            if seen.insert((start_line, info.name.to_lowercase())) {
                let sym_idx = symbols.len();
                symbols.push(ExtractedSymbol {
                    name: info.name,
                    kind: info.kind,
                    signature: info.signature,
                    start_line,
                    end_line,
                    parent_index: None,
                    is_exported: true,
                });
                for target in info.references {
                    edges.push(ExtractedEdge {
                        source_symbol_index: Some(sym_idx),
                        target_name: target,
                        target_module: None,
                        kind: "references",
                        same_file: false,
                    });
                }
            }
        }
    }
}

fn split_sql_statements(source: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut stmt_start = 0usize;
    let mut stmt_start_line: Option<usize> = None;
    let mut line = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut begin_depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
                line += 1;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if next == Some(b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            } else if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            } else if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }

        if b == b'-' && next == Some(b'-') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && next == Some(b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            if stmt_start_line.is_none() {
                stmt_start_line = Some(line);
                stmt_start = i;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            if stmt_start_line.is_none() {
                stmt_start_line = Some(line);
                stmt_start = i;
            }
            i += 1;
            continue;
        }

        if !b.is_ascii_whitespace() && stmt_start_line.is_none() && b != b';' {
            stmt_start_line = Some(line);
            stmt_start = i;
        }

        // Track BEGIN ... END inside CREATE TRIGGER bodies so internal semicolons don't split it.
        if b.is_ascii_alphabetic() {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
            if prev_ok {
                let word_end = source[i..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .map(|off| i + off)
                    .unwrap_or(source.len());
                let word = &source[i..word_end];
                if word.eq_ignore_ascii_case("BEGIN") {
                    begin_depth += 1;
                } else if word.eq_ignore_ascii_case("END") && begin_depth > 0 {
                    begin_depth -= 1;
                }
                i = word_end;
                continue;
            }
        }

        if b == b';' && begin_depth == 0 {
            if let Some(sl) = stmt_start_line {
                let s = source[stmt_start..i].to_string();
                out.push((s, sl, line));
            }
            stmt_start_line = None;
            stmt_start = i + 1;
        } else if b == b'\n' {
            line += 1;
        }
        i += 1;
    }

    if let Some(sl) = stmt_start_line {
        let tail = source[stmt_start..].trim_end();
        if !tail.is_empty() {
            out.push((tail.to_string(), sl, line));
        }
    }

    out
}

fn strip_leading_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("--") {
            match s.find('\n') {
                Some(idx) => s = &s[idx + 1..],
                None => return "",
            }
        } else if s.starts_with("/*") {
            match s.find("*/") {
                Some(idx) => s = &s[idx + 2..],
                None => return "",
            }
        } else {
            return s;
        }
    }
}

fn parse_create_ddl(stmt: &str) -> Option<DdlInfo> {
    let tokens = tokenize_sql_header(stmt);
    if tokens.is_empty() || !tokens[0].eq_ignore_ascii_case("CREATE") {
        return None;
    }

    let mut idx = 1;
    let mut is_virtual = false;
    let mut is_unique = false;

    while idx < tokens.len() {
        let kw = tokens[idx].to_ascii_uppercase();
        match kw.as_str() {
            "TEMP" | "TEMPORARY" | "MATERIALIZED" => idx += 1,
            "VIRTUAL" => {
                is_virtual = true;
                idx += 1;
            }
            "UNIQUE" => {
                is_unique = true;
                idx += 1;
            }
            "OR" if idx + 1 < tokens.len() && tokens[idx + 1].eq_ignore_ascii_case("REPLACE") => {
                idx += 2;
            }
            _ => break,
        }
    }

    let obj_type = tokens.get(idx)?.to_ascii_uppercase();
    idx += 1;

    // Skip optional IF NOT EXISTS
    if idx + 2 < tokens.len()
        && tokens[idx].eq_ignore_ascii_case("IF")
        && tokens[idx + 1].eq_ignore_ascii_case("NOT")
        && tokens[idx + 2].eq_ignore_ascii_case("EXISTS")
    {
        idx += 3;
    }

    let raw_name = tokens.get(idx)?;
    let name = clean_sql_ident(raw_name);
    if name.is_empty() {
        return None;
    }

    match obj_type.as_str() {
        "TABLE" => {
            let kind = if is_virtual { "virtual_table" } else { "table" };
            let (cols, refs) = extract_table_columns_and_refs(stmt);
            let module = if is_virtual {
                extract_using_module(&tokens, idx + 1)
            } else {
                None
            };
            let sig = match (is_virtual, module, cols.is_empty()) {
                (true, Some(m), false) => {
                    format!("CREATE VIRTUAL TABLE {name} USING {m}({})", cols.join(", "))
                }
                (true, Some(m), true) => format!("CREATE VIRTUAL TABLE {name} USING {m}"),
                (false, _, false) => format!("CREATE TABLE {name} ({})", cols.join(", ")),
                _ => normalize_signature(stmt, 220),
            };
            Some(DdlInfo {
                name,
                kind,
                signature: normalize_signature(&sig, 220),
                references: refs,
            })
        }
        "INDEX" => {
            let on_target = find_keyword_next_ident(&tokens, idx + 1, "ON");
            let prefix = if is_unique {
                "CREATE UNIQUE INDEX"
            } else {
                "CREATE INDEX"
            };
            let sig = if let Some(ref tbl) = on_target {
                let cols_part = stmt
                    .find('(')
                    .and_then(|s| matching_paren(stmt, s))
                    .map(|(s, e)| normalize_signature(&stmt[s..=e], 100))
                    .unwrap_or_default();
                format!("{prefix} {name} ON {tbl}{cols_part}")
            } else {
                normalize_signature(stmt, 220)
            };
            Some(DdlInfo {
                name,
                kind: "index",
                signature: normalize_signature(&sig, 220),
                references: on_target.into_iter().collect(),
            })
        }
        "TRIGGER" => {
            let on_target = find_keyword_next_ident(&tokens, idx + 1, "ON");
            let header_end = find_word_ci(stmt, "BEGIN").unwrap_or(stmt.len());
            let sig = normalize_signature(&stmt[..header_end], 220);
            Some(DdlInfo {
                name,
                kind: "trigger",
                signature: sig,
                references: on_target.into_iter().collect(),
            })
        }
        "VIEW" => {
            let header_end = find_word_ci(stmt, "AS").map(|p| p + 2).unwrap_or(stmt.len());
            let sig = normalize_signature(&stmt[..header_end], 220);
            Some(DdlInfo {
                name,
                kind: "view",
                signature: sig,
                references: Vec::new(),
            })
        }
        _ => None,
    }
}

fn tokenize_sql_header(stmt: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let header = stmt.split('(').next().unwrap_or(stmt);
    for raw in header.split_whitespace() {
        tokens.push(raw.trim_matches(';').to_string());
        if tokens.len() >= 24 {
            break;
        }
    }
    tokens
}

fn clean_sql_ident(raw: &str) -> String {
    let stripped = raw
        .trim_matches(|c: char| matches!(c, '"' | '`' | '[' | ']' | ';'))
        .trim();
    // Strip schema prefix like `main.users` -> `users`
    stripped
        .rsplit('.')
        .next()
        .unwrap_or(stripped)
        .trim_matches(|c: char| matches!(c, '"' | '`' | '[' | ']'))
        .to_string()
}

fn extract_using_module(tokens: &[String], from_idx: usize) -> Option<String> {
    find_keyword_next_ident(tokens, from_idx, "USING")
}

fn find_keyword_next_ident(tokens: &[String], from_idx: usize, keyword: &str) -> Option<String> {
    for i in from_idx..tokens.len() {
        if tokens[i].eq_ignore_ascii_case(keyword) {
            if let Some(next) = tokens.get(i + 1) {
                let cleaned = clean_sql_ident(next);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

fn matching_paren(s: &str, open_idx: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((open_idx, i));
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn find_word_ci(s: &str, word: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let wlen = word.len();
    let mut i = 0;
    while i + wlen <= bytes.len() {
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let next_ok = i + wlen == bytes.len()
            || !(bytes[i + wlen].is_ascii_alphanumeric() || bytes[i + wlen] == b'_');
        if prev_ok && next_ok && s[i..i + wlen].eq_ignore_ascii_case(word) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_table_columns_and_refs(stmt: &str) -> (Vec<String>, Vec<String>) {
    let Some(open) = stmt.find('(') else {
        return (Vec::new(), Vec::new());
    };
    let Some((_, close)) = matching_paren(stmt, open) else {
        return (Vec::new(), Vec::new());
    };
    let body = &stmt[open + 1..close];
    let mut cols = Vec::new();
    let mut refs = Vec::new();
    let mut seen_refs = HashSet::new();

    for part in split_top_level_commas(body) {
        let clean = strip_leading_comments(&part).trim();
        if clean.is_empty() {
            continue;
        }
        let words: Vec<&str> = clean.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }

        // Capture any REFERENCES <target_table> inside the column or constraint definition.
        for i in 0..words.len() {
            if words[i].eq_ignore_ascii_case("REFERENCES") {
                if let Some(target_tok) = words.get(i + 1) {
                    let target_name = target_tok.split('(').next().unwrap_or(target_tok);
                    let cleaned = clean_sql_ident(target_name);
                    if !cleaned.is_empty() && seen_refs.insert(cleaned.to_lowercase()) {
                        refs.push(cleaned);
                    }
                }
            }
        }

        let first_upper = words[0].to_ascii_uppercase();
        if matches!(
            first_upper.as_str(),
            "PRIMARY" | "FOREIGN" | "UNIQUE" | "CHECK" | "CONSTRAINT"
        ) {
            continue;
        }
        if first_upper == "TOKENIZE" || clean.starts_with("tokenize=") {
            cols.push(normalize_signature(clean, 40));
            continue;
        }

        let col_name = clean_sql_ident(words[0]);
        if let Some(ty) = words.get(1) {
            let ty_upper = ty.to_ascii_uppercase();
            if matches!(
                ty_upper.as_str(),
                "INTEGER" | "INT" | "TEXT" | "REAL" | "BLOB" | "NUMERIC" | "BOOLEAN" | "BOOL"
                    | "VARCHAR" | "BIGINT" | "SMALLINT" | "FLOAT" | "DOUBLE" | "DATE" | "DATETIME"
                    | "TIMESTAMP" | "UUID" | "JSON" | "JSONB" | "UNINDEXED"
            ) || ty_upper.starts_with("VARCHAR(")
            {
                cols.push(format!("{col_name} {ty_upper}"));
                continue;
            }
        }
        cols.push(col_name);
    }

    (cols, refs)
}

fn split_top_level_commas(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut start = 0usize;
    let bytes = body.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    parts.push(body[start..i].to_string());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if start < body.len() {
        parts.push(body[start..].to_string());
    }
    parts
}
