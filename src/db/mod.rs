pub mod queries;

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: &str = "2";
const SCHEMA_SQL: &str = include_str!("schema.sql");
const EXCLUDE_PATTERN: &str = ".code-map.db*";

/// Opens (or creates) the SQLite database at `db_path`, enables WAL + foreign keys,
/// and ensures the schema matches `SCHEMA_VERSION`.
pub fn open_db(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db directory {}", parent.display()))?;
        }
    }

    let conn = Connection::open(db_path)
        .with_context(|| format!("failed to open sqlite db at {}", db_path.display()))?;

    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )
    .context("failed to apply sqlite pragmas")?;

    let needs_rebuild = match table_exists(&conn, "meta")? {
        true => {
            let ver: Option<String> = queries::get_meta(&conn, "schema_version")?;
            ver.as_deref().is_some_and(|v| v != SCHEMA_VERSION)
        }
        false => false,
    };

    if needs_rebuild {
        conn.execute_batch(
            "DROP TABLE IF EXISTS symbols_fts;
             DROP TABLE IF EXISTS co_changes;
             DROP TABLE IF EXISTS edges;
             DROP TABLE IF EXISTS symbols;
             DROP TABLE IF EXISTS files;
             DROP TABLE IF EXISTS meta;",
        )
        .context("failed to drop outdated schema")?;
    }

    conn.execute_batch(SCHEMA_SQL)
        .context("failed to initialize sqlite schema")?;
    queries::set_meta(&conn, "schema_version", SCHEMA_VERSION)?;

    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

/// Locates the `.git` directory for `root`, handling both standard directories
/// and worktree/submodule `gitdir:` pointer files.
pub fn locate_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let rel = content.strip_prefix("gitdir:")?.trim();
        let path = PathBuf::from(rel);
        if path.is_absolute() {
            return Some(path);
        }
        return Some(root.join(path));
    }
    None
}

/// Ensures `.code-map.db*` is ignored via `<gitdir>/info/exclude` so foreign
/// repositories' tracked `.gitignore` files are never dirtied.
pub fn ensure_git_excluded(root: &Path) -> Result<()> {
    let Some(git_dir) = locate_git_dir(root) else {
        return Ok(());
    };
    let info_dir = git_dir.join("info");
    if !info_dir.exists() {
        fs::create_dir_all(&info_dir).ok();
    }
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == EXCLUDE_PATTERN) {
        return Ok(());
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(EXCLUDE_PATTERN);
    updated.push('\n');

    fs::write(&exclude_path, updated)
        .with_context(|| format!("failed to update {}", exclude_path.display()))?;
    Ok(())
}
