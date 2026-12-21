# `code-map`

A fast, local, single-binary Rust CLI (and thin stdio MCP wrapper) that indexes a repository into a single `.code-map.db` SQLite file (WAL + FTS5) and exposes three strictly token-budgeted tools for AI coding agents.

## Design Principles
- **Zero heavy infrastructure:** No Docker, no vector DB, no background daemon, no external services.
- **Lazy sync:** Every query runs a fast incremental sync (`mtime` + `size_bytes` -> SHA-256 -> Tree-sitter re-parse + cascade deletes + edge re-resolution + HEAD-checked git co-changes).
- **Deterministic signals only:** Tree-sitter AST, conservative dependency graph, SQLite FTS5, and git co-change history (skipping bulk commits touching `> 20` files).
- **Strict token budgets:** Every response is deterministically ranked and truncated within the requested token budget (`~4 chars/token`).
- **Clean git hygiene:** Automatically appends `.code-map.db*` to `<gitdir>/info/exclude` without touching foreign repositories' `.gitignore` files.

## Supported Languages (v1)
- **TypeScript / TSX / JavaScript / JSX** (`.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`) — functions, classes, methods, interfaces, types, enums, consts, route handlers, ES/CJS/dynamic imports, `extends`/`implements`, conservative calls, plus extensionless & JSONC `tsconfig.json` `paths` alias resolution (`@/*`, `baseUrl`, ESM `.js -> .ts`).
- **Vue SFC & HTML** (`.vue`, `.html`, `.htm`) — delegates `<script>` / `<script setup>` blocks to the TS/JS parser with exact file line offsets, extracts `<script setup>` macros and `<template>` component references.
- **SQL** (`.sql`) — `CREATE TABLE`, `CREATE VIRTUAL TABLE` (including SQLite FTS5), `CREATE INDEX`, `CREATE TRIGGER`, `CREATE VIEW`, compact column signatures, and `REFERENCES`/`ON` table edges.
- **Rust** (`.rs`) — `fn`, `struct`, `enum`, `trait`, `impl` methods, `type`, `const`/`static`, `mod`, `macro_rules!`, flattened `use` trees, and trait `implements` edges.

The grammar registry (`src/lang/mod.rs`) is trait-based so new languages register in one line.

## Build
```bash
cargo build --release
# binary: target/release/code-map
```

## CLI Usage
```bash
# Manual incremental sync (optional; map/trace/read auto-sync before querying)
./target/release/code-map sync

# 1. Skeleton map of the repository (strictly <= budget tokens)
./target/release/code-map map --focus co_changes --budget 1500
./target/release/code-map map --focus sync_repo --focus schema.sql --json

# 2. Trace symbol definition, callers/imported_by, callees/imports, and top 5 git co-changes
./target/release/code-map trace --name sync_repo --depth 2 --budget 1200
./target/release/code-map trace --name src/index/git.rs:sync_co_changes --json

# 3. Read ONLY a symbol or line range (non-interactive outline guard above 200 lines)
./target/release/code-map read --file src/db/schema.sql --symbol symbols_fts
./target/release/code-map read --file src/index/git.rs --lines 120-165 --context 3 --with-imports
./target/release/code-map read --file src/large.ts --symbol MegaClass --force
```

## MCP Server (Stdio)
Run the thin JSON-RPC 2.0 MCP wrapper calling the exact same tool functions:
```json
{
  "mcpServers": {
    "code-map": {
      "command": "code-map",
      "args": ["mcp", "--root", "/path/to/repo"]
    }
  }
}
```
Exposes `map_repo`, `trace_symbol`, and `read_slice`.

## Agent & Scout Workflow
- [`AGENTS.md`](AGENTS.md) — concise workflow rules for coding agents (both standalone and Executor Mode with a Context Pack).
- [`prompts/scout.md`](prompts/scout.md) — read-only Scout sub-agent prompt producing a standardized 2,000–3,500 token Context Pack (`Scope & Entry Points`, `Target Slices`, `Contracts, Types & Callers`, `Hidden Coupling & Verification`, `Open Risks & Unknowns`, `Discarded Paths`).

## Scripts
- [`scripts/verify_review.zsh`](scripts/verify_review.zsh) — macOS end-to-end verification script (release build, `.git/info/exclude`, WAL/FTS5 parity, FTS5 sanitization, cold-start latencies, MCP stdio JSON-RPC, `cargo test`).
- [`scripts/scout-exec.zsh`](scripts/scout-exec.zsh) — runs a read-only Scout into `<gitdir>/scout-pack.md`, verifies `git status` is untouched, checks token budget and required sections, then gates handoff to the Executor (`[Enter]` run, `[v]` edit, `[c]` `pbcopy`, `[q]` abort). Override tools via `SCOUT_CMD` / `EXEC_CMD` / `SCOUT_PROMPT`:
  ```zsh
  ./scripts/scout-exec.zsh "Add SQLite STRICT support verification"
  SCOUT_CMD='codex exec --sandbox read-only -' EXEC_CMD='codex exec -' ./scripts/scout-exec.zsh "Refactor edge resolver"
  ```

## Verification & Benchmark
```bash
cargo test --release
python3 bench/token_savings.py
```
