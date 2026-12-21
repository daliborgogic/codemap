use crate::core::ConfigSource;
use anyhow::Result;
use rusqlite::{params, Transaction};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path};

const TS_EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue"];
const INDEX_FILES: &[&str] = &[
    "index.ts",
    "index.tsx",
    "index.mts",
    "index.js",
    "index.jsx",
    "index.mjs",
    "index.vue",
];

#[derive(Debug, Clone)]
struct TsPathRule {
    prefix: String,
    suffix: String,
    has_star: bool,
    /// Already anchored relative to repo root.
    targets: Vec<String>,
}

#[derive(Debug, Default)]
struct TsConfig {
    base_url: Option<String>,
    paths: Vec<TsPathRule>,
}

/// Local filesystem implementation of `ConfigSource`.
pub struct FsConfigSource<'a> {
    root: &'a Path,
}

impl<'a> FsConfigSource<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self { root }
    }
}

impl ConfigSource for FsConfigSource<'_> {
    fn read_text(&self, rel_path: &str) -> Option<String> {
        let norm = normalize_posix_path(rel_path);
        fs::read_to_string(self.root.join(norm)).ok()
    }

    fn exists(&self, rel_path: &str) -> bool {
        let norm = normalize_posix_path(rel_path);
        self.root.join(norm).is_file()
    }
}

/// Pure, filesystem-free resolver context loaded from any `ConfigSource`.
#[derive(Debug, Default)]
pub struct ResolverContext {
    tsconfig: TsConfig,
    rust_crate: Option<(String, String)>,
}

impl ResolverContext {
    pub fn load(configs: &dyn ConfigSource) -> Self {
        Self {
            tsconfig: load_tsconfig(configs),
            rust_crate: load_rust_crate_info(configs),
        }
    }

    /// Resolves a module specifier (`imports`, `mod::`, `crate::`, `@/*`, `~/*`, `./`, `../`)
    /// against an arbitrary set of repository file paths (no disk or SQLite access).
    pub fn resolve_module_path(
        &self,
        src_path: &str,
        lang: &str,
        target_module: &str,
        known_paths: &HashSet<String>,
    ) -> Option<String> {
        match lang {
            "rust" => {
                resolve_rust_module_in_set(src_path, target_module, self.rust_crate.as_ref(), known_paths)
            }
            "typescript" | "vue_html" => {
                resolve_ts_module_in_set(src_path, target_module, &self.tsconfig, known_paths)
            }
            _ => None,
        }
    }

    /// Resolves a SQL table/index/trigger `REFERENCES`/`ON` target name (same file preferred,
    /// then unique match across `sql_tables`).
    pub fn resolve_sql_table_path(
        &self,
        src_path: &str,
        target_name: &str,
        sql_tables: &HashMap<String, Vec<String>>,
    ) -> Option<String> {
        let key = target_name.to_lowercase();
        sql_tables.get(&key).and_then(|files| {
            if files.iter().any(|p| p == src_path) {
                Some(src_path.to_string())
            } else if files.len() == 1 {
                Some(files[0].clone())
            } else {
                None
            }
        })
    }
}

/// Re-resolves all cross-file edges with a non-null `target_module` (plus SQL
/// `REFERENCES`/`ON` table references) using local filesystem configs.
pub fn resolve_edges(tx: &Transaction<'_>, root: &Path) -> Result<()> {
    resolve_edges_with_config(tx, &FsConfigSource::new(root))
}

