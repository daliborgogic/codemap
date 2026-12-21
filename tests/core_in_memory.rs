use code_map::core::{
    index_in_memory, CommitRecord, FileInput, MemoryConfigSource,
};
use code_map::db::open_db;
use code_map::db::queries::top_co_changes;
use code_map::graph::ranking::rank_files_and_symbols;
use code_map::index::sync::sync_memory_batch;
use code_map::lang::GrammarRegistry;
use tempfile::TempDir;

#[test]
fn pure_in_memory_extract_resolve_and_co_changes_without_filesystem() {
    let registry = GrammarRegistry::new();

    let mut files = vec![
        FileInput {
            path: "tsconfig.json".to_string(),
            bytes: br#"{
  "files": [],
  "references": [{ "path": "./.nuxt/tsconfig.app.json" }]
}"#
            .to_vec(),
        },
        FileInput {
            path: ".nuxt/tsconfig.app.json".to_string(),
            bytes: br#"{
  "compilerOptions": {
    "paths": {
      "@/*": ["../app/*"],
      "~/*": ["../app/*"]
    }
  }
}"#
            .to_vec(),
        },
        FileInput {
            path: "Cargo.toml".to_string(),
            bytes: br#"[package]
name = "edge-demo"
version = "0.1.0"
"#
            .to_vec(),
        },
        FileInput {
            path: "app/utils/calc.ts".to_string(),
            bytes: b"export function calcTax(v: number): number { return v * 0.2; }\n".to_vec(),
        },
        FileInput {
            path: "app/components/TaxBox.vue".to_string(),
            bytes: br#"<template>
  <div>{{ value }}</div>
</template>
<script setup lang="ts">
import { calcTax } from '@/utils/calc';
const value = calcTax(100);
</script>
"#
            .to_vec(),
        },
        FileInput {
            path: "src/db/mod.rs".to_string(),
            bytes: b"pub mod queries;\npub fn boot() -> usize { queries::count() }\n".to_vec(),
        },
        FileInput {
            path: "src/db/queries.rs".to_string(),
            bytes: b"pub fn count() -> usize { 1 }\n".to_vec(),
        },
        FileInput {
            path: "migrations/001.sql".to_string(),
            bytes: br#"CREATE TABLE items (id INTEGER PRIMARY KEY);
CREATE VIRTUAL TABLE items_fts USING fts5(id);
CREATE INDEX idx_items_id ON items(id);
"#
            .to_vec(),
        },
        // Binary bytes & ignored vendor paths must be skipped cleanly.
        FileInput {
            path: "app/binary.ts".to_string(),
            bytes: b"export const x = 1;\x00\xff".to_vec(),
        },
        FileInput {
            path: "node_modules/pkg/index.js".to_string(),
            bytes: b"module.exports = {};\n".to_vec(),
        },
    ];

    let configs = MemoryConfigSource::from_files(&files);

    // Build 5 normal commits + 1 bulk commit touching 22 files (must be skipped).
    let mut commits = vec![
        CommitRecord {
            timestamp: 100,
            files: vec!["app/utils/calc.ts".into(), "app/components/TaxBox.vue".into()],
        },
        CommitRecord {
            timestamp: 200,
            files: vec!["app/utils/calc.ts".into(), "app/components/TaxBox.vue".into()],
        },
    ];
    let bulk_files: Vec<String> = (0..22).map(|i| format!("bulk/f_{i}.ts")).collect();
    commits.push(CommitRecord {
        timestamp: 300,
        files: bulk_files,
    });

    // Drop non-source inputs to confirm index_in_memory handles mixed input slices.
    files.push(FileInput {
        path: "README.md".to_string(),
        bytes: b"# docs\n".to_vec(),
    });

    let out = index_in_memory(&files, &[], &[], &commits, &configs, &registry).unwrap();

    // Only 5 supported non-binary source files parsed.
    let parsed_paths: Vec<&str> = out.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        parsed_paths,
        vec![
            "app/components/TaxBox.vue",
            "app/utils/calc.ts",
            "migrations/001.sql",
            "src/db/mod.rs",
            "src/db/queries.rs",
        ]
    );
    assert!(out.skipped_paths.iter().any(|p| p == "app/binary.ts"));
    assert!(out.skipped_paths.iter().any(|p| p == "node_modules/pkg/index.js"));

    // Vue 1-based line offset preserved (`const value = calcTax(100);` is line 6).
    let vue_file = out
        .files
        .iter()
        .find(|f| f.path == "app/components/TaxBox.vue")
        .unwrap();
    let val_sym = vue_file.symbols.iter().find(|s| s.name == "value").unwrap();
    assert_eq!(val_sym.start_line, 6);

    // Cross-file Nuxt alias edge resolved purely in memory!
    assert!(out.resolved_edges.iter().any(|r| {
        r.source_path == "app/components/TaxBox.vue" && r.target_path == "app/utils/calc.ts"
    }));
    // Rust `mod queries;` + `queries::count()` resolved purely in memory!
    assert!(out
        .resolved_edges
        .iter()
        .any(|r| r.source_path == "src/db/mod.rs" && r.target_path == "src/db/queries.rs"));
    // SQL virtual_table extracted and index edge resolved to same file.
    let sql_file = out
        .files
        .iter()
        .find(|f| f.path == "migrations/001.sql")
        .unwrap();
    assert!(sql_file
        .symbols
        .iter()
        .any(|s| s.name == "items_fts" && s.kind == "virtual_table"));

    // Co-changes kept only the 2-file commits and skipped the 22-file bulk commit.
    assert_eq!(out.co_changes.len(), 1);
    assert_eq!(out.co_changes[0].file_a, "app/components/TaxBox.vue");
    assert_eq!(out.co_changes[0].file_b, "app/utils/calc.ts");
    assert_eq!(out.co_changes[0].co_commit_count, 2);
}

#[test]
fn sync_memory_batch_populates_sqlite_without_repo_on_disk() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("edge.db");
    let mut conn = open_db(&db_path).unwrap();
    let registry = GrammarRegistry::new();

    let initial = vec![
        FileInput {
            path: "src/a.ts".into(),
            bytes: b"import { helper } from './b';\nexport function entry() { return helper(); }\n".to_vec(),
        },
        FileInput {
            path: "src/b.ts".into(),
            bytes: b"export function helper() { return 1; }\n".to_vec(),
        },
    ];
    let commits = vec![CommitRecord {
        timestamp: 1000,
        files: vec!["src/a.ts".into(), "src/b.ts".into()],
    }];
    let configs = MemoryConfigSource::new();

    let s1 = sync_memory_batch(
        &mut conn,
        &initial,
        &[],
        &commits,
        Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
        &configs,
        &registry,
    )
    .unwrap();
    assert_eq!(s1.indexed, 2);
    assert!(s1.git_updated);

    let ranked = rank_files_and_symbols(&conn, &["entry".to_string()]).unwrap();
    assert_eq!(ranked.files[0].file.path, "src/a.ts");

    let cc = top_co_changes(&conn, "src/a.ts", 5).unwrap();
    assert_eq!(cc.len(), 1);
    assert_eq!(cc[0].path, "src/b.ts");

    // Incremental delete batch cascades cleanly from symbols_fts.
    let s2 = sync_memory_batch(
        &mut conn,
        &[],
        &["src/b.ts".to_string()],
        &[],
        None,
        &configs,
        &registry,
    )
    .unwrap();
    assert_eq!(s2.deleted, 1);

    let b_fts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols_fts WHERE file_path = 'src/b.ts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(b_fts, 0);
}
