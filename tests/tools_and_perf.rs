mod common;

use code_map::db::open_db;
use code_map::tools::budget::estimate_tokens;
use code_map::tools::map_repo::{run_map_repo, MapRepoOptions};
use code_map::tools::read_slice::{run_read_slice, ReadSliceOptions};
use code_map::tools::trace_symbol::{run_trace_symbol, TraceSymbolOptions};
use code_map::lang::GrammarRegistry;
use common::{commit_all, init_git_repo, write_file};
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn bin_path() -> PathBuf {
    let release = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/release/code-map");
    if release.is_file() {
        release
    } else {
        PathBuf::from(env!("CARGO_BIN_EXE_code-map"))
    }
}

#[test]
fn map_trace_and_read_slice_behave_deterministically_within_budgets() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_git_repo(root);

    write_file(
        root,
        "src/core.ts",
        r#"export interface Item { id: string; }

export function computeScore(item: Item): number {
  const base = item.id.length * 10;
  return base + 42;
}
"#,
    );
    write_file(
        root,
        "src/mid.ts",
        r#"import { computeScore, type Item } from './core';

export function rankItem(item: Item): number {
  return computeScore(item) * 2;
}
"#,
    );
    write_file(
        root,
        "src/entry.ts",
        r#"import { rankItem } from './mid';

export function handleRequest(id: string): number {
  return rankItem({ id });
}
"#,
    );

    // Extra noise files to test budget pruning and co_changes top-5 cap.
    for i in 0..7 {
        write_file(
            root,
            &format!("src/extra_{i}.ts"),
            &format!("export function extraFn{i}(x: number): number {{ return x + {i}; }}\n"),
        );
    }
    commit_all(root, "initial");

    // Create co-change history linking core.ts with 6 other files (top 5 should be returned).
    for i in 0..6 {
        write_file(root, "src/core.ts", &format!("export interface Item {{ id: string; }}\n\nexport function computeScore(item: Item): number {{\n  const base = item.id.length * 10;\n  return base + {i};\n}}\n"));
        write_file(root, &format!("src/extra_{i}.ts"), &format!("export function extraFn{i}(x: number): number {{ return x + {}; }}\n", i + 10));
        commit_all(root, &format!("cochange {i}"));
    }
    // Add two distinct co-change commits between core.ts and mid.ts so mid.ts ranks #1 (count=3).
    for k in 0..2 {
        write_file(root, "src/core.ts", &format!("export interface Item {{ id: string; }}\n\nexport function computeScore(item: Item): number {{\n  const base = item.id.length * 10;\n  return base + {};\n}}\n", 100 + k));
        write_file(root, "src/mid.ts", &format!("import {{ computeScore, type Item }} from './core';\n\nexport function rankItem(item: Item): number {{\n  return computeScore(item) * {};\n}}\n", 3 + k));
        commit_all(root, &format!("core+mid {k}"));
    }

    // Vue SFC for exact 1-based line offset check through read_slice.
    write_file(
        root,
        "src/Widget.vue",
        "<template>\n  <div class=\"w\">{{ msg }}</div>\n</template>\n\n<script setup lang=\"ts\">\nconst msg = 'čćšđž';\n\nexport function greetWidget(): string {\n  return msg;\n}\n</script>\n",
    );

    // Large class (>200 lines) for non-interactive outline guard.
    let mut big = String::from("export class MegaProcessor {\n");
    for m in 0..22 {
        big.push_str(&format!(
            "  step{m}(x: number): number {{\n    const a = x + {m};\n    const b = a * 2;\n    const c = b - 1;\n    const d = c + 3;\n    const e = d * 4;\n    const f = e + 5;\n    const g = f - 6;\n    const h = g + 7;\n    return h;\n  }}\n"
        ));
    }
    big.push_str("}\n");
    write_file(root, "src/mega.ts", &big);

    let mut conn = open_db(&root.join(".code-map.db")).unwrap();
    let reg = GrammarRegistry::new();

    // --- map_repo ---
    let m1 = run_map_repo(
        &mut conn,
        root,
        &reg,
        &MapRepoOptions {
            focus: vec!["computeScore".to_string()],
            budget: 260,
        },
    )
    .unwrap();
    let m1_txt = m1.render_text();
    assert!(
        estimate_tokens(&m1_txt) <= 260,
        "map_repo exceeded budget: {} > 260\n{m1_txt}",
        estimate_tokens(&m1_txt)
    );
    assert!(m1_txt.contains("src/core.ts"));
    assert!(!m1_txt.contains("const base ="), "map_repo must NOT leak implementation bodies");
    assert!(!m1_txt.contains("[truncated]"), "map_repo should prune symbols/files cleanly instead of hard-truncating:\n{m1_txt}");
    assert!(m1.included_files < m1.total_files || m1.included_symbols < m1.total_symbols);

    // Deterministic output on repeated call
    let m2 = run_map_repo(
        &mut conn,
        root,
        &reg,
        &MapRepoOptions {
            focus: vec!["computeScore".to_string()],
            budget: 260,
        },
    )
    .unwrap();
    assert_eq!(m1_txt, m2.render_text());

    // --- trace_symbol depth 2 ---
    let tr = run_trace_symbol(
        &mut conn,
        root,
        &reg,
        &TraceSymbolOptions {
            name: "src/core.ts:computeScore".to_string(),
            depth: 2,
            budget: 1200,
        },
    )
    .unwrap();
    let tr_txt = tr.render_text();
    assert!(estimate_tokens(&tr_txt) <= 1200);
    assert_eq!(tr.definition.file, "src/core.ts");
    assert!(tr.callers.iter().any(|e| e.depth == 1 && e.file == "src/mid.ts"));
    assert!(tr.callers.iter().any(|e| e.depth == 2 && e.file == "src/entry.ts"));
    assert_eq!(tr.co_changes.len(), 5, "co_changes must be capped at top 5");
    assert_eq!(tr.co_changes[0].path, "src/mid.ts");

    // Tight budget enforcement on trace_symbol
    let tr_tight = run_trace_symbol(
        &mut conn,
        root,
        &reg,
        &TraceSymbolOptions {
            name: "computeScore".to_string(),
            depth: 2,
            budget: 100,
        },
    )
    .unwrap();
    assert!(estimate_tokens(&tr_tight.render_text()) <= 100);

    // --- read_slice ---
    let sl = run_read_slice(
        &mut conn,
        root,
        &reg,
        &ReadSliceOptions {
            file: "src/mid.ts".to_string(),
            symbol: Some("rankItem".to_string()),
            context: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let sl_txt = sl.render_text();
    assert!(!sl.outline_only);
    assert!(sl_txt.contains("import { computeScore"));
    assert!(sl_txt.contains("export function rankItem"));

    // >200 line guard returns outline without dumping full class
    let mega_outline = run_read_slice(
        &mut conn,
        root,
        &reg,
        &ReadSliceOptions {
            file: "src/mega.ts".to_string(),
            symbol: Some("MegaProcessor".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(mega_outline.outline_only);
    assert!(!mega_outline.outline.is_empty());
    assert!(mega_outline.content.is_none());

    // --force overrides outline guard
    let mega_forced = run_read_slice(
        &mut conn,
        root,
        &reg,
        &ReadSliceOptions {
            file: "src/mega.ts".to_string(),
            symbol: Some("MegaProcessor".to_string()),
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!mega_forced.outline_only);
    assert!(mega_forced.content.is_some());

    // Path traversal rejected
    let esc = run_read_slice(
        &mut conn,
        root,
        &reg,
        &ReadSliceOptions {
            file: "../outside.ts".to_string(),
            lines: Some((1, 5)),
            ..Default::default()
        },
    );
    assert!(esc.is_err());

    // Checklist #6: exact 1-based line offset in Vue SFC via read_slice (no off-by-one!)
    let vue_sl = run_read_slice(
        &mut conn,
        root,
        &reg,
        &ReadSliceOptions {
            file: "src/Widget.vue".to_string(),
            symbol: Some("greetWidget".to_string()),
            context: 0,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(vue_sl.actual_start, 8);
    assert!(vue_sl.content.as_deref().unwrap().starts_with(" 8 | export function greetWidget()"));

    // Checklist #11: UTF-8 multibyte safety in clamp_to_budget (Serbian diacritics + em-dash)
    let multibyte = "čćšđž ČĆŠĐŽ — multibyte UTF-8 indexing with strict token budget\n".repeat(20);
    let clamped = code_map::tools::budget::clamp_to_budget(multibyte, 25);
    assert!(estimate_tokens(&clamped) <= 25);
    let clamped_tiny = code_map::tools::budget::clamp_to_budget("čćšđž—test".repeat(10), 3);
    assert!(estimate_tokens(&clamped_tiny) <= 3);

    // Unresolved generic/stdlib calls are filtered out; repo-symbol unresolved hypotheses capped at 5.
    write_file(
        root,
        "src/noise.ts",
        r#"export function customA() {}
export function customB() {}
export function customC() {}
export function customD() {}
export function customE() {}
export function customF() {}
export function customG() {}
export function new() {}
export function get() {}
export function toString() {}
export function noisyCaller(obj: any) {
  obj.new();
  obj.get();
  obj.toString();
  obj.unknownExternal();
  obj.customA();
  obj.customB();
  obj.customC();
  obj.customD();
  obj.customE();
  obj.customF();
  obj.customG();
}
"#,
    );
    let tr_noisy = run_trace_symbol(
        &mut conn,
        root,
        &reg,
        &TraceSymbolOptions {
            name: "noisyCaller".to_string(),
            depth: 1,
            budget: 1200,
        },
    )
    .unwrap();
    let unresolved: Vec<&str> = tr_noisy
        .callees
        .iter()
        .filter(|e| !e.resolved)
        .map(|e| e.target.as_str())
        .collect();
    assert!(unresolved.len() <= 5, "expected <=5 unresolved callees, got {unresolved:?}");
    for banned in ["new", "get", "toString", "unknownExternal"] {
        assert!(!unresolved.contains(&banned), "unexpected noise callee '{banned}' in {unresolved:?}");
    }

    // CLI `--json` output parses cleanly
    let out = Command::new(bin_path())
        .args(["--root", root.to_str().unwrap(), "map", "--focus", "rankItem", "--budget", "400", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["budget_tokens"], 400);
}

#[test]
fn cli_performance_meets_sync_and_query_targets() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_git_repo(root);

    // Generate an 80-file multi-language repo.
    for i in 0..40 {
        let import_line = if i > 0 {
            format!("import {{ modFn{} }} from './mod_{}';\n", i - 1, i - 1)
        } else {
            String::new()
        };
        let call_line = if i > 0 {
            format!("  return modFn{}(x) + {i};\n", i - 1)
        } else {
            format!("  return x + {i};\n")
        };
        write_file(
            root,
            &format!("src/mod_{i}.ts"),
            &format!("{import_line}export function modFn{i}(x: number): number {{\n{call_line}}}\n"),
        );
    }
    for i in 0..20 {
        write_file(
            root,
            &format!("src/Comp{i}.vue"),
            &format!(
                "<template><div>{{{{ label }}}}</div></template>\n<script setup lang=\"ts\">\nimport {{ modFn{i} }} from './mod_{i}';\nconst label = String(modFn{i}(1));\n</script>\n"
            ),
        );
    }
    for i in 0..10 {
        write_file(
            root,
            &format!("rust/r_{i}.rs"),
            &format!("pub fn rust_fn_{i}(v: usize) -> usize {{ v + {i} }}\n"),
        );
    }
    for i in 0..10 {
        write_file(
            root,
            &format!("sql/m_{i:02}.sql"),
            &format!("CREATE TABLE tbl_{i} (id INTEGER PRIMARY KEY, name TEXT);\n"),
        );
    }
    commit_all(root, "seed 80 files");

    let exe = bin_path();

    // Warm initial index.
    let init = Command::new(&exe)
        .args(["--root", root.to_str().unwrap(), "sync"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));

    // Modify 5 files -> incremental CLI `sync` must stay < 100 ms.
    thread::sleep(Duration::from_millis(20));
    for i in 0..5 {
        write_file(
            root,
            &format!("src/mod_{i}.ts"),
            &format!("export function modFn{i}(x: number): number {{ return x + {}; }}\n", i + 100),
        );
    }
    let t_sync = Instant::now();
    let sync_out = Command::new(&exe)
        .args(["--root", root.to_str().unwrap(), "sync"])
        .output()
        .unwrap();
    let sync_ms = t_sync.elapsed().as_secs_f64() * 1000.0;
    assert!(sync_out.status.success());
    assert!(
        sync_ms < 100.0,
        "incremental sync for 5 files took {sync_ms:.1} ms (target < 100 ms)"
    );

    // Warm CLI `map` (runs lazy sync + ranking + budgeting) must stay < 50 ms (best of 3).
    let mut best_map = f64::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        let out = Command::new(&exe)
            .args(["--root", root.to_str().unwrap(), "map", "--focus", "modFn20", "--budget", "1500"])
            .output()
            .unwrap();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        assert!(out.status.success());
        best_map = best_map.min(ms);
    }
    assert!(
        best_map < 50.0,
        "map_repo CLI took {best_map:.1} ms (target < 50 ms)"
    );

    // Warm CLI `trace` must stay < 50 ms (best of 3).
    let mut best_trace = f64::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        let out = Command::new(&exe)
            .args(["--root", root.to_str().unwrap(), "trace", "--name", "modFn20", "--depth", "1", "--budget", "1200"])
            .output()
            .unwrap();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        assert!(out.status.success());
        best_trace = best_trace.min(ms);
    }
    assert!(
        best_trace < 50.0,
        "trace_symbol CLI took {best_trace:.1} ms (target < 50 ms)"
    );

    eprintln!(
        "PERF (release CLI, 80 files): sync_5_files={sync_ms:.1}ms, map={best_map:.1}ms, trace={best_trace:.1}ms"
    );
}