/// Re-resolves all cross-file edges using any `ConfigSource` (disk or pure in-memory).
pub fn resolve_edges_with_config(tx: &Transaction<'_>, configs: &dyn ConfigSource) -> Result<()> {
    let ctx = ResolverContext::load(configs);

    let mut path_to_id: HashMap<String, i64> = HashMap::new();
    let mut id_to_path: HashMap<i64, String> = HashMap::new();
    let mut id_to_lang: HashMap<i64, String> = HashMap::new();
    let mut known_paths: HashSet<String> = HashSet::new();

    {
        let mut stmt = tx.prepare("SELECT id, path, language FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (id, path, lang) = row?;
            id_to_path.insert(id, path.clone());
            id_to_lang.insert(id, lang);
            known_paths.insert(path.clone());
            path_to_id.insert(path, id);
        }
    }

    // Build SQL table/virtual_table/view lookup: lower(name) -> list of paths
    let mut sql_tables: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT LOWER(s.name), f.path FROM symbols s
             INNER JOIN files f ON f.id = s.file_id
             WHERE s.kind IN ('table', 'virtual_table', 'view')
             ORDER BY f.path ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, path) = row?;
            let list = sql_tables.entry(name).or_default();
            if !list.contains(&path) {
                list.push(path);
            }
        }
    }

    // Collect edges that need deterministic resolution.
    let mut module_edges: Vec<(i64, i64, String, Option<i64>)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT id, source_file_id, target_module, target_file_id
             FROM edges
             WHERE target_module IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        for row in rows {
            module_edges.push(row?);
        }
    }

    let mut update_edge = tx.prepare_cached("UPDATE edges SET target_file_id = ?1 WHERE id = ?2")?;

    for (edge_id, src_file_id, target_module, old_target) in module_edges {
        let Some(src_path) = id_to_path.get(&src_file_id) else {
            continue;
        };
        let lang = id_to_lang.get(&src_file_id).map(|s| s.as_str()).unwrap_or("");
        let resolved = ctx
            .resolve_module_path(src_path, lang, &target_module, &known_paths)
            .and_then(|p| path_to_id.get(&p).copied());
        if resolved != old_target {
            update_edge.execute(params![resolved, edge_id])?;
        }
    }

    // Resolve SQL table/index/trigger REFERENCES & ON edges (same file preferred, else unique repo match).
    let mut sql_edges: Vec<(i64, i64, String, Option<i64>)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT e.id, e.source_file_id, e.target_name, e.target_file_id
             FROM edges e
             INNER JOIN files f ON f.id = e.source_file_id
             WHERE f.language = 'sql' AND e.kind = 'references' AND e.target_module IS NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        for row in rows {
            sql_edges.push(row?);
        }
    }

    for (edge_id, src_file_id, target_name, old_target) in sql_edges {
        let Some(src_path) = id_to_path.get(&src_file_id) else {
            continue;
        };
        let resolved = ctx
            .resolve_sql_table_path(src_path, &target_name, &sql_tables)
            .and_then(|p| path_to_id.get(&p).copied());
        if resolved != old_target {
            update_edge.execute(params![resolved, edge_id])?;
        }
    }

    Ok(())
}

fn resolve_ts_module_in_set(
    src_path: &str,
    specifier: &str,
    tsconfig: &TsConfig,
    known_paths: &HashSet<String>,
) -> Option<String> {
    let spec = specifier.split('?').next().unwrap_or(specifier).split('#').next().unwrap_or(specifier).trim();
    if spec.is_empty() || spec.starts_with("http://") || spec.starts_with("https://") || spec.starts_with("node:") {
        return None;
    }

    let src_dir = parent_dir(src_path);

    // 1. Relative imports (`./`, `../`, `/`)
    if spec.starts_with("./") || spec.starts_with("../") {
        let candidate = normalize_posix_join(&src_dir, spec);
        return probe_ts_candidates(&candidate, known_paths);
    }
    if let Some(abs_rel) = spec.strip_prefix('/') {
        let candidate = normalize_posix_path(abs_rel);
        return probe_ts_candidates(&candidate, known_paths);
    }

    // 2. tsconfig.json `paths` aliases (already anchored to repo root, sorted most-specific first)
    for rule in &tsconfig.paths {
        let middle = if rule.has_star {
            match spec
                .strip_prefix(rule.prefix.as_str())
                .and_then(|rest| rest.strip_suffix(rule.suffix.as_str()))
            {
                Some(m) => m,
                None => continue,
            }
        } else if spec == rule.prefix {
            ""
        } else {
            continue;
        };
        for target_pat in &rule.targets {
            let expanded = if rule.has_star {
                target_pat.replace('*', middle)
            } else {
                target_pat.clone()
            };
            let candidate = normalize_posix_path(&expanded);
            if let Some(found) = probe_ts_candidates(&candidate, known_paths) {
                return Some(found);
            }
        }
    }

    // 3. tsconfig.json `baseUrl` fallback
    if let Some(ref base) = tsconfig.base_url {
        let candidate = normalize_posix_join(base, spec);
        if let Some(found) = probe_ts_candidates(&candidate, known_paths) {
            return Some(found);
        }
    }

    None
}

