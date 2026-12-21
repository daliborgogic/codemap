mod common;

use code_map::db::open_db;
use code_map::db::queries::{search_fts, top_co_changes};
use code_map::graph::ranking::rank_files_and_symbols;
use code_map::index::sync::sync_repo;
use code_map::lang::GrammarRegistry;
use common::{commit_all, git, init_git_repo, write_file};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn resolves_ts_extensionless_and_tsconfig_aliases_and_reresolves_new_files() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // JSONC tsconfig.json with line comments, block comment, and trailing comma
    write_file(
        root,
        "tsconfig.json",
        r#"{
  // Path alias config
  "compilerOptions": {
    "baseUrl": ".",
    /* map @/ to src/ */
    "paths": {
      "@/*": ["src/*",],
    },
  },
}
"#,
    );

    write_file(root, "src/utils/format.ts", "export function formatName(s: string): string { return s.trim(); }\n");
    write_file(root, "src/components/index.ts", "export const compVersion = 1;\n");
    write_file(
        root,
        "src/app.ts",
        r#"import { formatName } from '@/utils/format';
import { compVersion } from './components';
import { lateHelper } from './lateHelper';
import { externalFn } from 'some-npm-pkg';

export function runApp(obj: any): string {
  obj.dynamicMethod();
  externalFn();
  return formatName(String(compVersion)) + lateHelper();
}
"#,
    );

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();
    sync_repo(&mut conn, root, &reg).unwrap();

    // Alias import resolves to src/utils/format.ts
    let alias_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/app.ts' AND e.kind = 'imports' AND e.target_name = 'formatName'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(alias_target.as_deref(), Some("src/utils/format.ts"));

    // Directory import resolves to src/components/index.ts
    let idx_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/app.ts' AND e.kind = 'imports' AND e.target_name = 'compVersion'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_target.as_deref(), Some("src/components/index.ts"));

    // External npm package stays NULL
    let ext_target: Option<i64> = conn
        .query_row(
            "SELECT e.target_file_id FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             WHERE sf.path = 'src/app.ts' AND e.target_name = 'externalFn' AND e.kind = 'imports'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(ext_target.is_none());

    // Unresolved dynamic call stays NULL (no false-positive guess!)
    let dyn_target: Option<i64> = conn
        .query_row(
            "SELECT e.target_file_id FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             WHERE sf.path = 'src/app.ts' AND e.target_name = 'dynamicMethod'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(dyn_target.is_none());

    // `lateHelper` initially unresolved
    let late_before: Option<i64> = conn
        .query_row(
            "SELECT e.target_file_id FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             WHERE sf.path = 'src/app.ts' AND e.target_name = 'lateHelper' AND e.kind = 'imports'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(late_before.is_none());

    // Adding src/lateHelper.ts without touching src/app.ts re-resolves the import edge!
    write_file(root, "src/lateHelper.ts", "export function lateHelper(): string { return 'ok'; }\n");
    sync_repo(&mut conn, root, &reg).unwrap();

    let late_after: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/app.ts' AND e.target_name = 'lateHelper' AND e.kind = 'imports'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(late_after.as_deref(), Some("src/lateHelper.ts"));

    // Conservative call resolution: imported call `formatName()` resolves to src/utils/format.ts
    let call_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/app.ts' AND e.kind = 'calls' AND e.target_name = 'formatName'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(call_target.as_deref(), Some("src/utils/format.ts"));
}

#[test]
fn resolves_rust_and_sql_edges() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    write_file(root, "src/db/mod.rs", "pub mod queries;\n");
    write_file(root, "src/db/queries.rs", "pub fn load_items() -> usize { 42 }\n");
    write_file(
        root,
        "src/lib.rs",
        "pub mod db;\nuse crate::db::queries::load_items;\npub fn boot() -> usize { load_items() }\n",
    );
    write_file(root, "sql/001_users.sql", "CREATE TABLE users (id INTEGER PRIMARY KEY);\n");
    write_file(
        root,
        "sql/002_orders.sql",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id));\n",
    );

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();
    sync_repo(&mut conn, root, &reg).unwrap();

    // Rust `mod db;` -> src/db/mod.rs
    let mod_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/lib.rs' AND e.target_name = 'db' AND e.kind = 'imports'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mod_target.as_deref(), Some("src/db/mod.rs"));

    // Rust `use crate::db::queries::load_items` -> src/db/queries.rs
    let use_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/lib.rs' AND e.target_name = 'load_items' AND e.kind = 'calls'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(use_target.as_deref(), Some("src/db/queries.rs"));

    // SQL FK reference across migration files
    let sql_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'sql/002_orders.sql' AND e.target_name = 'users' AND e.kind = 'references'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sql_target.as_deref(), Some("sql/001_users.sql"));
}

