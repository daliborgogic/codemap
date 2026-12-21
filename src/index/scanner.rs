use crate::lang::GrammarRegistry;
use anyhow::Result;
use ignore::WalkBuilder;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024; // 2 MB cap
const BINARY_PROBE_BYTES: usize = 8192;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    "target",
    ".next",
    ".nuxt",
    ".output",
    ".cache",
    "coverage",
    "vendor",
    ".venv",
    "__pycache__",
];

const SKIP_FILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "cargo.lock",
    "bun.lock",
    "bun.lockb",
    "poetry.lock",
    "composer.lock",
    "gemfile.lock",
];

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub ext: String,
    pub mtime_ms: i64,
    pub size_bytes: i64,
}

/// Scans `root` respecting `.gitignore` and `.git/info/exclude`, skipping generated/vendor
/// directories, lockfiles, DB files, minified/sourcemap assets, oversized files, and
/// extensions not registered in `registry`.
pub fn scan_repo(root: &Path, registry: &GrammarRegistry) -> Result<BTreeMap<String, ScannedFile>> {
    let mut out = BTreeMap::new();

    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .ignore(true)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !SKIP_DIRS.iter().any(|d| name.eq_ignore_ascii_case(d));
            }
            if name.starts_with(".code-map.db") {
                return false;
            }
            true
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let abs_path = entry.path();
        let file_name = entry.file_name().to_string_lossy();
        let file_name_lower = file_name.to_ascii_lowercase();

        if SKIP_FILES.iter().any(|f| *f == file_name_lower)
            || file_name_lower.ends_with(".min.js")
            || file_name_lower.ends_with(".min.css")
            || file_name_lower.ends_with(".map")
            || file_name_lower.ends_with(".d.ts.map")
        {
            continue;
        }

        let Some(ext) = abs_path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let ext_lower = ext.to_ascii_lowercase();
        if !registry.is_supported(&ext_lower) {
            continue;
        }

        let Ok(meta) = fs::metadata(abs_path) else {
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }

        let Ok(rel) = abs_path.strip_prefix(root) else {
            continue;
        };
        let rel_path = normalize_rel_path(rel);
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        out.insert(
            rel_path.clone(),
            ScannedFile {
                abs_path: abs_path.to_path_buf(),
                rel_path,
                ext: ext_lower,
                mtime_ms,
                size_bytes: meta.len() as i64,
            },
        );
    }

    Ok(out)
}

pub fn normalize_rel_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Reads a file as UTF-8 text, returning `Ok(None)` if it looks binary (NUL byte
/// in the first 8 KB or invalid UTF-8).
pub fn read_text_if_utf8(path: &Path) -> Result<Option<String>> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    if bytes[..probe_len].contains(&0) {
        return Ok(None);
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(Some(s)),
        Err(_) => Ok(None),
    }
}