fn probe_ts_candidates(base: &str, known_paths: &HashSet<String>) -> Option<String> {
    if base.is_empty() {
        return None;
    }
    // Exact match
    if known_paths.contains(base) {
        return Some(base.to_string());
    }

    // ESM `.js` / `.mjs` / `.cjs` import pointing to `.ts` / `.tsx` / `.mts` / `.cts` source
    for (js_ext, ts_alts) in [
        (".js", &["ts", "tsx", "mts"][..]),
        (".jsx", &["tsx", "ts"][..]),
        (".mjs", &["mts", "ts"][..]),
        (".cjs", &["cts", "ts"][..]),
    ] {
        if let Some(stem) = base.strip_suffix(js_ext) {
            for ext in ts_alts {
                let cand = format!("{stem}.{ext}");
                if known_paths.contains(&cand) {
                    return Some(cand);
                }
            }
        }
    }

    // Extensionless file import
    for ext in TS_EXTS {
        let cand = format!("{base}.{ext}");
        if known_paths.contains(&cand) {
            return Some(cand);
        }
    }

    // Directory index import
    for idx in INDEX_FILES {
        let cand = format!("{base}/{idx}");
        if known_paths.contains(&cand) {
            return Some(cand);
        }
    }

    None
}

fn resolve_rust_module_in_set(
    src_path: &str,
    specifier: &str,
    rust_crate: Option<&(String, String)>,
    known_paths: &HashSet<String>,
) -> Option<String> {
    let spec = specifier.trim();
    if spec.is_empty() {
        return None;
    }

    let (base_dir, segments): (String, Vec<&str>) = if let Some(rest) = spec.strip_prefix("mod::") {
        // External `mod foo;` declaration or qualified child call `foo::bar`.
        (rust_module_dir(src_path), rest.split("::").collect())
    } else if let Some(rest) = spec.strip_prefix("crate::") {
        let crate_src = find_rust_crate_src(src_path, rust_crate);
        (crate_src, rest.split("::").collect())
    } else if let Some(rest) = rust_crate.and_then(|(name, _)| {
        spec.strip_prefix(name.as_str())
            .and_then(|s| s.strip_prefix("::"))
    }) {
        let crate_src = rust_crate
            .map(|(_, dir)| dir.clone())
            .unwrap_or_else(|| find_rust_crate_src(src_path, rust_crate));
        (crate_src, rest.split("::").collect())
    } else if let Some(rest) = spec.strip_prefix("self::") {
        (rust_module_dir(src_path), rest.split("::").collect())
    } else if spec.starts_with("super::") {
        let mut dir = rust_module_dir(src_path);
        let mut segs: Vec<&str> = spec.split("::").collect();
        while segs.first().copied() == Some("super") {
            segs.remove(0);
            dir = parent_dir(&dir);
        }
        (dir, segs)
    } else {
        return None;
    };

    if segments.is_empty() {
        return None;
    }

    // Walk longest matching module prefix (handles `crate::db::queries::get_meta` -> `src/db/queries.rs`,
    // `code_map::db::open_db` -> `src/db/mod.rs`, and `mod::queries::get_meta` -> `src/db/queries.rs`).
    for len in (1..=segments.len()).rev() {
        let joined = segments[..len].join("/");
        for cand in [
            normalize_posix_join(&base_dir, &format!("{joined}.rs")),
            normalize_posix_join(&base_dir, &format!("{joined}/mod.rs")),
        ] {
            if known_paths.contains(&cand) {
                return Some(cand);
            }
        }
    }

    None
}

fn find_rust_crate_src(src_path: &str, rust_crate: Option<&(String, String)>) -> String {
    if let Some(pos) = src_path.find("/src/") {
        return src_path[..pos + 4].to_string();
    }
    if src_path.starts_with("src/") {
        return "src".to_string();
    }
    if let Some((_, dir)) = rust_crate {
        return dir.clone();
    }
    "src".to_string()
}

