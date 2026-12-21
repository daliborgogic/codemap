use code_map::db::open_db;
use code_map::index::sync::sync_repo;
use code_map::lang::GrammarRegistry;
use code_map::tools::budget::estimate_tokens;
use code_map::tools::map_repo::{run_map_repo, MapRepoOptions};
use code_map::tools::read_slice::{run_read_slice, ReadSliceOptions};
use code_map::tools::trace_symbol::{run_trace_symbol, TraceSymbolOptions};
use std::path::PathBuf;
use tempfile::TempDir;

#[test]
fn self_repo_smoke_indexes_rust_and_schema_sql_and_real_co_changes() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("self.code-map.db");

    let mut conn = open_db(&db_path).unwrap();
    let reg = GrammarRegistry::new();
    let stats = sync_repo(&mut conn, &repo_root, &reg).unwrap();
    assert!(stats.indexed >= 15, "expected >=15 source files in self repo, got {}", stats.indexed);

    // Verify all 6 tables/virtual tables from src/db/schema.sql were extracted cleanly!
    let sql_syms: Vec<String> = conn
        .prepare(
            "SELECT s.name FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE f.path = 'src/db/schema.sql'
             ORDER BY s.name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for expected in ["meta", "files", "symbols", "edges", "co_changes", "symbols_fts"] {
        assert!(
            sql_syms.iter().any(|n| n == expected),
            "schema.sql missing symbol '{expected}'; got {sql_syms:?}"
        );
    }

    // Real git co-changes must exist across our phase commits.
    let cc_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM co_changes", [], |r| r.get(0))
        .unwrap();
    assert!(cc_count > 0, "expected real co_changes from phase commits");

    // 1. map_repo --focus co_changes surfaces src/index/git.rs and src/db/schema.sql within budget
    let map_res = run_map_repo(
        &mut conn,
        &repo_root,
        &reg,
        &MapRepoOptions {
            focus: vec!["co_changes".to_string()],
            budget: 1500,
        },
    )
    .unwrap();
    let map_txt = map_res.render_text();
    assert!(estimate_tokens(&map_txt) <= 1500);
    assert!(map_txt.contains("src/index/git.rs"), "map missing git.rs:\n{map_txt}");
    assert!(map_txt.contains("src/db/schema.sql"), "map missing schema.sql:\n{map_txt}");

    // 2. trace_symbol --name sync_repo returns definition and callers within budget
    let tr_res = run_trace_symbol(
        &mut conn,
        &repo_root,
        &reg,
        &TraceSymbolOptions {
            name: "sync_repo".to_string(),
            depth: 1,
            budget: 1200,
        },
    )
    .unwrap();
    let tr_txt = tr_res.render_text();
    assert!(estimate_tokens(&tr_txt) <= 1200);
    assert_eq!(tr_res.definition.file, "src/index/sync.rs");
    assert!(!tr_res.callers.is_empty(), "expected callers for sync_repo");

    // Verify real co_changes are returned for a file edited in our <=20-file phase commits
    let tr_git = run_trace_symbol(
        &mut conn,
        &repo_root,
        &reg,
        &TraceSymbolOptions {
            name: "sync_co_changes".to_string(),
            depth: 1,
            budget: 1200,
        },
    )
    .unwrap();
    assert!(
        !tr_git.co_changes.is_empty(),
        "expected real co_changes for src/index/git.rs from phase 2 commit"
    );

    // 3. trace_symbol --name open_db finds src/main.rs + src/mcp/mod.rs callers and queries.rs callees
    let tr_open = run_trace_symbol(
        &mut conn,
        &repo_root,
        &reg,
        &TraceSymbolOptions {
            name: "open_db".to_string(),
            depth: 1,
            budget: 1200,
        },
    )
    .unwrap();
    assert!(
        tr_open.callers.iter().any(|e| e.file == "src/main.rs"),
        "expected src/main.rs calling open_db via code_map crate import; got {:?}",
        tr_open.callers
    );
    assert!(
        tr_open.callers.iter().any(|e| e.file == "src/mcp/mod.rs"),
        "expected src/mcp/mod.rs calling open_db"
    );
    assert!(
        tr_open
            .callees
            .iter()
            .any(|e| e.resolved && e.file == "src/db/queries.rs" && e.target == "get_meta"),
        "expected queries::get_meta resolved to src/db/queries.rs; got {:?}",
        tr_open.callees
    );

    // 4. read_slice on schema.sql symbols_fts returns exact FTS5 DDL
    let sl_res = run_read_slice(
        &mut conn,
        &repo_root,
        &reg,
        &ReadSliceOptions {
            file: "src/db/schema.sql".to_string(),
            symbol: Some("symbols_fts".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let sl_txt = sl_res.render_text();
    assert!(sl_txt.contains("CREATE VIRTUAL TABLE IF NOT EXISTS symbols_fts USING fts5"));
}
