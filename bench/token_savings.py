#!/usr/bin/env python3
"""
Benchmark comparing classic repo search (rg or git grep fallback + reading full matching files)
against `code-map` (`map` + `trace` + `read`) on 3 real tasks in this repository.

Reports:
  - Baseline tokens vs code-map tokens (~4 chars/token)
  - Token savings (%)
  - Ground-truth recall (X/Y required files & symbols surfaced)
  - Real end-to-end release CLI latency (ms)
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "release" / "code-map"


def estimate_tokens(text: str) -> int:
    return (len(text) + 3) // 4


def run_cmd(args: list[str]) -> tuple[str, float]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        args,
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    ms = (time.perf_counter() - t0) * 1000.0
    return proc.stdout, ms


def search_tool_cmd(pattern: str) -> list[str]:
    if shutil.which("rg"):
        return ["rg", "-l", "--glob", "!target", "--glob", "!.code-map.db*", pattern, "src", "tests"]
    return ["git", "grep", "-l", pattern, "--", "src"]


def baseline_read(pattern: str) -> tuple[str, int]:
    """Simulates a classic agent: grep for matching files in src/, then read full files."""
    cmd = search_tool_cmd(pattern)
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
    files = sorted({line.strip() for line in proc.stdout.splitlines() if line.strip()})
    chunks = []
    for rel in files:
        p = ROOT / rel
        if p.is_file():
            chunks.append(f"=== {rel} ===\n" + p.read_text(encoding="utf-8", errors="ignore"))
    combined = "\n".join(chunks)
    return combined, len(files)


def recall_score(output: str, expected: list[str]) -> tuple[int, int, list[str]]:
    found = [item for item in expected if item in output]
    missing = [item for item in expected if item not in output]
    return len(found), len(expected), missing


TASKS = [
    {
        "name": "1. Git co-change (>20-file skip & rebase)",
        "grep": "co_changes",
        "map_args": ["map", "--focus", "co_changes", "--budget", "800"],
        "trace_args": ["trace", "--name", "sync_co_changes", "--depth", "1", "--budget", "600"],
        "read_args": ["read", "--file", "src/index/git.rs", "--symbol", "sync_co_changes", "--context", "2"],
        "ground_truth": [
            "src/index/git.rs",
            "src/db/schema.sql",
            "sync_co_changes",
            "is_ancestor",
            "MAX_FILES_PER_COMMIT",
        ],
    },
    {
        "name": "2. GrammarRegistry & sync pipeline",
        "grep": "GrammarRegistry",
        "map_args": ["map", "--focus", "GrammarRegistry", "--budget", "800"],
        "trace_args": ["trace", "--name", "sync_repo", "--depth", "1", "--budget", "600"],
        "read_args": ["read", "--file", "src/lang/mod.rs", "--symbol", "GrammarRegistry", "--context", "2"],
        "ground_truth": [
            "src/lang/mod.rs",
            "src/index/sync.rs",
            "GrammarRegistry",
            "sync_repo",
            "LanguageExtractor",
        ],
    },
    {
        "name": "3. trace_symbol ranking & token budget",
        "grep": "budget",
        "map_args": ["map", "--focus", "trace_symbol", "--budget", "800"],
        "trace_args": ["trace", "--name", "run_trace_symbol", "--depth", "1", "--budget", "600"],
        "read_args": ["read", "--file", "src/tools/budget.rs", "--symbol", "clamp_to_budget", "--context", "2"],
        "ground_truth": [
            "src/tools/trace_symbol.rs",
            "src/tools/budget.rs",
            "run_trace_symbol",
            "clamp_to_budget",
            "estimate_tokens",
        ],
    },
]


def main() -> int:
    if not BIN.exists():
        print(f"error: release binary not found at {BIN}. Run `cargo build --release` first.", file=sys.stderr)
        return 1

    # Warm index once so benchmark measures steady-state lazy sync + query latency.
    run_cmd([str(BIN), "sync"])
    search_label = "rg" if shutil.which("rg") else "git grep"

    print(f"Baseline: {search_label} + full-file read (src/) vs code-map (release CLI)\n")
    print(f"{'Task':<42} {'Base tok':>8} {'Map tok':>8} {'Saved':>7} {'Base rec':>9} {'Map rec':>8} {'Map ms':>7} {'Tr ms':>7}")
    print("-" * 105)

    total_base = 0
    total_cm = 0

    for task in TASKS:
        base_txt, base_files = baseline_read(task["grep"])
        base_tok = estimate_tokens(base_txt)
        b_hit, b_tot, _ = recall_score(base_txt, task["ground_truth"])

        map_out, map_ms = run_cmd([str(BIN), *task["map_args"]])
        tr_out, tr_ms = run_cmd([str(BIN), *task["trace_args"]])
        rd_out, rd_ms = run_cmd([str(BIN), *task["read_args"]])

        cm_txt = "\n".join([map_out, tr_out, rd_out])
        cm_tok = estimate_tokens(cm_txt)
        c_hit, c_tot, missing = recall_score(cm_txt, task["ground_truth"])

        saved_pct = (1.0 - cm_tok / max(base_tok, 1)) * 100.0
        total_base += base_tok
        total_cm += cm_tok

        print(
            f"{task['name']:<42} {base_tok:>8} {cm_tok:>8} {saved_pct:>6.1f}% "
            f"{b_hit:>4}/{b_tot:<4} {c_hit:>3}/{c_tot:<4} {map_ms:>6.1f} {tr_ms:>6.1f}"
        )
        if missing:
            print(f"  -> missing ground truth in code-map: {missing}")

    overall_saved = (1.0 - total_cm / max(total_base, 1)) * 100.0
    print("-" * 105)
    print(f"{'TOTAL':<42} {total_base:>8} {total_cm:>8} {overall_saved:>6.1f}%")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
