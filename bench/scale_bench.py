#!/usr/bin/env python3
"""
Generic, privacy-safe scalability benchmark for `code-map`.

Runs `code-map` against any local repository using a temporary SQLite database
(never creates `.code-map.db*` inside the target repo) and prints an anonymized
Markdown summary table with NO file paths and NO symbol names.

Usage:
  python3 bench/scale_bench.py /path/to/repo [--bin ./target/release/code-map] [--runs 5] [--label name]
"""

from __future__ import annotations

import argparse
import platform
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SELF_ROOT = Path(__file__).resolve().parent.parent


def detect_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    local_release = SELF_ROOT / "target" / "release" / "code-map"
    if local_release.is_file():
        return str(local_release)
    found = shutil.which("code-map")
    if found:
        return found
    raise SystemExit("error: could not find code-map binary (build with `cargo build --release` or pass --bin)")


def detect_cpu() -> str:
    if platform.system() == "Darwin":
        proc = subprocess.run(
            ["sysctl", "-n", "machdep.cpu.brand_string"],
            capture_output=True,
            text=True,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    return platform.processor() or platform.machine()


def detect_commit_sha(repo: Path) -> str | None:
    proc = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "--short", "HEAD"],
        capture_output=True,
        text=True,
    )
    if proc.returncode == 0 and proc.stdout.strip():
        return proc.stdout.strip()
    return None


def run_timed(cmd: list[str]) -> float:
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(f"command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stderr.strip()}")
    return ms


def fmt_pct(resolved: int, total: int) -> str:
    if total == 0:
        return "0.0%"
    return f"{(resolved / total) * 100.0:.1f}%"


def main() -> int:
    parser = argparse.ArgumentParser(description="Anonymized scalability benchmark for code-map")
    parser.add_argument("repo", type=Path, help="Path to target repository")
    parser.add_argument("--bin", dest="bin_path", default=None, help="Path to code-map binary")
    parser.add_argument("--runs", type=int, default=5, help="Cold CLI timing iterations for median (default: 5)")
    parser.add_argument("--budget", type=int, default=1500, help="Token budget for map command (default: 1500)")
    parser.add_argument("--label", default=None, help="Optional display label for the repository")
    args = parser.parse_args()

    repo = args.repo.expanduser().resolve()
    if not repo.is_dir():
        print(f"error: repository directory not found: {repo}", file=sys.stderr)
        return 1

    bin_path = detect_bin(args.bin_path)
    runs = max(1, args.runs)
    label = args.label or "target-repo"
    sha = detect_commit_sha(repo)
    cpu = detect_cpu()

    with tempfile.TemporaryDirectory(prefix="code-map-bench-") as tmp_dir:
        db_path = Path(tmp_dir) / "bench.code-map.db"
        base_args = [bin_path, "--root", str(repo), "--db", str(db_path)]

        # 1. Full initial index + map
        full_ms = run_timed([*base_args, "map", "--budget", str(args.budget)])

        # 2. Cold CLI map latency (median over N runs)
        map_times = [run_timed([*base_args, "map", "--budget", str(args.budget)]) for _ in range(runs)]
        map_median = statistics.median(map_times)
        map_min = min(map_times)
        map_max = max(map_times)

        # 3. Aggregate counts + select a high-signal exported symbol WITHOUT printing its name
        conn = sqlite3.connect(str(db_path))
        try:
            total_files, total_lines = conn.execute(
                "SELECT COUNT(*), COALESCE(SUM(line_count), 0) FROM files"
            ).fetchone()
            lang_rows = conn.execute(
                "SELECT language, COUNT(*), COALESCE(SUM(line_count), 0) "
                "FROM files GROUP BY language ORDER BY COUNT(*) DESC, language ASC"
            ).fetchall()
            total_symbols = conn.execute("SELECT COUNT(*) FROM symbols").fetchone()[0]
            edge_rows = conn.execute(
                "SELECT kind, COUNT(*), COALESCE(SUM(target_file_id IS NOT NULL), 0) "
                "FROM edges GROUP BY kind ORDER BY kind ASC"
            ).fetchall()
            total_edges = sum(r[1] for r in edge_rows)
            resolved_edges = sum(r[2] for r in edge_rows)
            unresolved_local_imports = conn.execute(
                "SELECT COUNT(*) FROM edges "
                "WHERE kind = 'imports' AND target_file_id IS NULL AND ("
                "  target_module LIKE './%' OR target_module LIKE '../%' OR "
                "  target_module LIKE '@/%' OR target_module LIKE '~/%'"
                ")"
            ).fetchone()[0]

            row = conn.execute(
                "SELECT s.name FROM symbols s "
                "WHERE s.is_exported = 1 AND s.kind IN ('function', 'class', 'struct', 'interface', 'trait') "
                "ORDER BY (SELECT COUNT(*) FROM edges e WHERE e.target_file_id = s.file_id AND LOWER(e.target_name) = LOWER(s.name)) DESC, "
                "s.id ASC LIMIT 1"
            ).fetchone()
            if row is None:
                row = conn.execute("SELECT name FROM symbols ORDER BY id ASC LIMIT 1").fetchone()
            trace_sym = row[0] if row else None
        finally:
            conn.close()

        # 4. Cold CLI trace latency (median over N runs)
        trace_str = "n/a"
        if trace_sym:
            trace_times = [
                run_timed([*base_args, "trace", "--name", trace_sym, "--depth", "1", "--budget", "1200"])
                for _ in range(runs)
            ]
            t_med = statistics.median(trace_times)
            t_min = min(trace_times)
            t_max = max(trace_times)
            trace_str = f"`{t_med:.1f} ms` ({t_min:.1f}–{t_max:.1f} ms)"

    header_label = f"{label} @ `{sha}`" if sha else label
    lang_summary = ", ".join(f"{lang}: {cnt:,} ({lines:,}L)" for lang, cnt, lines in lang_rows)
    edge_map = {kind: (tot, res) for kind, tot, res in edge_rows}

    print(f"### Scalability Benchmark: {header_label}\n")
    print(f"> Environment: {platform.system()} ({cpu}), `code-map` (`--release`), median of {runs} cold CLI runs.\n")
    print("| Metric | Result |")
    print("|---|---|")
    print(f"| **Indexed files / LOC** | {total_files:,} files / {total_lines:,} LOC |")
    if lang_summary:
        print(f"| **Languages** | {lang_summary} |")
    print(f"| **Symbols extracted** | {total_symbols:,} |")
    print(f"| **Edges (resolved / total)** | {resolved_edges:,} / {total_edges:,} ({fmt_pct(resolved_edges, total_edges)}) |")
    for kind in ("imports", "calls", "references", "implements", "extends"):
        if kind in edge_map:
            tot, res = edge_map[kind]
            print(f"| **Edge kind: `{kind}`** | {res:,} / {tot:,} ({fmt_pct(res, tot)}) |")
    print(f"| **Unresolved local/alias imports** | {unresolved_local_imports:,} |")
    print(f"| **Full initial index + `map`** | `{full_ms:.1f} ms` |")
    print(f"| **Cold CLI `map` (budget {args.budget})** | `{map_median:.1f} ms` ({map_min:.1f}–{map_max:.1f} ms) |")
    print(f"| **Cold CLI `trace` (depth 1)** | {trace_str} |")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
