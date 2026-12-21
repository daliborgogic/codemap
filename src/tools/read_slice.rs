use crate::index::sync::sync_repo;
use crate::lang::GrammarRegistry;
use crate::tools::budget::estimate_tokens;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::fs;
use std::path::Path;

pub const DEFAULT_CONTEXT_LINES: usize = 3;
pub const DEFAULT_MAX_SLICE_LINES: usize = 200;

#[derive(Debug, Clone)]
pub struct ReadSliceOptions {
    pub file: String,
    pub symbol: Option<String>,
    pub lines: Option<(usize, usize)>,
    pub context: usize,
    pub with_imports: bool,
    pub force: bool,
    pub max_lines: usize,
}

impl Default for ReadSliceOptions {
    fn default() -> Self {
        Self {
            file: String::new(),
            symbol: None,
            lines: None,
            context: DEFAULT_CONTEXT_LINES,
            with_imports: false,
            force: false,
            max_lines: DEFAULT_MAX_SLICE_LINES,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OutlineItem {
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadSliceResult {
    pub file: String,
    pub symbol: Option<String>,
    pub requested_start: usize,
    pub requested_end: usize,
    pub actual_start: usize,
    pub actual_end: usize,
    pub total_file_lines: usize,
    pub outline_only: bool,
    pub imports_header: Option<String>,
    pub outline: Vec<OutlineItem>,
    pub content: Option<String>,
    pub hint: Option<String>,
    pub estimated_tokens: usize,
}

impl ReadSliceResult {
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        match &self.symbol {
            Some(sym) => out.push_str(&format!(
                "# {} :: {} [L{}-L{} of {}L]\n",
                self.file, sym, self.actual_start, self.actual_end, self.total_file_lines
            )),
            None => out.push_str(&format!(
                "# {} [L{}-L{} of {}L]\n",
                self.file, self.actual_start, self.actual_end, self.total_file_lines
            )),
        }

        if let Some(ref imps) = self.imports_header {
            out.push_str("--- imports ---\n");
            out.push_str(imps);
            if !imps.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("--- slice ---\n");
        }

        if self.outline_only {
            out.push_str(&format!(
                "NOTE: requested slice spans {} lines (over limit). Showing outline instead:\n",
                self.requested_end.saturating_sub(self.requested_start) + 1
            ));
            for item in &self.outline {
                out.push_str(&format!(
                    "  L{}-L{} [{}] {}\n",
                    item.start_line, item.end_line, item.kind, item.signature
                ));
            }
            if let Some(ref h) = self.hint {
                out.push_str(&format!("hint: {h}\n"));
            }
        } else if let Some(ref content) = self.content {
            out.push_str(content);
            if !content.ends_with('\n') {
                out.push('\n');
            }
        }

        out
    }
}

pub fn run_read_slice(
    conn: &mut Connection,
    root: &Path,
    registry: &GrammarRegistry,
    opts: &ReadSliceOptions,
) -> Result<ReadSliceResult> {
    sync_repo(conn, root, registry)?;

    // Resolve and verify path stays inside `root`.
    let candidate = if Path::new(&opts.file).is_absolute() {
        Path::new(&opts.file).to_path_buf()
    } else {
        root.join(&opts.file)
    };
    let canon_root = root
        .canonicalize()
        .with_context(|| format!("failed to canonicalize root {}", root.display()))?;
    let canon_file = candidate
        .canonicalize()
        .with_context(|| format!("file not found: {}", opts.file))?;
    let rel_path = canon_file
        .strip_prefix(&canon_root)
        .map_err(|_| anyhow::anyhow!("path escapes repository root: {}", opts.file))?;
    let rel_str = rel_path
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");

    let raw = fs::read_to_string(&canon_file)
        .with_context(|| format!("failed to read {}", canon_file.display()))?;
    let file_lines: Vec<&str> = raw.lines().collect();
    let total_lines = file_lines.len();
    if total_lines == 0 {
        bail!("file '{}' is empty", rel_str);
    }

    let file_id: Option<i64> = conn
        .query_row("SELECT id FROM files WHERE path = ?1", [&rel_str], |r| {
            r.get(0)
        })
        .optional()?;

    let (req_start, req_end, matched_sym_id, matched_sym_label) = match (&opts.symbol, opts.lines) {
        (Some(sym_query), None) => {
            let Some(fid) = file_id else {
                bail!("file '{rel_str}' is not indexed; use --lines to read directly");
            };
            let (id, name, s, e) = lookup_symbol_in_file(conn, fid, sym_query, &rel_str)?;
            (s, e, Some(id), Some(name))
        }
        (None, Some((s, e))) => {
            if s == 0 || e == 0 || s > e {
                bail!("invalid line range {s}-{e} (expected 1-based start <= end)");
            }
            (s.min(total_lines), e.min(total_lines), None, None)
        }
        (Some(_), Some(_)) => {
            bail!("specify either --symbol or --lines, not both");
        }
        (None, None) => {
            bail!("specify --symbol <name> or --lines <start-end>");
        }
    };

    let span = req_end.saturating_sub(req_start) + 1;
    let max_lines = opts.max_lines.max(10);

    // Optional imports header (explicit --with-imports, or concise top import block <= 8 lines / 400 chars).
    let imports_header = extract_imports_header(&file_lines, req_start, opts.with_imports, opts.context);

    // Guard for large symbols/slices (> max_lines): never dump blindly, never prompt on stdin.
    if span > max_lines && !opts.force {
        let outline = build_outline(conn, file_id, matched_sym_id, req_start, req_end, &file_lines)?;
        let hint = match &matched_sym_label {
            Some(sym) => format!(
                "pass --symbol <child> or --lines <start-end> for a narrower slice, or --force to read all {span} lines of '{sym}'"
            ),
            None => format!(
                "pass --lines <start-end> (<= {max_lines}L) or --force to read all {span} lines"
            ),
        };
        let mut res = ReadSliceResult {
            file: rel_str,
            symbol: matched_sym_label,
            requested_start: req_start,
            requested_end: req_end,
            actual_start: req_start,
            actual_end: req_end,
            total_file_lines: total_lines,
            outline_only: true,
            imports_header,
            outline,
            content: None,
            hint: Some(hint),
            estimated_tokens: 0,
        };
        res.estimated_tokens = estimate_tokens(&res.render_text());
        return Ok(res);
    }

    let actual_start = req_start.saturating_sub(opts.context).max(1);
    let actual_end = (req_end + opts.context).min(total_lines);
    let width = actual_end.to_string().len().max(2);

    let mut content = String::new();
    for line_no in actual_start..=actual_end {
        let text = file_lines[line_no - 1];
        content.push_str(&format!("{line_no:>width$} | {text}\n"));
    }

    let mut res = ReadSliceResult {
        file: rel_str,
        symbol: matched_sym_label,
        requested_start: req_start,
        requested_end: req_end,
        actual_start,
        actual_end,
        total_file_lines: total_lines,
        outline_only: false,
        imports_header,
        outline: Vec::new(),
        content: Some(content),
        hint: None,
        estimated_tokens: 0,
    };
    res.estimated_tokens = estimate_tokens(&res.render_text());
    Ok(res)
}

fn lookup_symbol_in_file(
    conn: &Connection,
    file_id: i64,
    sym_query: &str,
    rel_path: &str,
) -> Result<(i64, String, usize, usize)> {
    // Support optional `Parent::child` or `Parent.child` syntax.
    let (parent_filter, child_name) = if let Some((p, c)) = sym_query.rsplit_once("::") {
        (Some(p.trim()), c.trim())
    } else if let Some((p, c)) = sym_query.rsplit_once('.') {
        (Some(p.trim()), c.trim())
    } else {
        (None, sym_query.trim())
    };

    let row: Option<(i64, String, i64, i64)> = if let Some(parent) = parent_filter {
        conn.query_row(
            "SELECT c.id, c.name, c.start_line, c.end_line
             FROM symbols c
             INNER JOIN symbols p ON p.id = c.parent_symbol_id
             WHERE c.file_id = ?1 AND LOWER(p.name) LIKE LOWER(?2) AND LOWER(c.name) = LOWER(?3)
             ORDER BY c.start_line ASC LIMIT 1",
            params![file_id, format!("%{parent}%"), child_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT id, name, start_line, end_line
             FROM symbols
             WHERE file_id = ?1 AND LOWER(name) = LOWER(?2)
             ORDER BY (parent_symbol_id IS NULL) DESC, is_exported DESC, start_line ASC
             LIMIT 1",
            params![file_id, child_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
    };

    match row {
        Some((id, name, s, e)) => Ok((id, name, s as usize, e as usize)),
        None => {
            let mut stmt = conn.prepare(
                "SELECT name FROM symbols WHERE file_id = ?1 ORDER BY start_line ASC LIMIT 12",
            )?;
            let names: Vec<String> = stmt
                .query_map(params![file_id], |r| r.get(0))?
                .filter_map(Result::ok)
                .collect();
            bail!(
                "symbol '{sym_query}' not found in '{rel_path}'. Available: {}",
                names.join(", ")
            );
        }
    }
}

fn build_outline(
    conn: &Connection,
    file_id: Option<i64>,
    parent_sym_id: Option<i64>,
    req_start: usize,
    req_end: usize,
    file_lines: &[&str],
) -> Result<Vec<OutlineItem>> {
    let mut items = Vec::new();
    if let Some(fid) = file_id {
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, signature, start_line, end_line, parent_symbol_id
             FROM symbols
             WHERE file_id = ?1 AND start_line >= ?2 AND end_line <= ?3
             ORDER BY start_line ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![fid, req_start as i64, req_end as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? as usize,
                    r.get::<_, i64>(5)? as usize,
                    r.get::<_, Option<i64>>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (id, name, kind, sig, s, e, _pid) in rows {
            if Some(id) == parent_sym_id {
                continue;
            }
            items.push(OutlineItem {
                name,
                kind,
                signature: sig,
                start_line: s,
                end_line: e,
            });
        }
    }

    // Fallback when a giant function has no nested symbols: chunk into ~60-line section previews.
    if items.is_empty() {
        let step = 60usize;
        let mut cur = req_start;
        while cur <= req_end {
            let end = (cur + step - 1).min(req_end);
            let preview = file_lines
                .get(cur - 1)
                .map(|l| l.trim())
                .unwrap_or("")
                .chars()
                .take(80)
                .collect::<String>();
            items.push(OutlineItem {
                name: format!("section_{cur}_{end}"),
                kind: "section".to_string(),
                signature: preview,
                start_line: cur,
                end_line: end,
            });
            cur = end + 1;
        }
    }

    Ok(items)
}

fn extract_imports_header(
    file_lines: &[&str],
    slice_start: usize,
    explicit: bool,
    context: usize,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let max_scan = file_lines.len().min(60);
    let mut in_block = false;
    let mut last_import_line = 0usize;

    for (idx, line) in file_lines.iter().take(max_scan).enumerate() {
        let t = line.trim();
        let line_no = idx + 1;
        if in_block {
            lines.push(format!("{line_no:>3} | {line}"));
            last_import_line = line_no;
            if t.contains(';') || t.contains("} from") || t.contains("from '") || t.contains("from \"") {
                in_block = false;
            }
            continue;
        }
        if t.starts_with("import ")
            || t.starts_with("use ")
            || t.starts_with("pub use ")
            || t.starts_with("mod ")
            || t.starts_with("pub mod ")
            || t.starts_with("const ") && t.contains("require(")
        {
            lines.push(format!("{line_no:>3} | {line}"));
            last_import_line = line_no;
            if !t.contains(';') && (t.starts_with("import ") && t.contains('{') && !t.contains('}')) {
                in_block = true;
            }
        }
    }

    if lines.is_empty() {
        return None;
    }
    // Skip redundant imports header if it overlaps the slice we're already displaying.
    let actual_start = slice_start.saturating_sub(context).max(1);
    if !explicit && last_import_line >= actual_start {
        return None;
    }

    let joined = lines.join("\n");
    if explicit {
        Some(joined)
    } else if lines.len() <= 8 && joined.chars().count() <= 400 {
        Some(joined)
    } else {
        None
    }
}
