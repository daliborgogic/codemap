mod common;

use code_map::db::open_db;
use code_map::index::sync::sync_repo;
use code_map::lang::GrammarRegistry;
use common::{init_git_repo, write_file};
use std::fs;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn extracts_all_v1_languages_and_respects_vue_offsets() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_git_repo(root);

    // Ignored / skipped files
    write_file(root, ".gitignore", "ignored_dir/\n");
    write_file(root, "ignored_dir/skip.ts", "export function shouldSkip() {}\n");
    write_file(root, "node_modules/pkg/index.js", "module.exports = 1;\n");
    write_file(root, "dist/bundle.js", "export const bundled = true;\n");
    write_file(root, "app.min.js", "function a(){}\n");
    write_file(root, "package-lock.json", "{}\n");
    fs::write(root.join("binary.ts"), b"export const x = 1;\x00\xff").unwrap();

    // TypeScript
    write_file(
        root,
        "src/service.ts",
        r#"import { helper } from './helper';
import type { User } from '@/types';

export interface UserRepo {
  findById(id: string): Promise<User | null>;
}

export type UserId = string;

export class UserService implements UserRepo {
  async findById(id: string): Promise<User | null> {
    return helper(id);
  }
}

export function createService(): UserService {
  return new UserService();
}

export const DEFAULT_TIMEOUT = 5000;
"#,
    );

    // Vue SFC with <script setup lang="ts"> starting after <template>
    write_file(
        root,
        "src/UserCard.vue",
        r#"<template>
  <div class="card">
    <user-avatar :src="avatar" />
    <BadgeChip label="pro" />
  </div>
</template>

<script setup lang="ts">
import UserAvatar from './UserAvatar.vue';
import BadgeChip from './BadgeChip.vue';

interface Props {
  avatar: string;
}

defineProps<Props>();

function handleSelect(id: string): void {
  console.log(id);
}
</script>
"#,
    );

    // HTML with local script src
    write_file(
        root,
        "public/index.html",
        r#"<!doctype html>
<html>
  <body>
    <script src="./boot.js"></script>
  </body>
</html>
"#,
    );

    // Rust
    write_file(
        root,
        "src/lib.rs",
        r#"pub mod service;
use crate::service::helper;

pub struct Engine {
    pub count: usize,
}

impl Engine {
    pub fn run(&self) -> usize {
        helper(self.count)
    }
}

pub fn start() -> Engine {
    Engine { count: 1 }
}
"#,
    );

    // SQL (including SQLite FTS5 virtual table, index, trigger, foreign key)
    write_file(
        root,
        "migrations/001_init.sql",
        r#"CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    email TEXT NOT NULL UNIQUE
);

CREATE TABLE sessions (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id),
    token TEXT NOT NULL
);

CREATE VIRTUAL TABLE users_fts USING fts5(
    email,
    user_id UNINDEXED,
    tokenize='unicode61'
);

CREATE INDEX idx_sessions_user ON sessions(user_id);

CREATE TABLE kv_strict (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
) STRICT;

CREATE TABLE tag_map (
    item_id INTEGER NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY (item_id, tag)
) WITHOUT ROWID;

CREATE TRIGGER trg_users_delete AFTER DELETE ON users
BEGIN
    DELETE FROM sessions WHERE user_id = OLD.id;
