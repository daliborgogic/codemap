use crate::core::{compute_co_changes, CoChangeRecord, CommitRecord};
use crate::db::locate_git_dir;
use crate::db::queries::{get_meta, set_meta};
use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::fs;
use std::path::Path;
use std::process::Command;

pub const MAX_COMMITS: usize = 300;
pub use crate::core::MAX_FILES_PER_COMMIT;
const LAST_COMMIT_META_KEY: &str = "last_git_commit";

/// Fast HEAD lookup without spawning a subprocess in the common case.
/// Reads `<gitdir>/HEAD` + ref file / `packed-refs`, falling back to `git rev-parse HEAD`
/// only for unusual layouts or worktrees.
pub fn read_git_head(root: &Path) -> Option<String> {
    let git_dir = locate_git_dir(root)?;
    let head_raw = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head_raw.trim();

    if let Some(ref_name) = head.strip_prefix("ref:") {
        let ref_name = ref_name.trim();
        let ref_path = git_dir.join(ref_name);
        if let Ok(hash) = fs::read_to_string(&ref_path) {
            let h = hash.trim();
            if is_hex_hash(h) {
                return Some(h.to_string());
            }
        }
        if let Some(common_dir) = read_commondir(&git_dir) {
            let common_ref = common_dir.join(ref_name);
            if let Ok(hash) = fs::read_to_string(&common_ref) {
                let h = hash.trim();
                if is_hex_hash(h) {
                    return Some(h.to_string());
                }
            }
            if let Some(h) = lookup_packed_ref(&common_dir.join("packed-refs"), ref_name) {
                return Some(h);
            }
        }
        if let Some(h) = lookup_packed_ref(&git_dir.join("packed-refs"), ref_name) {
            return Some(h);
        }
        // Fallback: might be an unborn branch (0 commits) or special ref backend.
        return git_rev_parse_head(root);
    }

    if is_hex_hash(head) {
        return Some(head.to_string());
    }
    git_rev_parse_head(root)
}

fn read_commondir(git_dir: &Path) -> Option<std::path::PathBuf> {
    let raw = fs::read_to_string(git_dir.join("commondir")).ok()?;
    let p = Path::new(raw.trim());
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(git_dir.join(p))
    }
}

fn lookup_packed_ref(packed_path: &Path, ref_name: &str) -> Option<String> {
    let content = fs::read_to_string(packed_path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?;
        if name == ref_name && is_hex_hash(hash) {
            return Some(hash.to_string());
        }
    }
    None
}

fn git_rev_parse_head(root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if is_hex_hash(&s) {
        Some(s)
    } else {
        None
    }
}

fn is_hex_hash(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_ancestor(root: &Path, old_commit: &str, new_commit: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["merge-base", "--is-ancestor", old_commit, new_commit])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Upserts pure `CoChangeRecord` entries inside an existing SQLite transaction.
pub fn upsert_co_changes(
    tx: &Transaction<'_>,
    records: &[CoChangeRecord],
    replace_all: bool,
) -> Result<()> {
    if replace_all {
        tx.execute("DELETE FROM co_changes", [])?;
    }
    if !records.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO co_changes (file_a, file_b, co_commit_count, weight, last_commit_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(file_a, file_b) DO UPDATE SET
                 co_commit_count = co_commit_count + excluded.co_commit_count,
                 weight = weight + excluded.weight,
                 last_commit_at = MAX(last_commit_at, excluded.last_commit_at)",
        )?;
        for rec in records {
            stmt.execute(params![
                rec.file_a,
                rec.file_b,
                rec.co_commit_count,
                rec.weight,
                rec.last_commit_at
            ])?;
        }
    }
    Ok(())
}

/// Incrementally updates `co_changes` from the last 300 git commits.
/// Immediately returns `Ok(false)` without running `git log` when HEAD matches `meta['last_git_commit']`.
/// Rebuilds cleanly if history was rewritten (`rebase` / `amend` / branch switch).
pub fn sync_co_changes(conn: &mut Connection, root: &Path) -> Result<bool> {
    let Some(head) = read_git_head(root) else {
        return Ok(false);
    };

    let last = get_meta(conn, LAST_COMMIT_META_KEY)?;
    if last.as_deref() == Some(head.as_str()) {
        return Ok(false);
    }

    let incremental = match last.as_deref() {
        Some(prev) if is_ancestor(root, prev, &head) => Some(prev.to_string()),
        _ => None,
    };

    let output = match &incremental {
        Some(prev) => Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "log",
                &format!("{prev}..HEAD"),
                &format!("--max-count={MAX_COMMITS}"),
                "--format=@@@%H %ct",
                "--name-only",
            ])
            .output(),
        None => Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "log",
                "-n",
                &MAX_COMMITS.to_string(),
                "--format=@@@%H %ct",
                "--name-only",
            ])
            .output(),
    };

    let Ok(out) = output else {
        return Ok(false);
    };
    if !out.status.success() {
        return Ok(false);
    }

    let log_text = String::from_utf8_lossy(&out.stdout);
    let commits = parse_git_log_commits(&log_text);
    let records = compute_co_changes(&commits);

    let tx = conn.transaction()?;
    upsert_co_changes(&tx, &records, incremental.is_none())?;
    set_meta(&tx, LAST_COMMIT_META_KEY, &head)?;
    tx.commit()?;
    Ok(true)
}

/// Parses `git log --format=@@@%H %ct --name-only` output into pure `CommitRecord` values.
pub fn parse_git_log_commits(log_text: &str) -> Vec<CommitRecord> {
    let mut commits: Vec<CommitRecord> = Vec::new();
    let mut current: Option<CommitRecord> = None;

    for line in log_text.lines() {
        if let Some(header) = line.strip_prefix("@@@") {
            if let Some(c) = current.take() {
                commits.push(c);
            }
            let timestamp = header
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            current = Some(CommitRecord {
                timestamp,
                files: Vec::new(),
            });
        } else {
            let path = line.trim().replace('\\', "/");
            if !path.is_empty() {
                if let Some(ref mut c) = current {
                    c.files.push(path);
                }
            }
        }
    }
    if let Some(c) = current {
        commits.push(c);
    }
    commits
}