#[test]
fn git_co_changes_skips_bulk_commits_fast_skips_head_and_handles_amend() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_git_repo(root);

    write_file(root, "src/core.ts", "export function core() { return 1; }\n");
    write_file(root, "src/caller.ts", "import { core } from './core'; export const x = core();\n");
    write_file(root, "src/other.ts", "export const o = 1;\n");
    commit_all(root, "c1: initial");

    // 4 co-change commits touching core.ts + caller.ts
    for i in 2..=5 {
        write_file(root, "src/core.ts", &format!("export function core() {{ return {i}; }}\n"));
        write_file(root, "src/caller.ts", &format!("import {{ core }} from './core'; export const x = core() + {i};\n"));
        commit_all(root, &format!("c{i}: update core and caller"));
    }

    // Bulk commit touching 22 files -> MUST be skipped!
    for k in 0..22 {
        write_file(root, &format!("bulk/file_{k:02}.ts"), "export const b = 1;\n");
    }
    commit_all(root, "c6: bulk formatting commit");

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();

    let s1 = sync_repo(&mut conn, root, &reg).unwrap();
    assert!(s1.git_updated, "first sync must ingest git history");

    let cc = top_co_changes(&conn, "src/core.ts", 5).unwrap();
    assert_eq!(cc.len(), 2);
    assert_eq!(cc[0].path, "src/caller.ts");
    assert_eq!(cc[0].co_commit_count, 5);

    // Ensure bulk files have NO co_changes rows
    let bulk_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM co_changes WHERE file_a LIKE 'bulk/%' OR file_b LIKE 'bulk/%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bulk_count, 0, "commits with >20 files must be skipped");

    // Second sync with unchanged HEAD -> fast skip (no git log!)
    let s2 = sync_repo(&mut conn, root, &reg).unwrap();
    assert!(!s2.git_updated, "unchanged HEAD must skip git log");

    // New linear commit updates co_changes incrementally
    thread::sleep(Duration::from_millis(20));
    write_file(root, "src/core.ts", "export function core() { return 99; }\n");
    write_file(root, "src/caller.ts", "import { core } from './core'; export const x = core() + 99;\n");
    commit_all(root, "c7: incremental co-change");

    let s3 = sync_repo(&mut conn, root, &reg).unwrap();
    assert!(s3.git_updated);
    let cc2 = top_co_changes(&conn, "src/core.ts", 5).unwrap();
    assert_eq!(cc2[0].co_commit_count, 6);

    // Amend HEAD (non-ancestor history rewrite) -> triggers clean full rebuild (count stays 6, NOT 7!)
    write_file(root, "src/other.ts", "export const o = 99;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--amend", "-m", "c7: amended"]);

    let s4 = sync_repo(&mut conn, root, &reg).unwrap();
    assert!(s4.git_updated);
    let cc3 = top_co_changes(&conn, "src/core.ts", 5).unwrap();
    assert_eq!(cc3[0].path, "src/caller.ts");
    assert_eq!(cc3[0].co_commit_count, 6, "amend must trigger clean rebuild, not double count");
}

#[test]
fn fts5_handles_camel_snake_and_punctuation_queries() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    write_file(root, "src/map-repo.ts", "export function buildRepoMap() { return []; }\n");
    write_file(root, "src/db_helper.rs", "pub fn query_symbols_fts() {}\n");

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();
    sync_repo(&mut conn, root, &reg).unwrap();

    // Queries with punctuation that would break raw FTS5 MATCH syntax
    assert!(!search_fts(&conn, "src/map-repo.ts", 10).unwrap().is_empty());
    assert!(!search_fts(&conn, "foo::query_symbols_fts()", 10).unwrap().is_empty());
    assert!(!search_fts(&conn, "repo map", 10).unwrap().is_empty());
    assert!(!search_fts(&conn, "buildRepo", 10).unwrap().is_empty());

    let ranked = rank_files_and_symbols(&conn, &["map-repo".to_string()]).unwrap();
    assert_eq!(ranked.files[0].file.path, "src/map-repo.ts");
}