/// Reads `Cargo.toml` via `ConfigSource` to resolve the crate's normalized library name
/// (`[lib] name` if present, otherwise `[package] name`, with `-` -> `_`) and its source dir.
fn load_rust_crate_info(configs: &dyn ConfigSource) -> Option<(String, String)> {
    let raw = configs.read_text("Cargo.toml")?;
    let mut section = String::new();
    let mut lib_name: Option<String> = None;
    let mut pkg_name: Option<String> = None;
    let mut lib_path: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches(|c| c == '"' || c == '\'');
        if val.is_empty() {
            continue;
        }
        match (section.as_str(), key) {
            ("lib", "name") => lib_name = Some(val.replace('-', "_")),
            ("lib", "path") => lib_path = Some(val.to_string()),
            ("package", "name") => pkg_name = Some(val.replace('-', "_")),
            _ => {}
        }
    }

    let name = lib_name.or(pkg_name)?;
    let src_dir = lib_path
        .as_deref()
        .map(parent_dir)
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "src".to_string());
    Some((name, src_dir))
}

fn rust_module_dir(src_path: &str) -> String {
    let dir = parent_dir(src_path);
    let file_name = src_path.rsplit('/').next().unwrap_or(src_path);
    if matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
        dir
    } else if let Some(stem) = file_name.strip_suffix(".rs") {
        // In Rust 2018+, `src/foo.rs` can have sibling dir `src/foo/bar.rs`,
        // but `mod bar;` in `src/foo.rs` lives in `src/foo/bar.rs`.
        if dir.is_empty() {
            stem.to_string()
        } else {
            format!("{dir}/{stem}")
        }
    } else {
        dir
    }
}

fn parent_dir(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((p, _)) => p.to_string(),
        None => String::new(),
    }
}

fn normalize_posix_join(base: &str, rel: &str) -> String {
    if base.is_empty() {
        normalize_posix_path(rel)
    } else {
        normalize_posix_path(&format!("{base}/{rel}"))
    }
}

fn normalize_posix_path(input: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(input).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(os) => {
                if let Some(s) = os.to_str() {
                    parts.push(s);
                }
            }
            _ => {}
        }
    }
    parts.join("/")
}

fn load_tsconfig(configs: &dyn ConfigSource) -> TsConfig {
    let mut cfg = TsConfig::default();
    let mut visited = HashSet::new();
    for name in ["tsconfig.json", "tsconfig.app.json", "jsconfig.json"] {
        if configs.exists(name) {
            merge_tsconfig_file(name, configs, &mut cfg, &mut visited, 0);
            if !cfg.paths.is_empty() || cfg.base_url.is_some() {
                break;
            }
        }
    }

    // Fallback for Nuxt projects where `.nuxt/` hasn't been generated yet.
    let has_nuxt = ["nuxt.config.ts", "nuxt.config.js", "nuxt.config.mjs"]
        .iter()
        .any(|f| configs.exists(f));
    if has_nuxt && !cfg.paths.iter().any(|r| r.prefix == "@/" || r.prefix == "~/") {
        for prefix in ["@/", "~/"] {
            cfg.paths.push(TsPathRule {
                prefix: prefix.to_string(),
                suffix: String::new(),
                has_star: true,
                targets: vec!["app/*".to_string(), "src/*".to_string(), "*".to_string()],
            });
        }
        for prefix in ["@@/", "~~/"] {
            cfg.paths.push(TsPathRule {
                prefix: prefix.to_string(),
                suffix: String::new(),
                has_star: true,
                targets: vec!["*".to_string()],
            });
        }
    }

    // Deterministic priority: exact matches before wildcards, longer prefix first.
    cfg.paths.sort_by(|a, b| {
        a.has_star
            .cmp(&b.has_star)
            .then_with(|| b.prefix.len().cmp(&a.prefix.len()))
            .then_with(|| a.prefix.cmp(&b.prefix))
    });
    cfg
}

fn resolve_tsconfig_ref(base_dir: &str, raw_ref: &str, configs: &dyn ConfigSource) -> Option<String> {
    if !raw_ref.starts_with('.') {
        return None;
    }
    let candidate = normalize_posix_join(base_dir, raw_ref);
    if configs.exists(&candidate) {
        return Some(candidate);
    }
    let nested = normalize_posix_join(&candidate, "tsconfig.json");
    if configs.exists(&nested) {
        return Some(nested);
    }
    if !candidate.ends_with(".json") {
        let with_json = format!("{candidate}.json");
        if configs.exists(&with_json) {
            return Some(with_json);
        }
    }
    None
}

