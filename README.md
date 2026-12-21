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

> **AST boundaries (v0.1):** `code-map` performs syntax-level Tree-sitter resolution, not full type checking. Relative/alias imports and same-file or explicitly imported calls are resolved deterministically; untyped/dynamic method calls (e.g. `obj.save()`) and external framework auto-imports are intentionally left `[unresolved]` rather than guessed.

## Build & Install
```bash
# Install directly from GitHub
cargo install --git https://github.com/daliborgogic/codemap

# Or build & install from a local clone
cargo build --release
cargo install --path .
```

The library crate also exposes a pure, filesystem-free indexing core (`code_map::core`) accepting in-memory `(path, bytes)` payloads and commit records for push/container-based edge indexing.

## Quick Setup (Copy-Paste Prompts)

Paste the matching prompt into your coding agent to install `code-map`, register it as an MCP server, and add minimal navigation rules.

<details>
<summary><strong>Claude Code</strong> — copy setup prompt</summary>

```text
Install and configure `code-map` (https://github.com/daliborgogic/codemap) in Claude Code for this repository:

1. If `code-map --version` is not available on PATH, install it:
   cargo install --git https://github.com/daliborgogic/codemap

2. Register the MCP server at user scope:
   claude mcp add code-map -- code-map mcp

3. Add this short block to `CLAUDE.md` (create if missing):
   ## Code Navigation (`code-map`)
   Every `code-map` command lazily syncs `.code-map.db` (never run `code-map sync` manually).
   - If the symbol name is already known, call `trace_symbol` (`--depth 1`) directly instead of `map_repo`.
   - Use `map_repo` (`--focus "<term>" --budget 1000`) only when the target file/symbol is unknown.
   - Use `read_slice` (`--file`, `--symbol` or `--lines`) instead of reading whole files over 120 lines.
   - Treat file-linked `trace_symbol` edges as AST-verified; verify `[unresolved]` matches before relying on them.

4. Verify by running `code-map map --budget 500` in this repository.
```

</details>

<details>
<summary><strong>OpenAI Codex</strong> — copy setup prompt</summary>

```text
Install and configure `code-map` (https://github.com/daliborgogic/codemap) in OpenAI Codex for this repository:

1. If `code-map --version` is not available on PATH, install it:
   cargo install --git https://github.com/daliborgogic/codemap

2. Register the MCP server:
   codex mcp add code-map -- code-map mcp

3. Add this short block to `AGENTS.md` (create if missing):
   ## Code Navigation (`code-map`)
   Every `code-map` command lazily syncs `.code-map.db` (never run `code-map sync` manually).
   - If the symbol name is already known, call `code-map trace --name "<symbol>" --depth 1 --budget 1200` directly instead of `map`.
   - Use `code-map map --focus "<term>" --budget 1000` only when the target file/symbol is unknown.
   - Use `code-map read --file <path> --symbol <name>` (or `--lines <start-end>`) instead of reading whole files over 120 lines.
   - Treat file-linked `trace` edges as AST-verified; verify `[unresolved]` matches before relying on them.

4. Verify by running `code-map map --budget 500` in this repository.
```

</details>

<details>
<summary><strong>Antigravity CLI (<code>agy</code>)</strong> — copy setup prompt</summary>

```text
Install and configure `code-map` (https://github.com/daliborgogic/codemap) in Antigravity CLI for this repository:

1. If `code-map --version` is not available on PATH, install it:
   cargo install --git https://github.com/daliborgogic/codemap

2. Register the MCP server:
   agy mcp add code-map code-map mcp

3. Add this short block to `AGENTS.md` (create if missing):
   ## Code Navigation (`code-map`)
   Every `code-map` command lazily syncs `.code-map.db` (never run `code-map sync` manually).
   - If the symbol name is already known, call `code-map trace --name "<symbol>" --depth 1 --budget 1200` directly instead of `map`.
   - Use `code-map map --focus "<term>" --budget 1000` only when the target file/symbol is unknown.
   - Use `code-map read --file <path> --symbol <name>` (or `--lines <start-end>`) instead of reading whole files over 120 lines.
   - Treat file-linked `trace` edges as AST-verified; verify `[unresolved]` matches before relying on them.

4. Verify by running `code-map map --budget 500` in this repository.
```

</details>

<details>
<summary><strong>Generic MCP / CLI Agent</strong> — copy config & rules</summary>

```json
{
  "mcpServers": {
    "code-map": {
      "command": "code-map",
      "args": ["mcp"]
    }
  }
}
```

Add to your agent rules file (`AGENTS.md` / `.cursorrules` / system prompt):

```markdown
## Code Navigation (`code-map`)
Every `code-map` command lazily syncs `.code-map.db` (never run `code-map sync` manually).
- If the symbol name is already known, call `code-map trace --name "<symbol>" --depth 1 --budget 1200` directly instead of `map`.
- Use `code-map map --focus "<term>" --budget 1000` only when the target file/symbol is unknown.
- Use `code-map read --file <path> --symbol <name>` (or `--lines <start-end>`) instead of reading whole files over 120 lines.
- Treat file-linked `trace` edges as AST-verified; verify `[unresolved]` matches before relying on them.
```

