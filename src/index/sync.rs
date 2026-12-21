use crate::core::{
    compute_co_changes, extract_memory_file, normalize_input_path, sha256_hex, CommitRecord,
    ConfigSource, FileInput,
};
use crate::db::ensure_git_excluded;
use crate::db::queries::{set_meta, tokenize_identifier};
use crate::graph::resolver;
use crate::index::git;
use crate::index::scanner::{read_text_if_utf8, scan_repo};
use crate::lang::{ExtractionResult, GrammarRegistry};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncStats {
    pub scanned: usize,
    pub skipped_fast: usize,
    pub skipped_hash: usize,
    pub indexed: usize,
    pub deleted: usize,
    pub git_updated: bool,
}

struct ExistingFile {
    id: i64,
    content_hash: String,
    mtime_ms: i64,
    size_bytes: i64,
}

struct ParsedFile {
    rel_path: String,
    content_hash: String,
    mtime_ms: i64,
    size_bytes: i64,
    language: &'static str,
    line_count: usize,
    extraction: ExtractionResult,
}

struct TouchFile {
    id: i64,
    mtime_ms: i64,
    size_bytes: i64,
}

pub fn sync_repo(conn: &mut Connection, root: &Path, registry: &GrammarRegistry) -> Result<SyncStats> {
    ensure_git_excluded(root)?;

    let scanned_files = scan_repo(root, registry)?;
    let mut stats = SyncStats {
        scanned: scanned_files.len(),
        ..Default::default()
    };

    // Load current files index for O(1) comparison.
    let mut existing: HashMap<String, ExistingFile> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, path, content_hash, mtime_ms, size_bytes FROM files")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                ExistingFile {
                    id: row.get(0)?,
                    content_hash: row.get(2)?,
                    mtime_ms: row.get(3)?,
                    size_bytes: row.get(4)?,
                },
            ))
        })?;
        for row in rows {
            let (path, info) = row?;
            existing.insert(path, info);
        }
    }

    let mut deleted_ids: Vec<i64> = Vec::new();
    for (path, info) in &existing {
        if !scanned_files.contains_key(path) {
            deleted_ids.push(info.id);
        }
    }

    let mut to_touch: Vec<TouchFile> = Vec::new();
    let mut to_upsert: Vec<ParsedFile> = Vec::new();

    for (rel_path, sf) in &scanned_files {
        let prev = existing.get(rel_path);
        if let Some(p) = prev {
            if p.mtime_ms == sf.mtime_ms && p.size_bytes == sf.size_bytes {
                stats.skipped_fast += 1;
                continue;
            }
        }

        let Some(source) = read_text_if_utf8(&sf.abs_path)? else {
            if let Some(p) = prev {
                deleted_ids.push(p.id);
            }
            continue;
        };

        let hash = sha256_hex(source.as_bytes());
        if let Some(p) = prev {
            if p.content_hash == hash {
                stats.skipped_hash += 1;
                to_touch.push(TouchFile {
                    id: p.id,
                    mtime_ms: sf.mtime_ms,
                    size_bytes: sf.size_bytes,
                });
                continue;
            }
        }

        let Some(extractor) = registry.lookup(&sf.ext) else {
            continue;
        };
        let extraction = extractor.extract(&source, &sf.ext)?;
        let line_count = source.lines().count();

        to_upsert.push(ParsedFile {
            rel_path: rel_path.clone(),
            content_hash: hash,
            mtime_ms: sf.mtime_ms,
            size_bytes: sf.size_bytes,
            language: extractor.language_name(),
            line_count,
            extraction,
        });
    }

    stats.deleted = deleted_ids.len();
    stats.indexed = to_upsert.len();

    let graph_changed = !deleted_ids.is_empty() || !to_upsert.is_empty();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    if graph_changed || !to_touch.is_empty() {
        let tx = conn.transaction()?;

        if !deleted_ids.is_empty() {
            let mut del_fts = tx.prepare_cached("DELETE FROM symbols_fts WHERE file_id = ?1")?;
            let mut del_file = tx.prepare_cached("DELETE FROM files WHERE id = ?1")?;
            for id in &deleted_ids {
                del_fts.execute(params![id])?;
                del_file.execute(params![id])?;
            }
        }

        if !to_touch.is_empty() {
            let mut touch_stmt = tx.prepare_cached(
                "UPDATE files SET mtime_ms = ?1, size_bytes = ?2, indexed_at = ?3 WHERE id = ?4",
            )?;
            for tf in &to_touch {
                touch_stmt.execute(params![tf.mtime_ms, tf.size_bytes, now_ms, tf.id])?;
            }
        }

        if !to_upsert.is_empty() {
            let mut upsert_file = tx.prepare_cached(
                "INSERT INTO files (path, content_hash, mtime_ms, size_bytes, language, line_count, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(path) DO UPDATE SET
                     content_hash = excluded.content_hash,
                     mtime_ms = excluded.mtime_ms,
                     size_bytes = excluded.size_bytes,
                     language = excluded.language,
                     line_count = excluded.line_count,
                     indexed_at = excluded.indexed_at
                 RETURNING id",
            )?;
            let mut clear_fts = tx.prepare_cached("DELETE FROM symbols_fts WHERE file_id = ?1")?;
            let mut clear_edges = tx.prepare_cached("DELETE FROM edges WHERE source_file_id = ?1")?;
            let mut clear_syms = tx.prepare_cached("DELETE FROM symbols WHERE file_id = ?1")?;
            let mut ins_sym = tx.prepare_cached(
                "INSERT INTO symbols (file_id, name, kind, signature, start_line, end_line, parent_symbol_id, is_exported)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut ins_edge = tx.prepare_cached(
                "INSERT INTO edges (source_file_id, source_symbol_id, target_name, target_module, target_file_id, kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO symbols_fts (file_path, symbol_name, signature, tokens, symbol_id, file_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;

            for pf in &to_upsert {
                let file_id: i64 = upsert_file.query_row(
                    params![
                        pf.rel_path,
                        pf.content_hash,
                        pf.mtime_ms,
                        pf.size_bytes,
                        pf.language,
                        pf.line_count as i64,
                        now_ms,
                    ],
                    |row| row.get(0),
                )?;

                clear_fts.execute(params![file_id])?;
                clear_edges.execute(params![file_id])?;
                clear_syms.execute(params![file_id])?;

                let mut sym_ids: Vec<i64> = Vec::with_capacity(pf.extraction.symbols.len());
                for sym in &pf.extraction.symbols {
                    let parent_id = sym.parent_index.and_then(|pi| sym_ids.get(pi).copied());
                    ins_sym.execute(params![
                        file_id,
                        sym.name,
                        sym.kind,
                        sym.signature,
                        sym.start_line as i64,
                        sym.end_line as i64,
                        parent_id,
                        if sym.is_exported { 1_i64 } else { 0_i64 },
                    ])?;
                    let sym_id = tx.last_insert_rowid();
                    sym_ids.push(sym_id);

                    let tokens = tokenize_identifier(&format!(
                        "{} {} {}",
                        pf.rel_path, sym.name, sym.signature
                    ));
                    ins_fts.execute(params![
                        pf.rel_path,
                        sym.name,
                        sym.signature,
                        tokens,
                        sym_id,
                        file_id,
                    ])?;
                }

                for edge in &pf.extraction.edges {
                    let src_sym_id = edge
                        .source_symbol_index
                        .and_then(|si| sym_ids.get(si).copied());
                    let target_file_id = if edge.same_file { Some(file_id) } else { None };
                    ins_edge.execute(params![
                        file_id,
                        src_sym_id,
                        edge.target_name,
                        edge.target_module,
                        target_file_id,
                        edge.kind,
                    ])?;
                }
            }
        }

        if graph_changed {
            resolver::resolve_edges(&tx, root)?;
        }

        tx.commit()?;
    }

    stats.git_updated = git::sync_co_changes(conn, root)?;
    Ok(stats)
}