fn merge_tsconfig_file(
    rel_path: &str,
    configs: &dyn ConfigSource,
    cfg: &mut TsConfig,
    visited: &mut HashSet<String>,
    depth: usize,
) {
    if depth > 5 {
        return;
    }
    let norm_path = normalize_posix_path(rel_path);
    if !visited.insert(norm_path.clone()) {
        return;
    }

    let Some(raw) = configs.read_text(&norm_path) else {
        return;
    };
    let clean = strip_jsonc(&raw);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&clean) else {
        return;
    };

    let config_dir_rel = parent_dir(&norm_path);

    // Follow `extends` (string or TS 5.0+ array of strings).
    if let Some(ext_val) = val.get("extends") {
        let ext_list: Vec<&str> = match ext_val {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(arr) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        for ext in ext_list {
            if let Some(ext_path) = resolve_tsconfig_ref(&config_dir_rel, ext, configs) {
                merge_tsconfig_file(&ext_path, configs, cfg, visited, depth + 1);
            }
        }
    }

    // Follow solution-style `references` (e.g. Nuxt 4 `.nuxt/tsconfig.app.json`, Vite, monorepos)
    // BEFORE checking `compilerOptions` since root solution configs omit `compilerOptions`.
    if let Some(refs) = val.get("references").and_then(|v| v.as_array()) {
        for r in refs {
            if let Some(ref_str) = r.get("path").and_then(|v| v.as_str()) {
                if let Some(ref_path) = resolve_tsconfig_ref(&config_dir_rel, ref_str, configs) {
                    merge_tsconfig_file(&ref_path, configs, cfg, visited, depth + 1);
                }
            }
        }
    }

    let Some(opts) = val.get("compilerOptions").and_then(|v| v.as_object()) else {
        return;
    };

    let local_base = match opts.get("baseUrl").and_then(|v| v.as_str()) {
        Some(base_url) => {
            let joined = normalize_posix_join(&config_dir_rel, base_url);
            if cfg.base_url.is_none() {
                cfg.base_url = Some(joined.clone());
            }
            joined
        }
        None => config_dir_rel,
    };

    if let Some(paths_obj) = opts.get("paths").and_then(|v| v.as_object()) {
        for (pattern, targets_val) in paths_obj {
            let Some(arr) = targets_val.as_array() else {
                continue;
            };
            // Anchor each target relative to this config's `local_base` and skip vendor/outside paths.
            let mut anchored: Vec<String> = Vec::new();
            for v in arr {
                let Some(raw_target) = v.as_str() else {
                    continue;
                };
                if raw_target.contains("node_modules") {
                    continue;
                }
                let norm = normalize_posix_join(&local_base, raw_target);
                if norm.is_empty() || norm.starts_with("..") {
                    continue;
                }
                if !anchored.contains(&norm) {
                    anchored.push(norm);
                }
            }
            if anchored.is_empty() {
                continue;
            }
            let (prefix, suffix, has_star) = match pattern.split_once('*') {
                Some((p, s)) => (p.to_string(), s.to_string(), true),
                None => (pattern.to_string(), String::new(), false),
            };
            if let Some(existing) = cfg
                .paths
                .iter_mut()
                .find(|r| r.prefix == prefix && r.suffix == suffix && r.has_star == has_star)
            {
                for t in anchored {
                    if !existing.targets.contains(&t) {
                        existing.targets.push(t);
                    }
                }
            } else {
                cfg.paths.push(TsPathRule {
                    prefix,
                    suffix,
                    has_star,
                    targets: anchored,
                });
            }
        }
    }
}

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing commas
/// so real-world `tsconfig.json` files parse cleanly with `serde_json`.
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_str = false;
    let mut escape = false;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        if in_str {
            no_comments.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_str = true;
            no_comments.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && next == Some(b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && next == Some(b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push(b'\n');
                }
                i += 1;
            }
            i += 2;
            continue;
        }
        no_comments.push(b);
        i += 1;
    }

    // Second pass: remove trailing commas before `}` or `]`.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    let mut in_str2 = false;
    let mut esc2 = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_str2 {
            out.push(b);
            if esc2 {
                esc2 = false;
            } else if b == b'\\' {
                esc2 = true;
            } else if b == b'"' {
                in_str2 = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            in_str2 = true;
            out.push(b);
            j += 1;
            continue;
        }
        if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && matches!(no_comments[k], b'}' | b']') {
                j += 1;
                continue;
            }
        }
        out.push(b);
        j += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}