</details>

## CLI Usage
```bash
# Manual incremental sync (optional; map/trace/read auto-sync before querying)
code-map sync

# 1. Skeleton map of the repository (strictly <= budget tokens)
code-map map --focus co_changes --budget 1500
code-map map --focus sync_repo --focus schema.sql --json

# 2. Trace symbol definition, callers/imported_by, callees/imports, and top 5 git co-changes
code-map trace --name sync_repo --depth 2 --budget 1200
code-map trace --name src/index/git.rs:sync_co_changes --json

# 3. Read ONLY a symbol or line range (non-interactive outline guard above 200 lines)
code-map read --file src/db/schema.sql --symbol symbols_fts
code-map read --file src/index/git.rs --lines 120-165 --context 3 --with-imports
code-map read --file src/large.ts --symbol MegaClass --force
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

## Benchmarks

All latency numbers measure **end-to-end cold CLI execution** of the `--release` binary (process start, lazy sync check, SQLite query, and formatted output)—not in-process timings and no background daemon.

> Test environment: macOS (`Apple M2`), `code-map v0.1.0` (`--release`).

### 1. Real End-to-End Agent Sessions (`vuejs/core`, 5 tasks)

Measured with `python3 bench/agent_bench.py` across **20 isolated agent runs** on `vuejs/core @ ea9e52c` (565 files / 178,731 LOC, 300 commits of git history). Each arm ran in its own clean copy of the repo (zero `code-map` calls and no `.code-map.db` in baseline; one-time `code-map sync` of `~1.1s` before the task loop in the `code-map` arm; `git status --porcelain` verified clean after every run).

| Agent CLI | Tool Calls (B→C) | LLM Turns (B→C) | Fresh Tokens (B→C) | Total Tokens (B→C) | Wall Time (B→C) | Accuracy (B→C) |
|---|---:|---:|---:|---:|---:|---:|
| **Antigravity CLI (`agy`)** | 62→17 (**−72.6%**) | 31→16 (**−48.4%**) | 219,834→116,178 (**−47.2%**) | 1,031,561→480,255 (**−53.4%**) | 247.4s→156.0s (**−37.0%**) | 30/30→30/30 |
| **OpenAI Codex CLI (`codex-cli 0.166.0`)** | 10→11 (+10.0%) | —* | 49,698→52,599 (+5.8%) | 311,827→338,953 (+8.7%) | 100.4s→98.9s (−1.6%) | 30/30→30/30 |

\* Codex JSONL emits one `turn.completed` event per prompt rather than per internal tool round-trip. *Fresh tokens* = uncached input + output; *Total tokens* = uncached input + cached input + output.

**Honest takeaway:** `code-map` delivers large savings (**−47% fresh tokens, −53% total tokens, −73% tool calls, 1.59× faster**) on multi-turn file-reading agents like `agy` (note: `rg` was not on PATH in the `agy` host shell, adding 4 single-step `rg`→`git grep` fallbacks across the 5 baseline tasks; excluding those 4 calls, tool calls still fell `58→17`, `−71%`). On Codex CLI—which uses a bundled `rg` and chains 3–5 shell commands per call on a 565-file repo—both arms already finish in 1–3 calls, so `code-map` is roughly parity (`+5.8%` fresh tokens, `−1.6%` wall time) on exact-symbol lookups.

<details>
<summary>Per-task breakdown (Antigravity CLI &amp; OpenAI Codex CLI)</summary>

**Antigravity CLI (`agy`)** — one-time `code-map sync`: `1,078.7 ms`, `code-map` calls: `0` baseline / `17` enabled:

| Task | Tools (B→C) | Fresh tok (B→C) | Total tok (B→C) | Time s (B→C) | Acc (B→C) |
|---|---:|---:|---:|---:|---:|
| 1. `queueJob` scheduler flow | 11→2 | 45,061→35,997 | 130,467→87,299 | 47.4→26.5 | 6/6→6/6 |
| 2. `inferRuntimeType` (2.3K-line file) | 9→7 | 47,021→18,317 | 191,561→124,112 | 39.4→31.7 | 6/6→6/6 |
| 3. `patchProp` DOM dispatch & edge cases | 4→4 | 11,060→11,501 | 91,649→88,856 | 28.2→26.2 | 6/6→6/6 |
| 4. `ssrRenderAttrs` server-renderer flow | 15→2 | 57,241→13,325 | 309,785→89,592 | 66.8→36.9 | 6/6→6/6 |
| 5. `callWithAsyncErrorHandling` blast radius | 23→2 | 59,451→37,038 | 308,099→90,396 | 65.6→34.7 | 6/6→6/6 |
| **TOTAL** | **62→17 (−72.6%)** | **219,834→116,178 (−47.2%)** | **1,031,561→480,255 (−53.4%)** | **247.4→156.0 (−37.0%)** | **30/30→30/30** |

**OpenAI Codex CLI (`codex-cli 0.166.0`)** — one-time `code-map sync`: `1,141.7 ms`, `code-map` calls: `0` baseline / `11` enabled:

| Task | Tools (B→C) | Fresh tok (B→C) | Total tok (B→C) | Time s (B→C) | Acc (B→C) |
|---|---:|---:|---:|---:|---:|
| 1. `queueJob` scheduler flow | 2→2 | 8,369→9,747 | 59,241→62,424 | 17.2→16.7 | 6/6→6/6 |
| 2. `inferRuntimeType` (2.3K-line file) | 2→2 | 9,511→10,817 | 61,497→64,544 | 17.9→17.8 | 6/6→6/6 |
| 3. `patchProp` DOM dispatch & edge cases | 1→2 | 9,995→11,170 | 41,362→63,991 | 17.1→20.4 | 6/6→6/6 |
| 4. `ssrRenderAttrs` server-renderer flow | 3→3 | 11,181→10,638 | 86,791→84,805 | 24.2→23.0 | 6/6→6/6 |
| 5. `callWithAsyncErrorHandling` blast radius | 2→2 | 10,642→10,227 | 62,936→63,189 | 24.0→20.9 | 6/6→6/6 |
| **TOTAL** | **10→11 (+10.0%)** | **49,698→52,599 (+5.8%)** | **311,827→338,953 (+8.7%)** | **100.4→98.9 (−1.6%)** | **30/30→30/30** |

</details>

Reproduce locally (supports `codex`, `agy`, `claude`, or `both`):
```sh
git clone --depth 300 https://github.com/vuejs/core.git /tmp/vue-core
python3 bench/agent_bench.py /tmp/vue-core --agent both
```

### 2. Synthetic Token Savings & Ground-Truth Recall (Reproducible)

Measured across 3 real navigation tasks on this repository using `python3 bench/token_savings.py`, comparing baseline search (`rg` / `git grep` + full-file reads) against `code-map` (`map` + `trace` + `read`):

| Metric | Baseline (`grep` + full reads) | `code-map` | Result |
|---|---:|---:|---|
| **Total tokens (3 tasks)** | 61,808 | 4,800 | **92.2% fewer tokens** |
| **Ground-truth recall** | 15 / 15 (100%) | 14 / 15 (93.3%) | `MAX_FILES_PER_COMMIT` omitted under tight 800-token map budget |
| **Cold CLI `map` latency** | — | 7.2–26.9 ms | `7.2–7.4 ms` steady-state |
| **Cold CLI `trace` latency** | — | 6.6–15.2 ms | `6.6–8.2 ms` steady-state |

Reproduce locally:
```sh
cargo build --release
python3 bench/token_savings.py
```

### 3. Reproducible Public Repo Scalability (`vuejs/core`)

Measured with `python3 bench/scale_bench.py` using a temporary SQLite DB (prints aggregate counts only, no file paths or symbol names):

| Metric | `vuejs/core` @ `ea9e52c` |
|---|---|
| **Indexed files / LOC** | 565 files / 178,731 LOC (`typescript: 529`, `vue_html: 36`) |
| **Symbols / Edges** | 2,688 symbols / 70,966 edges (27,129 resolved — 38.2%) |
| **Import resolution** | **5,780 / 6,233 (92.7%)** (`86` unresolved local/alias) |
| **Call resolution** | **21,332 / 64,693 (33.0%)** |
| **Full initial index + `map`** | `1,194.5 ms` |
| **Cold CLI `map` (median of 5)** | **`15.0 ms`** (14.7–16.0 ms) |
| **Cold CLI `trace` (median of 5)** | **`15.9 ms`** (14.9–16.1 ms) |

Reproduce on any repository:
```sh
git clone --depth 1 https://github.com/vuejs/core.git /tmp/vue-core
python3 bench/scale_bench.py /tmp/vue-core --label "vuejs/core"
rm -rf /tmp/vue-core
```

### 4. Production App Scalability (Anonymized)

Measured on an anonymized production Nuxt 4 + Vue + TypeScript + SQLite repository (**1,342 files, 203K LOC, 6,069 symbols, 93,721 edges**):

| Metric | Result |
|---|---|
| **Full initial index + `map`** | `4.0 s` |
| **Cold CLI `map` (lazy sync + PageRank + budget pack)** | `26.0 ms` |
| **Cold CLI `trace` (lazy sync + callers/callees/co-changes)** | `22.2 ms` |
| **Local / `@/` / `~/` TS & Vue import resolution** | ~100% via `tsconfig.json` `references` (only 3 non-code `.css`/`.svg`/`.json` assets unresolved) |
| **80-file incremental sync (5 edited files)** | `7.1 ms` |

## Verification & Benchmark
```bash
cargo test --release
python3 bench/token_savings.py
python3 bench/scale_bench.py /path/to/repo
python3 bench/agent_bench.py /path/to/vue-core --agent both
```