/// Applies an in-memory batch of changed `(path, bytes)`, deleted paths, and commit records
/// directly into SQLite (single transaction) without touching the local filesystem or spawning `git`.
/// Ideal for edge/push indexing (e.g., Cloudflare Container triggered on git push).
pub fn sync_memory_batch(
    conn: &mut Connection,
    changed: &[FileInput],
    deleted_paths: &[String],
    commits: &[CommitRecord],
    head_commit: Option<&str>,
    configs: &dyn ConfigSource,
    registry: &GrammarRegistry,
) -> Result<SyncStats> {
    let mut stats = SyncStats {
        scanned: changed.len(),
        ..Default::default()
    };

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut parsed_files = Vec::new();
    let mut extra_deleted: Vec<String> = Vec::new();

    for input in changed {
        let norm = normalize_input_path(&input.path);
        match extract_memory_file(&norm, &input.bytes, registry)? {
            Some(pf) => parsed_files.push(pf),
            None => extra_deleted.push(norm),
        }
    }

    let mut all_deleted: Vec<String> = deleted_paths
        .iter()
        .map(|p| normalize_input_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    all_deleted.extend(extra_deleted);

    let co_changes = compute_co_changes(commits);
    let has_git = !commits.is_empty() || head_commit.is_some();

    let tx = conn.transaction()?;

    // Remove deleted files (and files that became binary/ignored).
    {
        let mut find_id = tx.prepare_cached("SELECT id FROM files WHERE path = ?1")?;
        let mut del_fts = tx.prepare_cached("DELETE FROM symbols_fts WHERE file_id = ?1")?;
        let mut del_file = tx.prepare_cached("DELETE FROM files WHERE id = ?1")?;
        for rel in &all_deleted {
            if let Some(id) = find_id.query_row([rel], |r| r.get::<_, i64>(0)).optional()? {
                del_fts.execute(params![id])?;
                del_file.execute(params![id])?;
                stats.deleted += 1;
            }
        }
    }

    // Upsert changed files, symbols, edges, and FTS rows.
    if !parsed_files.is_empty() {
        let mut upsert_file = tx.prepare_cached(
            "INSERT INTO files (path, content_hash, mtime_ms, size_bytes, language, line_count, indexed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET
                 content_hash = excluded.content_hash,
                 mtime_ms = excluded.mtime_ms,
                 size_bytes = excluded.size_bytes,
                 language = excluded.language,
                 line_count = excluded.line_count,
                 indexed_at = excluded.indexed_at
             RETURNING id",
        )?;
        let mut clear_fts = tx.prepare_cached("DELETE FROM symbols_fts WHERE file_id = ?1")?;
        let mut clear_edges = tx.prepare_cached("DELETE FROM edges WHERE source_file_id = ?1")?;
        let mut clear_syms = tx.prepare_cached("DELETE FROM symbols WHERE file_id = ?1")?;
        let mut ins_sym = tx.prepare_cached(
            "INSERT INTO symbols (file_id, name, kind, signature, start_line, end_line, parent_symbol_id, is_exported)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut ins_edge = tx.prepare_cached(
            "INSERT INTO edges (source_file_id, source_symbol_id, target_name, target_module, target_file_id, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut ins_fts = tx.prepare_cached(
            "INSERT INTO symbols_fts (file_path, symbol_name, signature, tokens, symbol_id, file_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;

        for pf in &parsed_files {
            let file_id: i64 = upsert_file.query_row(
                params![
                    pf.path,
                    pf.content_hash,
                    0_i64,
                    pf.size_bytes as i64,
                    pf.language,
                    pf.line_count as i64,
                    now_ms,
                ],
                |r| r.get(0),
            )?;
            clear_fts.execute(params![file_id])?;
            clear_edges.execute(params![file_id])?;
            clear_syms.execute(params![file_id])?;

            let mut sym_ids: Vec<i64> = Vec::with_capacity(pf.symbols.len());
            for sym in &pf.symbols {
                let parent_id = sym.parent_index.and_then(|pi| sym_ids.get(pi).copied());
                ins_sym.execute(params![
                    file_id,
                    sym.name,
                    sym.kind,
                    sym.signature,
                    sym.start_line as i64,
                    sym.end_line as i64,
                    parent_id,
                    if sym.is_exported { 1_i64 } else { 0_i64 },
                ])?;
                let sym_id = tx.last_insert_rowid();
                sym_ids.push(sym_id);

                ins_fts.execute(params![
                    pf.path,
                    sym.name,
                    sym.signature,
                    sym.fts_tokens,
                    sym_id,
                    file_id,
                ])?;
            }

            for edge in &pf.edges {
                let src_sym_id = edge
                    .source_symbol_index
                    .and_then(|si| sym_ids.get(si).copied());
                let target_file_id = if edge.same_file { Some(file_id) } else { None };
                ins_edge.execute(params![
                    file_id,
                    src_sym_id,
                    edge.target_name,
                    edge.target_module,
                    target_file_id,
                    edge.kind,
                ])?;
            }
            stats.indexed += 1;
        }
    }

    if stats.indexed > 0 || stats.deleted > 0 {
        resolver::resolve_edges_with_config(&tx, configs)?;
    }

    if !co_changes.is_empty() {
        git::upsert_co_changes(&tx, &co_changes, false)?;
    }
    if let Some(head) = head_commit {
        set_meta(&tx, "last_git_commit", head)?;
    }
    stats.git_updated = has_git;

    tx.commit()?;
    Ok(stats)
}
