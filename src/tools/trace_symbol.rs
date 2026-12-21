use crate::db::queries::{top_co_changes, CoChangeRow};
use crate::index::sync::sync_repo;
use crate::lang::GrammarRegistry;
use crate::tools::budget::{clamp_to_budget, estimate_tokens};
use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

pub const DEFAULT_TRACE_BUDGET: usize = 1200;

#[derive(Debug, Clone)]
pub struct TraceSymbolOptions {
    pub name: String,
    pub depth: u8,
    pub budget: usize,
}

impl Default for TraceSymbolOptions {
    fn default() -> Self {
        Self {
            name: String::new(),
            depth: 1,
            budget: DEFAULT_TRACE_BUDGET,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolDef {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub is_exported: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceEdge {
    pub depth: u8,
    pub file: String,
    pub symbol: Option<String>,
    pub kind: String,
    pub target: String,
    pub line: Option<usize>,
    pub resolved: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoChangeItem {
    pub path: String,
    pub co_commit_count: i64,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceSymbolResult {
    pub query: String,
    pub depth: u8,
    pub budget_tokens: usize,
    pub estimated_tokens: usize,
    pub definition: SymbolDef,
    pub other_matches: Vec<SymbolDef>,
    pub callers: Vec<TraceEdge>,
    pub imported_by: Vec<TraceEdge>,
    pub callees: Vec<TraceEdge>,
    pub imports: Vec<TraceEdge>,
    pub co_changes: Vec<CoChangeItem>,
    pub truncated: bool,
}

impl TraceSymbolResult {
    pub fn render_text_unclamped(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# trace {} [depth={}, ~{}/{} tok]\n",
            self.query, self.depth, self.estimated_tokens, self.budget_tokens
        ));
        let d = &self.definition;
        out.push_str(&format!(
            "def: {}:L{}-L{} [{}] {}\n",
            d.file, d.start_line, d.end_line, d.kind, d.signature
        ));

        if !self.callers.is_empty() {
            out.push_str("\ncallers:\n");
            for e in &self.callers {
                out.push_str(&format_edge(e));
            }
        }
        if !self.imported_by.is_empty() {
            out.push_str("\nimported_by:\n");
            for e in &self.imported_by {
                out.push_str(&format_edge(e));
            }
        }
        if !self.callees.is_empty() {
            out.push_str("\ncallees:\n");
            for e in &self.callees {
                out.push_str(&format_edge(e));
            }
        }
        if !self.imports.is_empty() {
            out.push_str("\nimports:\n");
            for e in &self.imports {
                out.push_str(&format_edge(e));
            }
        }
        if !self.co_changes.is_empty() {
            out.push_str("\nco_changes (top 5):\n");
            for c in &self.co_changes {
                out.push_str(&format!(
                    "  {} ({} commits, w={:.2})\n",
                    c.path, c.co_commit_count, c.weight
                ));
            }
        }
        if !self.other_matches.is_empty() {
            out.push_str("\nother_matches:\n");
            for m in &self.other_matches {
                out.push_str(&format!(
                    "  {}:L{}-L{} [{}] {}\n",
                    m.file, m.start_line, m.end_line, m.kind, m.name
                ));
            }
        }
        if self.truncated {
            out.push_str("\n... (trimmed to fit token budget)\n");
        }
        out
    }

    pub fn render_text(&self) -> String {
        clamp_to_budget(self.render_text_unclamped(), self.budget_tokens)
    }
}

fn format_edge(e: &TraceEdge) -> String {
    let dtag = if e.depth > 1 {
        format!("[d{}] ", e.depth)
    } else {
        String::new()
    };
    let loc = match (&e.symbol, e.line) {
        (Some(sym), Some(line)) => format!("{}:{} (L{})", e.file, sym, line),
        (Some(sym), None) => format!("{}:{}", e.file, sym),
        (None, Some(line)) => format!("{}:L{}", e.file, line),
        (None, None) => e.file.clone(),
    };
    let res_flag = if e.resolved { "" } else { " [unresolved]" };
    format!("  {dtag}[{}] {} -> {}{}\n", e.kind, loc, e.target, res_flag)
}

#[derive(Debug, Clone)]
struct Candidate {
    sym_id: i64,
    file_id: i64,
    def: SymbolDef,
    file_score: f64,
}

pub fn run_trace_symbol(
    conn: &mut Connection,
    root: &Path,
    registry: &GrammarRegistry,
    opts: &TraceSymbolOptions,
) -> Result<TraceSymbolResult> {
    sync_repo(conn, root, registry)?;
    let depth = opts.depth.clamp(1, 2);
    let budget = opts.budget.max(64);
    let raw_query = opts.name.trim();
    if raw_query.is_empty() {
        bail!("symbol name must not be empty");
    }

    // Parse optional `path:symbol` syntax (avoid splitting Rust `::` module paths).
    let (path_filter, sym_name) = parse_target(raw_query);

    let mut stmt = conn.prepare(
        "SELECT s.id, s.file_id, f.path, s.name, s.kind, s.signature, s.start_line, s.end_line, s.is_exported
         FROM symbols s
         INNER JOIN files f ON f.id = s.file_id
         WHERE LOWER(s.name) = LOWER(?1)",
    )?;
    let mut candidates: Vec<Candidate> = stmt
        .query_map(params![sym_name], |r| {
            let file_id: i64 = r.get(1)?;
            Ok(Candidate {
                sym_id: r.get(0)?,
                file_id,
                def: SymbolDef {
                    file: r.get(2)?,
                    name: r.get(3)?,
                    kind: r.get(4)?,
                    signature: r.get(5)?,
                    start_line: r.get::<_, i64>(6)? as usize,
                    end_line: r.get::<_, i64>(7)? as usize,
                    is_exported: r.get::<_, i64>(8)? != 0,
                },
                file_score: 0.0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if let Some(ref pf) = path_filter {
        let pf_norm = pf.replace('\\', "/").to_lowercase();
        candidates.retain(|c| {
            let fp = c.def.file.to_lowercase();
            fp == pf_norm || fp.ends_with(&pf_norm) || fp.contains(&pf_norm)
        });
    }

    // Only compute cheap incoming-edge tie-breaker when disambiguating multiple candidates
    // (avoids running full-repo PageRank on every single `trace` call!).
    if candidates.len() > 1 {
        let mut in_deg = conn.prepare_cached(
            "SELECT COUNT(*) FROM edges WHERE target_file_id = ?1",
        )?;
        for c in &mut candidates {
            let deg: i64 = in_deg.query_row(params![c.file_id], |r| r.get(0))?;
            c.file_score = deg as f64;
        }
    }

    if candidates.is_empty() {
        // Helpful error listing close prefix matches.
        let mut like_stmt = conn.prepare(
            "SELECT DISTINCT f.path, s.name FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE LOWER(s.name) LIKE LOWER(?1)
             ORDER BY s.is_exported DESC, f.path ASC, s.name ASC
             LIMIT 5",
        )?;
        let hints: Vec<String> = like_stmt
            .query_map(params![format!("%{sym_name}%")], |r| {
                Ok(format!("{}:{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .filter_map(Result::ok)
            .collect();
        if hints.is_empty() {
            bail!("symbol '{raw_query}' not found");
        } else {
            bail!("symbol '{raw_query}' not found; did you mean: {}", hints.join(", "));
        }
    }

    // Deterministic sort: exact case match -> exported -> centrality -> path -> start_line
    candidates.sort_by(|a, b| {
        let a_exact = a.def.name == sym_name;
        let b_exact = b.def.name == sym_name;
        b_exact
            .cmp(&a_exact)
            .then_with(|| b.def.is_exported.cmp(&a.def.is_exported))
            .then_with(|| b.file_score.total_cmp(&a.file_score))
            .then_with(|| a.def.file.cmp(&b.def.file))
            .then_with(|| a.def.start_line.cmp(&b.def.start_line))
    });

    let primary = candidates.remove(0);
    let other_matches: Vec<SymbolDef> = candidates.into_iter().take(5).map(|c| c.def).collect();

    // Depth 1: callers pointing to (primary.file_id, primary.def.name)
    let mut callers = query_callers(conn, primary.file_id, &primary.def.name, 1)?;
    let mut imported_by = query_imported_by(conn, primary.file_id, 1)?;
    let mut callees = query_callees(conn, primary.sym_id, 1)?;
    let mut imports = query_imports(conn, primary.file_id, 1)?;

    // Depth 2 expansion (cycle-safe)
    if depth >= 2 {
        let mut seen_callers: HashSet<(String, Option<String>)> = callers
            .iter()
            .map(|e| (e.file.clone(), e.symbol.clone()))
            .collect();
        seen_callers.insert((primary.def.file.clone(), Some(primary.def.name.clone())));

        let d1_caller_syms: Vec<(String, String)> = callers
            .iter()
            .filter_map(|e| e.symbol.as_ref().map(|s| (e.file.clone(), s.clone())))
            .take(8)
            .collect();
        for (cfile, csym) in d1_caller_syms {
            if let Ok(Some(fid)) = find_file_id(conn, &cfile) {
                for e in query_callers(conn, fid, &csym, 2)? {
                    if seen_callers.insert((e.file.clone(), e.symbol.clone())) {
                        callers.push(e);
                    }
                }
            }
        }

        let mut seen_imp_by: HashSet<String> = imported_by.iter().map(|e| e.file.clone()).collect();
        seen_imp_by.insert(primary.def.file.clone());
        let d1_importers: Vec<String> = imported_by.iter().map(|e| e.file.clone()).take(8).collect();
        for imp_file in d1_importers {
            if let Ok(Some(fid)) = find_file_id(conn, &imp_file) {
                for e in query_imported_by(conn, fid, 2)? {
                    if seen_imp_by.insert(e.file.clone()) {
                        imported_by.push(e);
                    }
                }
            }
        }

        let mut seen_callees: HashSet<(String, String)> = callees
            .iter()
            .map(|e| (e.file.clone(), e.target.clone()))
            .collect();
        let d1_callee_targets: Vec<(String, String)> = callees
            .iter()
            .filter(|e| e.resolved)
            .map(|e| (e.file.clone(), e.target.clone()))
            .take(8)
            .collect();
        for (tfile, tname) in d1_callee_targets {
            if let Ok(Some(tsym_id)) = find_symbol_id(conn, &tfile, &tname) {
                for e in query_callees(conn, tsym_id, 2)? {
                    if seen_callees.insert((e.file.clone(), e.target.clone())) {
                        callees.push(e);
                    }
                }
            }
        }

        let mut seen_imports: HashSet<String> = imports.iter().map(|e| e.file.clone()).collect();
        seen_imports.insert(primary.def.file.clone());
        let d1_imports: Vec<String> = imports
            .iter()
            .filter(|e| e.resolved)
            .map(|e| e.file.clone())
            .take(8)
            .collect();
        for tfile in d1_imports {
            if let Ok(Some(fid)) = find_file_id(conn, &tfile) {
                for e in query_imports(conn, fid, 2)? {
                    if seen_imports.insert(e.file.clone()) {
                        imports.push(e);
                    }
                }
            }
        }
    }

    let co_changes: Vec<CoChangeItem> = top_co_changes(conn, &primary.def.file, 5)?
        .into_iter()
        .map(|c: CoChangeRow| CoChangeItem {
            path: c.path,
            co_commit_count: c.co_commit_count,
            weight: (c.weight * 100.0).round() / 100.0,
        })
        .collect();

    let mut result = TraceSymbolResult {
        query: raw_query.to_string(),
        depth,
        budget_tokens: budget,
        estimated_tokens: 0,
        definition: primary.def,
        other_matches,
        callers,
        imported_by,
        callees,
        imports,
        co_changes,
        truncated: false,
    };

    // Enforce strict token budget by trimming lowest-priority items first:
    // other_matches -> depth-2 hops -> unresolved callees -> imports -> imported_by -> callers -> co_changes
    let recalc = |r: &mut TraceSymbolResult| {
        r.estimated_tokens = estimate_tokens(&r.render_text_unclamped());
    };
    recalc(&mut result);

    while result.estimated_tokens > budget {
        if !result.other_matches.is_empty() {
            result.other_matches.pop();
        } else if pop_depth2(&mut result.imports)
            || pop_depth2(&mut result.callees)
            || pop_depth2(&mut result.imported_by)
            || pop_depth2(&mut result.callers)
        {
            // removed depth-2 edge
        } else if pop_unresolved(&mut result.callees) || pop_unresolved(&mut result.imports) {
            // removed unresolved edge
        } else if result.imports.len() > 3 {
            result.imports.pop();
        } else if result.imported_by.len() > 3 {
            result.imported_by.pop();
        } else if result.callees.len() > 3 {
            result.callees.pop();
        } else if result.callers.len() > 3 {
            result.callers.pop();
        } else if !result.imports.is_empty() {
            result.imports.pop();
        } else if !result.imported_by.is_empty() {
            result.imported_by.pop();
        } else if !result.callees.is_empty() {
            result.callees.pop();
        } else if !result.callers.is_empty() {
            result.callers.pop();
        } else if !result.co_changes.is_empty() {
            result.co_changes.pop();
        } else {
            break;
        }
        result.truncated = true;
        recalc(&mut result);
    }

    recalc(&mut result);
    Ok(result)
}

fn pop_depth2(list: &mut Vec<TraceEdge>) -> bool {
    if let Some(pos) = list.iter().rposition(|e| e.depth >= 2) {
        list.remove(pos);
        true
    } else {
        false
    }
}

fn pop_unresolved(list: &mut Vec<TraceEdge>) -> bool {
    if let Some(pos) = list.iter().rposition(|e| !e.resolved) {
        list.remove(pos);
        true
    } else {
        false
    }
}

fn parse_target(raw: &str) -> (Option<String>, String) {
    // Only treat single `:` as `path:symbol`, preserving Rust `::` module separators.
    if let Some(pos) = raw.rfind(':') {
        let prev_is_colon = pos > 0 && raw.as_bytes()[pos - 1] == b':';
        let next_is_colon = pos + 1 < raw.len() && raw.as_bytes()[pos + 1] == b':';
        if !prev_is_colon && !next_is_colon {
            let p = raw[..pos].trim();
            let s = raw[pos + 1..].trim();
            if !p.is_empty() && !s.is_empty() {
                return (Some(p.to_string()), s.to_string());
            }
        }
    }
    let sym = raw.rsplit("::").next().unwrap_or(raw).to_string();
    (None, sym)
}

fn find_file_id(conn: &Connection, path: &str) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row("SELECT id FROM files WHERE path = ?1", [path], |r| r.get(0))
        .optional()?)
}

fn find_symbol_id(conn: &Connection, path: &str, name: &str) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT s.id FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.path = ?1 AND LOWER(s.name) = LOWER(?2)
             ORDER BY s.is_exported DESC, s.start_line ASC LIMIT 1",
            params![path, name],
            |r| r.get(0),
        )
        .optional()?)
}

fn query_callers(conn: &Connection, target_file_id: i64, target_name: &str, depth: u8) -> Result<Vec<TraceEdge>> {
    let mut stmt = conn.prepare(
        "SELECT sf.path, ss.name, ss.start_line, e.kind, e.target_name
         FROM edges e
         INNER JOIN files sf ON sf.id = e.source_file_id
         LEFT JOIN symbols ss ON ss.id = e.source_symbol_id
         WHERE e.target_file_id = ?1
           AND e.kind IN ('calls', 'extends', 'implements', 'references')
           AND LOWER(e.target_name) = LOWER(?2)
         ORDER BY sf.path ASC, COALESCE(ss.start_line, 0) ASC, COALESCE(ss.name, '') ASC",
    )?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let rows = stmt.query_map(params![target_file_id, target_name], |r| {
        Ok(TraceEdge {
            depth,
            file: r.get(0)?,
            symbol: r.get(1)?,
            line: r.get::<_, Option<i64>>(2)?.map(|v| v as usize),
            kind: r.get(3)?,
            target: r.get(4)?,
            resolved: true,
        })
    })?;
    for row in rows {
        let e = row?;
        if seen.insert((e.file.clone(), e.symbol.clone(), e.kind.clone())) {
            out.push(e);
        }
    }
    Ok(out)
}

fn query_imported_by(conn: &Connection, target_file_id: i64, depth: u8) -> Result<Vec<TraceEdge>> {
    let mut stmt = conn.prepare(
        "SELECT sf.path, e.target_name
         FROM edges e
         INNER JOIN files sf ON sf.id = e.source_file_id
         WHERE e.target_file_id = ?1 AND e.kind = 'imports' AND e.source_file_id != ?1
         ORDER BY sf.path ASC, e.target_name ASC",
    )?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let rows = stmt.query_map(params![target_file_id], |r| {
        Ok(TraceEdge {
            depth,
            file: r.get(0)?,
            symbol: None,
            line: None,
            kind: "imports".to_string(),
            target: r.get(1)?,
            resolved: true,
        })
    })?;
    for row in rows {
        let e = row?;
        if seen.insert(e.file.clone()) {
            out.push(e);
        }
    }
    Ok(out)
}

const MAX_UNRESOLVED_CALLEES: usize = 5;

const GENERIC_CALLEE_STOPLIST: &[&str] = &[
    "new",
    "from",
    "into",
    "default",
    "clone",
    "map",
    "filter",
    "get",
    "set",
    "push",
    "pop",
    "len",
    "to_string",
    "tostring",
    "ok",
    "err",
    "some",
    "none",
    "unwrap",
    "expect",
    "is_empty",
    "contains",
    "insert",
    "remove",
    "iter",
    "collect",
    "join",
    "split",
    "trim",
    "format",
    "log",
    "warn",
    "error",
    "info",
    "debug",
];

fn query_callees(
    conn: &Connection,
    source_sym_id: i64,
    depth: u8,
) -> Result<Vec<TraceEdge>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(tf.path, ''), e.target_name, e.kind, e.target_file_id IS NOT NULL
         FROM edges e
         LEFT JOIN files tf ON tf.id = e.target_file_id
         WHERE e.source_symbol_id = ?1
           AND e.kind IN ('calls', 'extends', 'implements', 'references')
         ORDER BY (e.target_file_id IS NOT NULL) DESC, COALESCE(tf.path, '') ASC, e.target_name ASC",
    )?;
    let mut sym_exists =
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM symbols WHERE LOWER(name) = ?1)")?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut unresolved_count = 0usize;
    let rows = stmt.query_map(params![source_sym_id], |r| {
        let path: String = r.get(0)?;
        let target: String = r.get(1)?;
        let kind: String = r.get(2)?;
        let resolved: bool = r.get(3)?;
        Ok(TraceEdge {
            depth,
            file: if path.is_empty() { "<external/dynamic>".to_string() } else { path },
            symbol: None,
            line: None,
            kind,
            target,
            resolved,
        })
    })?;
    for row in rows {
        let e = row?;
        if !e.resolved {
            if unresolved_count >= MAX_UNRESOLVED_CALLEES {
                continue;
            }
            let lower = e.target.to_lowercase();
            if GENERIC_CALLEE_STOPLIST.contains(&lower.as_str()) {
                continue;
            }
            // Uses `idx_symbols_lower_name` index — microsecond lookup per unique candidate.
            let exists: i64 = sym_exists.query_row(params![lower], |r| r.get(0))?;
            if exists == 0 {
                continue;
            }
        }
        if seen.insert((e.file.clone(), e.target.clone(), e.kind.clone())) {
            if !e.resolved {
                unresolved_count += 1;
            }
            out.push(e);
        }
    }
    Ok(out)
}

fn query_imports(conn: &Connection, source_file_id: i64, depth: u8) -> Result<Vec<TraceEdge>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(tf.path, e.target_module, e.target_name), e.target_name, e.target_file_id IS NOT NULL
         FROM edges e
         LEFT JOIN files tf ON tf.id = e.target_file_id
         WHERE e.source_file_id = ?1 AND e.kind = 'imports'
         ORDER BY (e.target_file_id IS NOT NULL) DESC, 1 ASC, e.target_name ASC",
    )?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let rows = stmt.query_map(params![source_file_id], |r| {
        Ok(TraceEdge {
            depth,
            file: r.get(0)?,
            symbol: None,
            line: None,
            kind: "imports".to_string(),
            target: r.get(1)?,
            resolved: r.get(2)?,
        })
    })?;
    for row in rows {
        let e = row?;
        if seen.insert(e.file.clone()) {
            out.push(e);
        }
    }
    Ok(out)
}
