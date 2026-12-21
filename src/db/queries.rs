use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeSet;

#[derive(Debug, Clone)]
pub struct FileRow {
    pub id: i64,
    pub path: String,
    pub content_hash: String,
    pub mtime_ms: i64,
    pub size_bytes: i64,
    pub language: String,
    pub line_count: usize,
}

#[derive(Debug, Clone)]
pub struct SymbolRow {
    pub id: i64,
    pub file_id: i64,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub parent_symbol_id: Option<i64>,
    pub is_exported: bool,
}

#[derive(Debug, Clone)]
pub struct EdgeRow {
    pub id: i64,
    pub source_file_id: i64,
    pub source_symbol_id: Option<i64>,
    pub target_name: String,
    pub target_module: Option<String>,
    pub target_file_id: Option<i64>,
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct CoChangeRow {
    pub path: String,
    pub co_commit_count: i64,
    pub weight: f64,
    pub last_commit_at: i64,
}

#[derive(Debug, Clone)]
pub struct FtsHit {
    pub file_id: i64,
    pub symbol_id: i64,
    pub score: f64,
}

pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    let val = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(val)
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Splits paths, camelCase, PascalCase, snake_case, kebab-case, and `::` into
/// lowercase whitespace-delimited tokens for FTS5 indexing.
pub fn tokenize_identifier(input: &str) -> String {
    let mut tokens: BTreeSet<String> = BTreeSet::new();
    let mut current = String::new();
    let chars: Vec<char> = input.chars().collect();

    let flush = |buf: &mut String, out: &mut BTreeSet<String>| {
        if !buf.is_empty() {
            let lower = buf.to_lowercase();
            if lower.len() >= 2 || lower.chars().all(|c| c.is_ascii_alphanumeric()) {
                out.insert(lower);
            }
            buf.clear();
        }
    };

    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_alphanumeric() {
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let next = chars.get(i + 1).copied();

            let is_camel_boundary = match prev {
                Some(p) => {
                    (p.is_ascii_lowercase() && ch.is_ascii_uppercase())
                        || (p.is_ascii_uppercase()
                            && ch.is_ascii_uppercase()
                            && next.is_some_and(|n| n.is_ascii_lowercase()))
                        || (p.is_ascii_alphabetic() && ch.is_ascii_digit())
                        || (p.is_ascii_digit() && ch.is_ascii_alphabetic())
                }
                None => false,
            };

            if is_camel_boundary {
                flush(&mut current, &mut tokens);
            }
            current.push(ch);
        } else {
            flush(&mut current, &mut tokens);
        }
    }
    flush(&mut current, &mut tokens);

    // Also retain underscore-joined identifiers as lowercased whole tokens when present.
    for part in input.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if part.contains('_') && part.len() >= 3 {
            tokens.insert(part.to_lowercase());
        }
    }

    tokens.into_iter().collect::<Vec<_>>().join(" ")
}

/// Converts arbitrary user input (e.g. `src/map-repo.ts`, `foo::bar`, `myFunc()`)
/// into a safe FTS5 MATCH expression using prefix matching.
pub fn build_safe_fts_query(raw: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for part in raw.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if part.is_empty() {
            continue;
        }
        let lower = part.to_lowercase();
        if seen.insert(lower.clone()) {
            terms.push(format!("\"{}\"*", lower));
        }
        // Also split camelCase sub-tokens for better recall on queries like `syncRepo`
        for sub in tokenize_identifier(part).split_whitespace() {
            if sub.len() >= 2 && seen.insert(sub.to_string()) {
                terms.push(format!("\"{}\"*", sub));
            }
        }
    }

    if terms.is_empty() {
        return None;
    }

    Some(terms.join(" OR "))
}