#[test]
fn resolves_rust_crate_name_imports_and_external_mod_calls_only() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    write_file(
        root,
        "Cargo.toml",
        r#"[package]
name = "my-demo-app"
version = "0.1.0"

[lib]
name = "demo_lib"
path = "src/lib.rs"
"#,
    );
    write_file(
        root,
        "src/db/mod.rs",
        r#"pub mod queries;
pub fn open_db() -> usize {
    queries::get_meta()
}
#[cfg(test)]
mod tests {
    pub fn helper_inline() {}
}
"#,
    );
    write_file(root, "src/db/queries.rs", "pub fn get_meta() -> usize { 7 }\n");
    write_file(root, "src/lib.rs", "pub mod db;\n");
    write_file(
        root,
        "src/main.rs",
        "use demo_lib::db::open_db;\nfn main() { let _ = open_db(); }\n",
    );
    write_file(
        root,
        "tests/it.rs",
        "use demo_lib::db::open_db;\n#[test]\nfn t() { let v = open_db(); assert_eq!(v, 7); }\n",
    );

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();
    sync_repo(&mut conn, root, &reg).unwrap();

    // 1. Crate-name import call from src/main.rs resolves to src/db/mod.rs
    let main_call: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/main.rs' AND e.kind = 'calls' AND e.target_name = 'open_db'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(main_call.as_deref(), Some("src/db/mod.rs"));

    // 2. Crate-name import call from tests/it.rs resolves to src/db/mod.rs
    let test_call: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'tests/it.rs' AND e.kind = 'calls' AND e.target_name = 'open_db'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(test_call.as_deref(), Some("src/db/mod.rs"));

    // 3. Local external `mod queries;` call `queries::get_meta()` resolves to src/db/queries.rs
    let mod_call: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'src/db/mod.rs' AND e.kind = 'calls' AND e.target_name = 'get_meta'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mod_call.as_deref(), Some("src/db/queries.rs"));

    // 4. Inline `mod tests { ... }` must NOT emit an external `mod::tests` import edge
    let inline_mod_edge: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             WHERE sf.path = 'src/db/mod.rs' AND e.target_module = 'mod::tests'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inline_mod_edge, 0, "inline mod blocks must not be registered in use_map/imports");
}

#[test]
fn resolves_nuxt_solution_tsconfig_references_relative_to_referenced_dir() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // Solution-style root tsconfig.json with no compilerOptions, only references.
    write_file(
        root,
        "tsconfig.json",
        r#"{
  // Nuxt 4 style solution config
  "files": [],
  "references": [
    { "path": "./.nuxt/tsconfig.app.json" }
  ]
}
"#,
    );
    write_file(
        root,
        ".nuxt/tsconfig.app.json",
        r#"{
  "compilerOptions": {
    "paths": {
      "vue": ["../node_modules/vue"],
      "~": ["../app"],
      "~/*": ["../app/*"],
      "@/*": ["../app/*"]
    }
  }
}
"#,
    );
    write_file(root, "app/composables/useAuth.ts", "export function useAuth() { return true; }\n");
    write_file(root, "app/components/Badge.vue", "<script setup lang=\"ts\">\nexport const label = 'ok';\n</script>\n");
    write_file(
        root,
        "app/app.vue",
        r#"<template><Badge /></template>
<script setup lang="ts">
import { useAuth } from '@/composables/useAuth';
import Badge from '~/components/Badge.vue';
const ok = useAuth();
</script>
"#,
    );

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();
    sync_repo(&mut conn, root, &reg).unwrap();

    let auth_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'app/app.vue' AND e.kind = 'imports' AND e.target_name = 'useAuth'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(auth_target.as_deref(), Some("app/composables/useAuth.ts"));

    let badge_target: Option<String> = conn
        .query_row(
            "SELECT tf.path FROM edges e
             JOIN files sf ON sf.id = e.source_file_id
             LEFT JOIN files tf ON tf.id = e.target_file_id
             WHERE sf.path = 'app/app.vue' AND e.kind = 'imports' AND e.target_module = '~/components/Badge.vue'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(badge_target.as_deref(), Some("app/components/Badge.vue"));
}
