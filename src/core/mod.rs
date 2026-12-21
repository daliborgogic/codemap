//! Pure, filesystem-free and subprocess-free indexing core.
//!
//! Designed so the exact same Rust extraction, edge resolution, and git co-change
//! engine can run both locally (via the CLI / SQLite file) and in edge/push
//! environments (e.g., Cloudflare Container or worker receiving `(path, bytes)`).

use crate::db::queries::tokenize_identifier;
use crate::graph::resolver::ResolverContext;
use crate::lang::GrammarRegistry;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};

pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const BINARY_PROBE_BYTES: usize = 8192;
pub const MAX_FILES_PER_COMMIT: usize = 20;

pub const SKIP_DIRS: &[&str] = &[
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

pub const SKIP_FILES: &[&str] = &[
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

/// In-memory file payload passed to the pure indexing core.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInput {
    pub path: String,
    pub bytes: Vec<u8>,
}

/// Pure commit record (timestamp + normalized changed file paths).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitRecord {
    pub timestamp: i64,
    pub files: Vec<String>,
}

/// Aggregated unordered co-change pair (`file_a < file_b`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoChangeRecord {
    pub file_a: String,
    pub file_b: String,
    pub co_commit_count: i64,
    pub weight: f64,
    pub last_commit_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedSymbol {
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub parent_index: Option<usize>,
    pub is_exported: bool,
    pub fts_tokens: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedEdge {
    pub source_symbol_index: Option<usize>,
    pub target_name: String,
    pub target_module: Option<String>,
    pub kind: String,
    pub same_file: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedFile {
    pub path: String,
    pub content_hash: String,
    pub size_bytes: usize,
    pub language: String,
    pub line_count: usize,
    pub symbols: Vec<IndexedSymbol>,
    pub edges: Vec<IndexedEdge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedEdgeTarget {
    pub source_path: String,
    pub edge_index: usize,
    pub target_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryIndexOutput {
    pub files: Vec<IndexedFile>,
    pub deleted_paths: Vec<String>,
    pub skipped_paths: Vec<String>,
    pub resolved_edges: Vec<ResolvedEdgeTarget>,
    pub co_changes: Vec<CoChangeRecord>,
}

/// Abstract read-only config provider so `resolver` never depends on `std::fs`.
pub trait ConfigSource {
    fn read_text(&self, rel_path: &str) -> Option<String>;
    fn exists(&self, rel_path: &str) -> bool;
}

/// In-memory config source for edge/push indexing without local disk access.
#[derive(Debug, Clone, Default)]
pub struct MemoryConfigSource {
    files: HashMap<String, String>,
}

impl MemoryConfigSource {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, rel_path: impl Into<String>, content: impl Into<String>) {
        let key = normalize_input_path(&rel_path.into());
        self.files.insert(key, content.into());
    }

    /// Extracts UTF-8 config files (`tsconfig*.json`, `jsconfig.json`, `Cargo.toml`,
    /// `nuxt.config.*`) directly from an in-memory `FileInput` slice.
    pub fn from_files(inputs: &[FileInput]) -> Self {
        let mut src = Self::new();
        for f in inputs {
            let norm = normalize_input_path(&f.path);
            let file_name = norm.rsplit('/').next().unwrap_or(&norm).to_ascii_lowercase();
            let is_cfg = (file_name.starts_with("tsconfig") && file_name.ends_with(".json"))
                || file_name == "jsconfig.json"
                || file_name == "cargo.toml"
                || file_name.starts_with("nuxt.config.");
            if is_cfg {
                if let Some(text) = decode_utf8_non_binary(&f.bytes) {
                    src.insert(norm, text);
                }
            }
        }
        src
    }
}

impl ConfigSource for MemoryConfigSource {
    fn read_text(&self, rel_path: &str) -> Option<String> {
        let key = normalize_input_path(rel_path);
        self.files.get(&key).cloned()
    }

    fn exists(&self, rel_path: &str) -> bool {
        let key = normalize_input_path(rel_path);
        self.files.contains_key(&key)
    }
}

/// Normalizes a relative path to POSIX `/` separators with leading `./` removed.
pub fn normalize_input_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Shared skip rules matching `index::scanner` so local and edge indexing agree identically.
pub fn should_skip_path(rel_path: &str) -> bool {
    let norm = normalize_input_path(rel_path);
    if norm.is_empty() {
        return true;
    }
    let parts: Vec<&str> = norm.split('/').collect();
    for dir in &parts[..parts.len().saturating_sub(1)] {
        if SKIP_DIRS.iter().any(|d| dir.eq_ignore_ascii_case(d)) {
            return true;
        }
    }
    let file_name = parts.last().copied().unwrap_or("");
    let lower = file_name.to_ascii_lowercase();
    if lower.starts_with(".code-map.db")
        || SKIP_FILES.iter().any(|f| *f == lower)
        || lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".map")
        || lower.ends_with(".d.ts.map")
    {
        return true;
    }
    false
}

/// Returns `Some(&str)` if bytes are valid UTF-8 and contain no NUL byte in the first 8 KB.
pub fn decode_utf8_non_binary(bytes: &[u8]) -> Option<&str> {
    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    if bytes[..probe_len].contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Lowercase SHA-256 hex digest of raw bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Parses a single in-memory `(path, bytes)` payload using `registry`.
/// Returns `Ok(None)` for skipped paths, unsupported extensions, oversized files, or binary bytes.
pub fn extract_memory_file(
    path: &str,
    bytes: &[u8],
    registry: &GrammarRegistry,
) -> Result<Option<IndexedFile>> {
    let norm_path = normalize_input_path(path);
    if should_skip_path(&norm_path) || bytes.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let Some(ext) = norm_path.rsplit('.').next() else {
        return Ok(None);
    };
    let ext_lower = ext.to_ascii_lowercase();
    let Some(extractor) = registry.lookup(&ext_lower) else {
        return Ok(None);
    };
    let Some(source) = decode_utf8_non_binary(bytes) else {
        return Ok(None);
    };

    let extraction = extractor.extract(source, &ext_lower)?;
    let symbols = extraction
        .symbols
        .into_iter()
        .map(|s| {
            let fts_tokens = tokenize_identifier(&format!("{} {} {}", norm_path, s.name, s.signature));
            IndexedSymbol {
                name: s.name,
                kind: s.kind.to_string(),
                signature: s.signature,
                start_line: s.start_line,
                end_line: s.end_line,
                parent_index: s.parent_index,
                is_exported: s.is_exported,
                fts_tokens,
            }
        })
        .collect();
    let edges = extraction
        .edges
        .into_iter()
        .map(|e| IndexedEdge {
            source_symbol_index: e.source_symbol_index,
            target_name: e.target_name,
            target_module: e.target_module,
            kind: e.kind.to_string(),
            same_file: e.same_file,
        })
        .collect();

    Ok(Some(IndexedFile {
        path: norm_path,
        content_hash: sha256_hex(bytes),
        size_bytes: bytes.len(),
        language: extractor.language_name().to_string(),
        line_count: source.lines().count(),
        symbols,
        edges,
    }))
}

/// Pure co-change aggregation over commit records.
/// Skips commits touching `< 2` or `> 20` files (bulk formatting/merges/migrations).
pub fn compute_co_changes(commits: &[CommitRecord]) -> Vec<CoChangeRecord> {
    let mut pairs: HashMap<(String, String), (i64, f64, i64)> = HashMap::new();

    for commit in commits {
        let unique: BTreeSet<String> = commit
            .files
            .iter()
            .map(|p| normalize_input_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        let n = unique.len();
        if !(2..=MAX_FILES_PER_COMMIT).contains(&n) {
            continue;
        }
        let weight_inc = 1.0 / (n as f64 - 1.0);
        let sorted: Vec<String> = unique.into_iter().collect();
        for i in 0..sorted.len() {
            for j in (i + 1)..sorted.len() {
                let key = (sorted[i].clone(), sorted[j].clone());
                let entry = pairs.entry(key).or_insert((0, 0.0, 0));
                entry.0 += 1;
                entry.1 += weight_inc;
                if commit.timestamp > entry.2 {
                    entry.2 = commit.timestamp;
                }
            }
        }
    }

    let mut out: Vec<CoChangeRecord> = pairs
        .into_iter()
        .map(|((file_a, file_b), (count, weight, last_commit_at))| CoChangeRecord {
            file_a,
            file_b,
            co_commit_count: count,
            weight,
            last_commit_at,
        })
        .collect();
    out.sort_by(|a, b| a.file_a.cmp(&b.file_a).then_with(|| a.file_b.cmp(&b.file_b)));
    out
}

/// Runs the complete indexing, cross-file edge resolution, and co-change computation
/// purely in memory with zero filesystem or git subprocess access.
pub fn index_in_memory(
    changed: &[FileInput],
    deleted_paths: &[String],
    existing_paths: &[String],
    commits: &[CommitRecord],
    configs: &dyn ConfigSource,
    registry: &GrammarRegistry,
) -> Result<MemoryIndexOutput> {
    let mut files: Vec<IndexedFile> = Vec::new();
    let mut skipped_paths: Vec<String> = Vec::new();

    for input in changed {
        match extract_memory_file(&input.path, &input.bytes, registry)? {
            Some(parsed) => files.push(parsed),
            None => skipped_paths.push(normalize_input_path(&input.path)),
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));

    let deleted_norm: BTreeSet<String> = deleted_paths
        .iter()
        .map(|p| normalize_input_path(p))
        .filter(|p| !p.is_empty())
        .collect();

    // Universe of live repository paths after applying `changed` + `deleted_paths`.
    let mut known_paths: HashSet<String> = existing_paths
        .iter()
        .map(|p| normalize_input_path(p))
        .filter(|p| !deleted_norm.contains(p))
        .collect();
    for f in &files {
        known_paths.insert(f.path.clone());
    }

    // Build SQL table lookup from changed parsed files for pure SQL FK/index/trigger resolution.
    let mut sql_tables: HashMap<String, Vec<String>> = HashMap::new();
    for f in &files {
        if f.language == "sql" {
            for s in &f.symbols {
                if matches!(s.kind.as_str(), "table" | "virtual_table" | "view") {
                    let list = sql_tables.entry(s.name.to_lowercase()).or_default();
                    if !list.contains(&f.path) {
                        list.push(f.path.clone());
                    }
                }
            }
        }
    }

    let resolver_ctx = ResolverContext::load(configs);
    let mut resolved_edges: Vec<ResolvedEdgeTarget> = Vec::new();

    for f in &files {
        for (edge_index, edge) in f.edges.iter().enumerate() {
            if edge.same_file {
                resolved_edges.push(ResolvedEdgeTarget {
                    source_path: f.path.clone(),
                    edge_index,
                    target_path: f.path.clone(),
                });
                continue;
            }
            if let Some(ref target_module) = edge.target_module {
                if let Some(target_path) =
                    resolver_ctx.resolve_module_path(&f.path, &f.language, target_module, &known_paths)
                {
                    resolved_edges.push(ResolvedEdgeTarget {
                        source_path: f.path.clone(),
                        edge_index,
                        target_path,
                    });
                }
            } else if f.language == "sql" && edge.kind == "references" {
                if let Some(target_path) =
                    resolver_ctx.resolve_sql_table_path(&f.path, &edge.target_name, &sql_tables)
                {
                    resolved_edges.push(ResolvedEdgeTarget {
                        source_path: f.path.clone(),
                        edge_index,
                        target_path,
                    });
                }
            }
        }
    }

    let co_changes = compute_co_changes(commits);

    Ok(MemoryIndexOutput {
        files,
        deleted_paths: deleted_norm.into_iter().collect(),
        skipped_paths,
        resolved_edges,
        co_changes,
    })
}