pub fn load_all_files(conn: &Connection) -> Result<Vec<FileRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, content_hash, mtime_ms, size_bytes, language, line_count
         FROM files ORDER BY path ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(FileRow {
                id: row.get(0)?,
                path: row.get(1)?,
                content_hash: row.get(2)?,
                mtime_ms: row.get(3)?,
                size_bytes: row.get(4)?,
                language: row.get(5)?,
                line_count: row.get::<_, i64>(6)? as usize,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn load_all_symbols(conn: &Connection) -> Result<Vec<SymbolRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, file_id, name, kind, signature, start_line, end_line, parent_symbol_id, is_exported
         FROM symbols ORDER BY file_id ASC, start_line ASC, id ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(SymbolRow {
                id: row.get(0)?,
                file_id: row.get(1)?,
                name: row.get(2)?,
                kind: row.get(3)?,
                signature: row.get(4)?,
                start_line: row.get::<_, i64>(5)? as usize,
                end_line: row.get::<_, i64>(6)? as usize,
                parent_symbol_id: row.get(7)?,
                is_exported: row.get::<_, i64>(8)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn load_all_edges(conn: &Connection) -> Result<Vec<EdgeRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, source_file_id, source_symbol_id, target_name, target_module, target_file_id, kind
         FROM edges ORDER BY id ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(EdgeRow {
                id: row.get(0)?,
                source_file_id: row.get(1)?,
                source_symbol_id: row.get(2)?,
                target_name: row.get(3)?,
                target_module: row.get(4)?,
                target_file_id: row.get(5)?,
                kind: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Aggregated resolved file-to-file edges for fast PageRank on large repositories
/// (skips tens of thousands of unresolved external/dynamic calls directly in SQLite).
pub fn load_resolved_file_edges(conn: &Connection) -> Result<Vec<(i64, i64, String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT source_file_id, target_file_id, kind, COUNT(*)
         FROM edges
         WHERE target_file_id IS NOT NULL AND source_file_id != target_file_id
         GROUP BY source_file_id, target_file_id, kind",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn count_total_symbols(conn: &Connection) -> Result<usize> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))?;
    Ok(count.max(0) as usize)
}

pub fn load_exported_counts_by_file(conn: &Connection) -> Result<std::collections::HashMap<i64, usize>> {
    let mut stmt = conn.prepare(
        "SELECT file_id, COUNT(*) FROM symbols WHERE is_exported != 0 GROUP BY file_id",
    )?;
    let mut map = std::collections::HashMap::new();
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (fid, cnt) = row?;
        map.insert(fid, cnt.max(0) as usize);
    }
    Ok(map)
}

pub fn load_symbols_for_files(conn: &Connection, file_ids: &[i64]) -> Result<Vec<SymbolRow>> {
    if file_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = std::iter::repeat("?")
        .take(file_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id, file_id, name, kind, signature, start_line, end_line, parent_symbol_id, is_exported
         FROM symbols WHERE file_id IN ({placeholders})
         ORDER BY file_id ASC, start_line ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(file_ids.iter()), |row| {
            Ok(SymbolRow {
                id: row.get(0)?,
                file_id: row.get(1)?,
                name: row.get(2)?,
                kind: row.get(3)?,
                signature: row.get(4)?,
                start_line: row.get::<_, i64>(5)? as usize,
                end_line: row.get::<_, i64>(6)? as usize,
                parent_symbol_id: row.get(7)?,
                is_exported: row.get::<_, i64>(8)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn search_fts(conn: &Connection, raw_query: &str, limit: usize) -> Result<Vec<FtsHit>> {
    let Some(match_expr) = build_safe_fts_query(raw_query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(
        "SELECT file_id, symbol_id, bm25(symbols_fts, 2.0, 5.0, 1.5, 2.0) AS rank
         FROM symbols_fts
         WHERE symbols_fts MATCH ?1
         ORDER BY rank ASC, file_id ASC, symbol_id ASC
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![match_expr, limit as i64], |row| {
            let file_id: i64 = row.get(0)?;
            let symbol_id: i64 = row.get(1)?;
            let bm25: f64 = row.get(2)?;
            // SQLite bm25() returns lower (more negative) values for better matches.
            let score = (-bm25).max(0.01);
            Ok(FtsHit {
                file_id,
                symbol_id,
                score,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn top_co_changes(conn: &Connection, file_path: &str, limit: usize) -> Result<Vec<CoChangeRow>> {
    let mut stmt = conn.prepare(
        "SELECT
             CASE WHEN c.file_a = ?1 THEN c.file_b ELSE c.file_a END AS other_path,
             c.co_commit_count,
             c.weight,
             c.last_commit_at
         FROM co_changes c
         INNER JOIN files f ON f.path = CASE WHEN c.file_a = ?1 THEN c.file_b ELSE c.file_a END
         WHERE c.file_a = ?1 OR c.file_b = ?1
         ORDER BY c.co_commit_count DESC, c.weight DESC, other_path ASC
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![file_path, limit as i64], |row| {
            Ok(CoChangeRow {
                path: row.get(0)?,
                co_commit_count: row.get(1)?,
                weight: row.get(2)?,
                last_commit_at: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