END;
"#,
    );

    let db_path = root.join(".code-map.db");
    let mut conn = open_db(&db_path).unwrap();
    let registry = GrammarRegistry::new();

    let stats = sync_repo(&mut conn, root, &registry).unwrap();
    assert_eq!(stats.indexed, 5, "expected only 5 valid source files indexed");
    assert_eq!(stats.deleted, 0);
    let file_paths: Vec<String> = conn
        .prepare("SELECT path FROM files ORDER BY path")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        file_paths,
        vec![
            "migrations/001_init.sql",
            "public/index.html",
            "src/UserCard.vue",
            "src/lib.rs",
            "src/service.ts",
        ]
    );

    // Verify .git/info/exclude got `.code-map.db*` without modifying `.gitignore`
    let exclude = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(exclude.contains(".code-map.db*"));
    let gitignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(!gitignore.contains(".code-map.db"));

    // Verify TypeScript symbols & signatures exclude bodies
    let ts_syms: Vec<(String, String, String, i64)> = conn
        .prepare(
            "SELECT s.name, s.kind, s.signature, s.is_exported
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.path = 'src/service.ts' ORDER BY s.start_line",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(ts_syms.iter().any(|(n, k, s, e)| n == "UserService" && k == "class" && *e == 1 && !s.contains("return helper")));
    assert!(ts_syms.iter().any(|(n, k, _, _)| n == "findById" && k == "method"));
    assert!(ts_syms.iter().any(|(n, k, _, _)| n == "UserRepo" && k == "interface"));
    assert!(ts_syms.iter().any(|(n, k, _, _)| n == "UserId" && k == "type"));
    assert!(ts_syms.iter().any(|(n, k, _, _)| n == "createService" && k == "function"));
    assert!(ts_syms.iter().any(|(n, k, _, _)| n == "DEFAULT_TIMEOUT" && k == "const"));

    // Verify Vue SFC line offset is preserved accurately (`handleSelect` is on line 18)
    let vue_line: i64 = conn
        .query_row(
            "SELECT s.start_line FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.path = 'src/UserCard.vue' AND s.name = 'handleSelect'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(vue_line, 18, "Vue script line offset must match file line numbers");

    // Verify Vue template component references extracted (kebab -> PascalCase)
    let vue_refs: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT e.target_name, e.target_module FROM edges e JOIN files f ON f.id = e.source_file_id
             WHERE f.path = 'src/UserCard.vue' AND e.kind = 'references'",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(vue_refs.iter().any(|(n, m)| n == "UserAvatar" && m.as_deref() == Some("./UserAvatar.vue")));
    assert!(vue_refs.iter().any(|(n, m)| n == "BadgeChip" && m.as_deref() == Some("./BadgeChip.vue")));

    // Verify HTML script src import
    let html_imp: String = conn
        .query_row(
            "SELECT e.target_module FROM edges e JOIN files f ON f.id = e.source_file_id
             WHERE f.path = 'public/index.html' AND e.kind = 'imports'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(html_imp, "./boot.js");

    // Verify Rust symbols
    let rs_names: Vec<(String, String)> = conn
        .prepare(
            "SELECT s.name, s.kind FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.path = 'src/lib.rs'",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(rs_names.iter().any(|(n, k)| n == "Engine" && k == "struct"));
    assert!(rs_names.iter().any(|(n, k)| n == "run" && k == "method"));
    assert!(rs_names.iter().any(|(n, k)| n == "start" && k == "function"));

    // Verify SQL symbols including CREATE VIRTUAL TABLE ... USING fts5
    let sql_syms: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT s.name, s.kind, s.signature FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.path = 'migrations/001_init.sql' ORDER BY s.start_line",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(sql_syms.iter().any(|(n, k, s)| n == "users" && k == "table" && s.contains("email")));
    assert!(sql_syms.iter().any(|(n, k, _)| n == "sessions" && k == "table"));
    assert!(sql_syms.iter().any(|(n, k, s)| n == "users_fts" && k == "virtual_table" && s.contains("fts5")));
    assert!(sql_syms.iter().any(|(n, k, _)| n == "kv_strict" && k == "table"));
    assert!(sql_syms.iter().any(|(n, k, _)| n == "tag_map" && k == "table"));
    assert!(sql_syms.iter().any(|(n, k, _)| n == "idx_sessions_user" && k == "index"));
    assert!(sql_syms.iter().any(|(n, k, _)| n == "trg_users_delete" && k == "trigger"));
}

#[test]
fn incremental_sync_fast_skip_hash_skip_reparse_and_cascade_delete() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "a.ts", "export function alpha() { return 1; }\n");
    write_file(root, "b.ts", "export function beta() { return 2; }\n");

    let db_path = root.join(".code-map.db");
    let mut conn = open_db(&db_path).unwrap();
    let registry = GrammarRegistry::new();

    // 1. Initial sync
    let s1 = sync_repo(&mut conn, root, &registry).unwrap();
    assert_eq!(s1.indexed, 2);

    // 2. No-op sync -> fast skip via mtime + size
    let s2 = sync_repo(&mut conn, root, &registry).unwrap();
    assert_eq!(s2.skipped_fast, 2);
    assert_eq!(s2.indexed, 0);

    // 3. Rewrite identical content with bumped mtime -> skipped via SHA-256
    thread::sleep(Duration::from_millis(20));
    write_file(root, "a.ts", "export function alpha() { return 1; }\n");
    let s3 = sync_repo(&mut conn, root, &registry).unwrap();
    assert_eq!(s3.skipped_hash, 1);
    assert_eq!(s3.skipped_fast, 1);
    assert_eq!(s3.indexed, 0);

    // 4. Modify content -> re-parsed
    thread::sleep(Duration::from_millis(20));
    write_file(root, "a.ts", "export function alphaRenamed() { return 42; }\n");
    let s4 = sync_repo(&mut conn, root, &registry).unwrap();
    assert_eq!(s4.indexed, 1);
    let fts_hit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'alphaRenamed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_hit, 1);
    let old_hit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'symbol_name : alpha'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_hit, 0);
    let camel_hit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'renamed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(camel_hit, 1, "camelCase sub-token 'renamed' should be searchable");

    // 5. Delete file -> cascaded removal from files, symbols, edges, and symbols_fts
    fs::remove_file(root.join("b.ts")).unwrap();
    let s5 = sync_repo(&mut conn, root, &registry).unwrap();
    assert_eq!(s5.deleted, 1);
    let b_files: i64 = conn
        .query_row("SELECT COUNT(*) FROM files WHERE path = 'b.ts'", [], |r| r.get(0))
        .unwrap();
    let b_fts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'beta'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(b_files, 0);
    assert_eq!(b_fts, 0);
}
