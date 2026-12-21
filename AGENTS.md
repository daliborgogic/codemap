# AGENTS.md

Rules for AI coding agents working in repositories indexed by `code-map`.

## Primary Workflow: `code-map` First

Every `code-map` command lazily synchronizes `.code-map.db` before querying. **Never run `code-map sync` manually.**

1. **Orient first:**
   ```bash
   code-map map --focus "<term_or_path>" --budget 1500
   ```
   Use before opening files to locate modules, exported symbols, `.vue` script interfaces, and `.sql` tables/indexes/triggers.

2. **Trace blast radius before editing:**
   ```bash
   code-map trace --name "<symbol>" --depth 1 --budget 1200
   ```
   Use `--depth 2` only for cross-cutting refactors. Check:
   - `callers` / `imported_by` (contracts that must not break)
   - `callees` / `imports`
   - `co_changes` (historically coupled files and tests)
   - **Confidence rule:** `code-map` uses AST-level resolution. Treat resolved (file-linked) edges as verified; treat `[unresolved]` calls as hypotheses and confirm via `code-map read` before relying on them.

3. **Read only the slice you need:**
   ```bash
   code-map read --file <path> --symbol <name> --with-imports
   code-map read --file <path> --lines <start-end> --context 3
   ```
   If a symbol spans more than 200 lines, `code-map read` returns its outline/sub-symbols without prompting. Read only the relevant child symbol or line sub-range — do **not** blindly pass `--force`.

### Allowed Fallbacks
- Direct full-file reads are allowed only for short files (`< 120` lines) or non-indexed configs/docs (`Cargo.toml`, `package.json`, `tsconfig.json`, `wrangler.toml`, `*.md`).
- Use `rg` or `git grep` strictly for exact string literals, error messages, env var names, or config keys not indexed as AST symbols — then inspect surrounding code via `code-map read`.
- If `code-map` fails or is unavailable, note it once and fall back to standard read-only search without retry loops.

## Executor Mode (With Scout Context Pack)

When a **Context Pack** is provided, treat it as your verified starting state and move straight to implementation.

### Operating Rules
1. **Do not re-explore:** Never re-run broad `code-map map` searches or re-read symbols already included in `Target Slices`. Ignore everything under `Discarded Paths` unless a compiler error or failing test directly points back to it.
2. **Clear `Open Risks & Unknowns` first:** Before editing, verify every unresolved item or low-confidence call edge listed in Section 5 using targeted `code-map read` or `code-map trace` calls.
3. **Surgical `code-map` checks only:** Call `code-map` only when an edit exposes an unmapped caller, type definition, or adjacent line range (`code-map trace --name <symbol> --depth 1` or `code-map read --file <path> --symbol <name>`). Never run `code-map sync` manually and avoid reading full files over 120 lines.
4. **Respect contracts & coupling:** Keep every signature, type, and DB schema in `Contracts, Types & Callers` compatible unless the task explicitly modifies it. Before wrapping up, inspect files listed under `Hidden Coupling & Verification` (git `co_changes`) and run the relevant tests.
5. **Stop-loss on incomplete packs:** If you need more than 3 supplemental `code-map` lookups because the Context Pack missed an entire subsystem, pause and flag the gap rather than burning Executor context on broad discovery.
