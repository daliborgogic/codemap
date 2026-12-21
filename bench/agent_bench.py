#!/usr/bin/env python3
"""
Real end-to-end multi-turn agent benchmark for `code-map`.

Compares isolated baseline agent runs (no `code-map` in PATH, no `.code-map.db`)
against `code-map`-enabled runs across 5 verified ground-truth navigation tasks
on `vuejs/core` (or any checkout matching the task suite).

Supported agents:
  - codex  (`codex exec --ephemeral --ignore-user-config --ignore-rules --json`)
  - agy    (`agy --no-server --output-format stream-json --disable-slash-commands`)
  - claude (`claude -p --output-format json`)
  - both   (`codex` + `agy`)

Usage:
  python3 bench/agent_bench.py /path/to/vue-core --agent both
  python3 bench/agent_bench.py /path/to/vue-core --agent codex --tasks-limit 1 --out /tmp/smoke.json
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable

SELF_ROOT = Path(__file__).resolve().parent.parent

READ_ONLY_SUFFIX = (
    "\n\nConstraints:\n"
    "- Read-only: Do not edit, create, or delete any files.\n"
    "- Answer concisely with exact file paths, line ranges, symbol names, and verified facts "
    "directly observed in this repository."
)

CODEMAP_INSTRUCTIONS = (
    "Code navigation instructions (`code-map` is installed and pre-indexed in this repo):\n"
    "- If the task already names a symbol (e.g. `queueJob`, `inferRuntimeType`), skip `code-map map` "
    "and call `code-map trace --name \"<symbol>\" --depth 1 --budget 1200` directly to get its exact "
    "file, line range, callers, callees, imports, and git co-changes.\n"
    "- Only run `code-map map --focus \"<term>\" --budget 1000` when the target symbol or file name "
    "is not yet known.\n"
    "- Use `code-map read --file <path> --symbol <name>` (or `--lines <start-end>` when a symbol "
    "exceeds 200 lines) for exact code slices instead of reading entire files.\n"
    "- Trust AST-resolved edges from `code-map trace` (file-linked lines without `[unresolved]`); "
    "do NOT run redundant `rg`/`git grep` checks just to re-verify resolved callers unless you "
    "explicitly need call-site line numbers.\n"
    "- Never run `code-map sync` manually (every command lazy-syncs automatically).\n\n"
)


def _has_all(text_low: str, items: list[str]) -> bool:
    return all(item.lower() in text_low for item in items)


def _count_present(text_low: str, items: list[str]) -> int:
    return sum(1 for item in items if item.lower() in text_low)


def _mentions_dot_and_caret(text: str) -> bool:
    low = text.lower()
    has_dot = bool(
        re.search(r"(`\.\s*`|\'\.\'|\bdot\b|prefix\s+\.|startsWith\('\.'\)|key\[0\]\s*===\s*'\.')", low)
        or "`.`" in text
        or "'.'" in text
        or '"."' in text
        or "`.prop`" in low
        or ".`" in text
        or re.search(r"(^|[\s(`'\"])\.(?=[\s)`'\",:;]|prop|prefix|$)", low)
    )
    has_caret = bool(
        "^" in text or re.search(r"\bcaret\b", low)
    )
    return has_dot and has_caret


def _check_queue_job(text: str) -> list[tuple[str, bool]]:
    low = text.lower()
    callers = [
        "apiWatch.ts",
        "componentPublicInstance.ts",
        "BaseTransition.ts",
        "hmr.ts",
        "renderer.ts",
    ]
    return [
        ("scheduler_file", "packages/runtime-core/src/scheduler.ts" in low),
        ("helper_findInsertionIndex", "findinsertionindex" in low),
        ("helper_queueFlush", "queueflush" in low),
        ("flag_QUEUED", "queued" in low),
        ("callers_4_of_5", _count_present(low, callers) >= 4),
        ("scheduler_spec", "scheduler.spec.ts" in low),
    ]


def _check_infer_runtime_type(text: str) -> list[tuple[str, bool]]:
    low = text.lower()
    return [
        ("resolveType_file", "packages/compiler-sfc/src/script/resolvetype.ts" in low),
        ("caller_defineProps", _has_all(low, ["defineprops.ts", "resolveruntimepropsfromtype"])),
        ("caller_defineModel", _has_all(low, ["definemodel.ts", "genmodelprops"])),
        ("fallback_UNKNOWN_TYPE", "unknown_type" in low),
        ("tsany_isKeyOf", _has_all(low, ["tsanykeyword", "string", "number", "symbol"])),
        ("resolveType_spec", "resolvetype.spec.ts" in low),
    ]


def _check_patch_prop(text: str) -> list[tuple[str, bool]]:
    low = text.lower()
    helpers = ["patchClass", "patchStyle", "patchEvent", "patchDOMProp", "patchAttr"]
    modules = ["class.ts", "style.ts", "events.ts", "props.ts", "attrs.ts"]
    edge_keys = ["spellcheck", "draggable", "translate", "autocorrect", "sandbox", "form", "list"]
    return [
        ("patchProp_file", "packages/runtime-dom/src/patchprop.ts" in low),
        ("helpers_5_of_5", _count_present(low, helpers) == 5),
        ("modules_5_of_5", _count_present(low, modules) == 5),
        ("predicates_both", _has_all(low, ["shouldsetasprop", "shouldsetaspropforvuece"])),
        ("prefixes_dot_caret", _mentions_dot_and_caret(text)),
        ("forced_attr_keys_3plus", _count_present(low, edge_keys) >= 3),
    ]


def _check_ssr_render_attrs(text: str) -> list[tuple[str, bool]]:
    low = text.lower()
    subhelpers = ["ssrRenderClass", "ssrRenderStyle", "ssrRenderDynamicAttr"]
    return [
        ("ssrRenderAttrs_file", "packages/server-renderer/src/helpers/ssrrenderattrs.ts" in low),
        ("caller_renderElementVNode", _has_all(low, ["render.ts", "renderelementvnode"])),
        ("skip_shouldIgnoreProp_isOn", _has_all(low, ["shouldignoreprop", "ison"])),
        ("helpers_3_of_3", _count_present(low, subhelpers) == 3),
        ("textarea_value_prefixes", _has_all(low, ["textarea", "value"]) and _mentions_dot_and_caret(text)),
        ("ssrRenderAttrs_spec", "ssrrenderattrs.spec.ts" in low),
    ]


def _check_call_with_async_error_handling(text: str) -> list[tuple[str, bool]]:
    low = text.lower()
    callers = [
        "apiCreateApp.ts",
        "apiLifecycle.ts",
        "apiWatch.ts",
        "componentEmits.ts",
        "componentOptions.ts",
        "directives.ts",
        "vnode.ts",
        "BaseTransition.ts",
        "instanceEventEmitter.ts",
    ]
    return [
        ("errorHandling_file", "packages/runtime-core/src/errorhandling.ts" in low),
        ("helper_callWithErrorHandling", "callwitherrorhandling" in low),
        ("helper_isPromise", "ispromise" in low),
        ("helper_handleError", "handleerror" in low),
        ("helper_isArray", "isarray" in low or "array" in low),
        ("callers_6_of_9", _count_present(low, callers) >= 6),
    ]


TASKS: list[dict[str, Any]] = [
    {
        "id": "queueJob",
        "title": "1. queueJob scheduler flow",
        "prompt": (
            "Investigate `queueJob` in this repository and report:\n"
            "(a) exact file path and line range of `queueJob`,\n"
            "(b) the internal helper called to compute insertion index, the helper called to trigger flush, "
            "and the flag set to mark a job queued,\n"
            "(c) at least 4 distinct non-test source files calling `queueJob`,\n"
            "(d) the primary unit test file for the scheduler."
        ),
        "checker": _check_queue_job,
    },
    {
        "id": "inferRuntimeType",
        "title": "2. inferRuntimeType (2.3K-line file)",
        "prompt": (
            "Investigate `inferRuntimeType` in this repository and report:\n"
            "(a) exact file path and line range of `inferRuntimeType`,\n"
            "(b) the 2 compiler-sfc macro source files (outside `resolveType.ts` and tests) that call "
            "`inferRuntimeType`, along with their calling function names,\n"
            "(c) the exact fallback return value constant when type inference fails or hits default, "
            "AND what the `TSAnyKeyword` case returns when `isKeyOf` is true,\n"
            "(d) the primary unit test file for `resolveType`."
        ),
        "checker": _check_infer_runtime_type,
    },
    {
        "id": "patchProp",
        "title": "3. patchProp DOM dispatch & edge cases",
        "prompt": (
            "Investigate `patchProp` in `packages/runtime-dom` and report:\n"
            "(a) exact file path and line range of `patchProp`,\n"
            "(b) all 5 specialized DOM module helper functions it dispatches to and their filenames under "
            "`packages/runtime-dom/src/modules/`,\n"
            "(c) the 2 single-character key prefixes that force a DOM property vs an attribute,\n"
            "(d) the 2 internal predicate helper names (`shouldSetAsProp`, `shouldSetAsPropForVueCE`) "
            "and at least 4 specific attribute keys that `shouldSetAsProp` forces to be set as attributes."
        ),
        "checker": _check_patch_prop,
    },
    {
        "id": "ssrRenderAttrs",
        "title": "4. ssrRenderAttrs server-renderer flow",
        "prompt": (
            "Investigate `ssrRenderAttrs` in this repository and report:\n"
            "(a) exact file path and line range of `ssrRenderAttrs`,\n"
            "(b) the non-test caller file and function name that invokes `ssrRenderAttrs`,\n"
            "(c) the internal helpers called by `ssrRenderAttrs` (including `shouldIgnoreProp`, `isOn`, "
            "`ssrRenderClass`, `ssrRenderStyle`, `ssrRenderDynamicAttr`),\n"
            "(d) which prop conditions are skipped/ignored (including `<textarea>` `value` and the `.` prefix) "
            "and how the `^` prefix is handled,\n"
            "(e) the primary unit test file for `ssrRenderAttrs`."
        ),
        "checker": _check_ssr_render_attrs,
    },
    {
        "id": "callWithAsyncErrorHandling",
        "title": "5. callWithAsyncErrorHandling blast radius",
        "prompt": (
            "Investigate `callWithAsyncErrorHandling` in this repository and report:\n"
            "(a) exact file path and line range of `callWithAsyncErrorHandling`,\n"
            "(b) the exact sync execution helper, promise detection helper, async rejection handler, "
            "and how arrays of functions are handled (`isArray` / recursion),\n"
            "(c) at least 6 distinct non-test source files under `packages/runtime-core/src/` that "
            "directly call `callWithAsyncErrorHandling`."
        ),
        "checker": _check_call_with_async_error_handling,
    },
]


def detect_bin(explicit: str | None) -> str:
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not p.is_file():
            raise SystemExit(f"error: specified binary not found: {p}")
        return str(p)
    local_release = SELF_ROOT / "target" / "release" / "code-map"
    if local_release.is_file():
        return str(local_release)
    found = shutil.which("code-map")
    if found:
        return found
    raise SystemExit("error: could not find `code-map` binary (run `cargo build --release` or pass --bin)")


def detect_commit_sha(repo: Path) -> str | None:
    proc = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "--short", "HEAD"],
        capture_output=True,
        text=True,
    )
    if proc.returncode == 0 and proc.stdout.strip():
        return proc.stdout.strip()
    return None


def remove_codemap_db(repo_dir: Path) -> None:
    for suffix in ("", "-wal", "-shm"):
        p = repo_dir / f".code-map.db{suffix}"
        if p.exists():
            p.unlink()


def copy_repo(src: Path, dst: Path) -> None:
    shutil.copytree(src, dst, symlinks=True)
    remove_codemap_db(dst)


def is_repo_clean(repo_dir: Path) -> tuple[bool, str]:
    proc = subprocess.run(
        ["git", "-C", str(repo_dir), "status", "--porcelain"],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        return False, proc.stderr.strip()
    out = proc.stdout.strip()
    return (out == ""), out


def command_uses_codemap(cmd: str) -> bool:
    if not cmd:
        return False
    return bool(re.search(r"(^|[\s;|&/'\"])code-map(\s|$)", cmd))


def build_prompt(task_prompt: str, with_codemap: bool) -> str:
    prefix = CODEMAP_INSTRUCTIONS if with_codemap else ""
    return f"{prefix}Task:\n{task_prompt}{READ_ONLY_SUFFIX}"


def run_codex(
    arm_dir: Path,
    prompt: str,
    with_codemap: bool,
    env: dict[str, str],
    model: str | None,
    timeout: int,
) -> dict[str, Any]:
    sandbox = "workspace-write" if with_codemap else "read-only"
    cmd = [
        "codex",
        "exec",
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        "-c",
        'approval_policy="never"',
        "-s",
        sandbox,
        "-C",
        str(arm_dir),
        "--json",
    ]
    if model:
        cmd.extend(["-m", model])
    cmd.append(prompt)

    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            cwd=arm_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        elapsed_s = time.perf_counter() - t0
    except subprocess.TimeoutExpired:
        return {
            "exit_code": -1,
            "timed_out": True,
            "elapsed_s": time.perf_counter() - t0,
            "error": f"timeout after {timeout}s",
            "response": "",
            "tool_calls": 0,
            "llm_turns": 0,
            "codemap_calls": 0,
            "commands": [],
            "uncached_input_tokens": 0,
            "cached_input_tokens": 0,
            "total_input_tokens": 0,
            "output_tokens": 0,
            "fresh_tokens": 0,
            "total_tokens": 0,
            "model": model or "",
        }

    tool_calls = 0
    llm_turns = 0
    codemap_calls = 0
    commands: list[str] = []
    last_message = ""
    total_input = 0
    cached_input = 0
    output_tokens = 0
    errors: list[str] = []

    for raw in proc.stdout.splitlines():
        line = raw.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue

        ev_type = ev.get("type")
        if ev_type == "item.completed":
            item = ev.get("item") or {}
            itype = item.get("type")
            if itype in ("command_execution", "mcp_tool_call", "file_change", "web_search"):
                tool_calls += 1
                if itype == "command_execution":
                    c = str(item.get("command") or "")
                    commands.append(c)
                    if command_uses_codemap(c):
                        codemap_calls += 1
            elif itype == "agent_message":
                last_message = str(item.get("text") or "")
        elif ev_type == "turn.completed":
            llm_turns += 1
            u = ev.get("usage") or {}
            # In Codex JSONL, `input_tokens` INCLUDES `cached_input_tokens`.
            total_input += int(u.get("input_tokens") or 0)
            cached_input += int(u.get("cached_input_tokens") or 0)
            output_tokens += int(u.get("output_tokens") or 0)
        elif ev_type in ("error", "turn.failed"):
            errors.append(json.dumps(ev)[:300])

    uncached_input = max(0, total_input - cached_input)
    err_msg = "; ".join(errors) if errors else (proc.stderr.strip()[:400] if proc.returncode != 0 else "")
    return {
        "exit_code": proc.returncode,
        "timed_out": False,
        "elapsed_s": elapsed_s,
        "error": err_msg,
        "response": last_message,
        "tool_calls": tool_calls,
        "llm_turns": llm_turns,
        "codemap_calls": codemap_calls,
        "commands": commands,
        "uncached_input_tokens": uncached_input,
        "cached_input_tokens": cached_input,
        "total_input_tokens": total_input,
        "output_tokens": output_tokens,
        "fresh_tokens": uncached_input + output_tokens,
        "total_tokens": total_input + output_tokens,
        "model": model or "",
    }


def run_agy(
    arm_dir: Path,
    prompt: str,
    with_codemap: bool,
    env: dict[str, str],
    model: str | None,
    timeout: int,
) -> dict[str, Any]:
    del with_codemap  # agy uses the same flags in both arms; PATH controls code-map visibility
    cmd = [
        "agy",
        "--no-server",
        "--output-format",
        "stream-json",
        "--disable-slash-commands",
        "--dangerously-skip-permissions",
    ]
    if model:
        cmd.extend(["--model", model])
    cmd.extend(["-p", prompt])

    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            cwd=arm_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        elapsed_s = time.perf_counter() - t0
    except subprocess.TimeoutExpired:
        return {
            "exit_code": -1,
            "timed_out": True,
            "elapsed_s": time.perf_counter() - t0,
            "error": f"timeout after {timeout}s",
            "response": "",
            "tool_calls": 0,
            "llm_turns": 0,
            "codemap_calls": 0,
            "commands": [],
            "uncached_input_tokens": 0,
            "cached_input_tokens": 0,
            "total_input_tokens": 0,
            "output_tokens": 0,
            "fresh_tokens": 0,
            "total_tokens": 0,
            "model": model or "",
        }

    detected_model = model or ""
    tool_calls = 0
    llm_turns = 0
    codemap_calls = 0
    commands: list[str] = []
    response = ""
    duration_s = elapsed_s
    uncached_input = 0
    cached_input = 0
    output_tokens = 0
    result_status = ""

    for raw in proc.stdout.splitlines():
        line = raw.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue

        ev_name = ev.get("event")
        if ev_name == "init":
            init_obj = ev.get("init") or {}
            detected_model = str(init_obj.get("model") or detected_model)
        elif ev_name == "step_update":
            su = ev.get("step_update") or {}
            if su.get("state") == "DONE":
                stype = su.get("step_type")
                if stype == "agent_response":
                    llm_turns += 1
                elif stype == "tool":
                    tool_calls += 1
                    tinfo = su.get("tool_info") or {}
                    tname = str(tinfo.get("name") or "")
                    params = tinfo.get("parameters") or {}
                    cmdline = str(params.get("CommandLine") or "")
                    if cmdline:
                        commands.append(cmdline)
                        if command_uses_codemap(cmdline):
                            codemap_calls += 1
                    else:
                        commands.append(f"<{tname}>")
        elif ev_name == "result":
            res = ev.get("result") or {}
            result_status = str(res.get("status") or "")
            response = str(res.get("response") or "")
            if res.get("duration_seconds") is not None:
                duration_s = float(res["duration_seconds"])
            u = res.get("usage") or {}
            # In agy stream-json, `input_tokens` is uncached and `cache_read_tokens` is separate.
            uncached_input = int(u.get("input_tokens") or 0)
            cached_input = int(u.get("cache_read_tokens") or 0)
            output_tokens = int(u.get("output_tokens") or 0)

    total_input = uncached_input + cached_input
    err_msg = ""
    if proc.returncode != 0:
        err_msg = proc.stderr.strip()[:400]
    elif result_status and result_status != "SUCCESS":
        err_msg = f"result status: {result_status}"

    return {
        "exit_code": proc.returncode,
        "timed_out": False,
        "elapsed_s": duration_s,
        "error": err_msg,
        "response": response,
        "tool_calls": tool_calls,
        "llm_turns": llm_turns,
        "codemap_calls": codemap_calls,
        "commands": commands,
        "uncached_input_tokens": uncached_input,
        "cached_input_tokens": cached_input,
        "total_input_tokens": total_input,
        "output_tokens": output_tokens,
        "fresh_tokens": uncached_input + output_tokens,
        "total_tokens": total_input + output_tokens,
        "model": detected_model,
    }


def run_claude(
    arm_dir: Path,
    prompt: str,
    with_codemap: bool,
    env: dict[str, str],
    model: str | None,
    timeout: int,
) -> dict[str, Any]:
    del with_codemap
    cmd = ["claude", "-p", "--output-format", "json"]
    if model:
        cmd.extend(["--model", model])
    cmd.append(prompt)

    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            cwd=arm_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        elapsed_s = time.perf_counter() - t0
    except subprocess.TimeoutExpired:
        return {
            "exit_code": -1,
            "timed_out": True,
            "elapsed_s": time.perf_counter() - t0,
            "error": f"timeout after {timeout}s",
            "response": "",
            "tool_calls": 0,
            "llm_turns": 0,
            "codemap_calls": 0,
            "commands": [],
            "uncached_input_tokens": 0,
            "cached_input_tokens": 0,
            "total_input_tokens": 0,
            "output_tokens": 0,
            "fresh_tokens": 0,
            "total_tokens": 0,
            "model": model or "",
        }

    obj: dict[str, Any] = {}
    try:
        obj = json.loads(proc.stdout)
    except json.JSONDecodeError:
        pass

    u = obj.get("usage") or {}
    in_tok = int(u.get("input_tokens") or 0)
    cache_read = int(u.get("cache_read_input_tokens") or 0)
    cache_create = int(u.get("cache_creation_input_tokens") or 0)
    out_tok = int(u.get("output_tokens") or 0)
    uncached = in_tok + cache_create
    total_in = uncached + cache_read
    dur = float(obj["duration_ms"]) / 1000.0 if obj.get("duration_ms") is not None else elapsed_s
    return {
        "exit_code": proc.returncode,
        "timed_out": False,
        "elapsed_s": dur,
        "error": proc.stderr.strip()[:400] if proc.returncode != 0 else "",
        "response": str(obj.get("result") or ""),
        "tool_calls": int(obj.get("num_turns") or 0),
        "llm_turns": int(obj.get("num_turns") or 0),
        "codemap_calls": -1,  # not exposed in claude -p --output-format json
        "commands": [],
        "uncached_input_tokens": uncached,
        "cached_input_tokens": cache_read,
        "total_input_tokens": total_in,
        "output_tokens": out_tok,
        "fresh_tokens": uncached + out_tok,
        "total_tokens": total_in + out_tok,
        "model": model or "",
    }


RUNNERS: dict[str, Callable[..., dict[str, Any]]] = {
    "codex": run_codex,
    "agy": run_agy,
    "claude": run_claude,
}


def grade_task(task: dict[str, Any], response: str) -> dict[str, Any]:
    results = task["checker"](response)
    passed = sum(1 for _, ok in results if ok)
    total = len(results)
    checks = {name: ok for name, ok in results}
    failed = [name for name, ok in results if not ok]
    return {"passed": passed, "total": total, "checks": checks, "failed": failed}


def pct_delta(base: float, new: float) -> str:
    if base <= 0:
        return "n/a"
    d = ((new - base) / base) * 100.0
    sign = "+" if d > 0 else ""
    return f"{sign}{d:.1f}%"


def strip_bin_from_path(path_value: str, bin_path: str) -> str:
    target = Path(bin_path).resolve()
    kept: list[str] = []
    for entry in path_value.split(os.pathsep):
        if not entry:
            continue
        candidate = Path(entry) / target.name
        try:
            if candidate.exists() and candidate.resolve() == target:
                continue
        except OSError:
            pass
        kept.append(entry)
    return os.pathsep.join(kept)


def summarize_agent(agent_result: dict[str, Any]) -> dict[str, Any]:
    tasks = agent_result["tasks"]
    b_calls = sum(t["baseline"]["tool_calls"] for t in tasks)
    c_calls = sum(t["with_codemap"]["tool_calls"] for t in tasks)
    b_turns = sum(t["baseline"]["llm_turns"] for t in tasks)
    c_turns = sum(t["with_codemap"]["llm_turns"] for t in tasks)
    b_fresh = sum(t["baseline"]["fresh_tokens"] for t in tasks)
    c_fresh = sum(t["with_codemap"]["fresh_tokens"] for t in tasks)
    b_total = sum(t["baseline"]["total_tokens"] for t in tasks)
    c_total = sum(t["with_codemap"]["total_tokens"] for t in tasks)
    b_time = sum(t["baseline"]["elapsed_s"] for t in tasks)
    c_time = sum(t["with_codemap"]["elapsed_s"] for t in tasks)
    b_pass = sum(t["baseline"]["grade"]["passed"] for t in tasks)
    c_pass = sum(t["with_codemap"]["grade"]["passed"] for t in tasks)
    b_gt = sum(t["baseline"]["grade"]["total"] for t in tasks)
    c_gt = sum(t["with_codemap"]["grade"]["total"] for t in tasks)
    b_cm = sum(max(0, t["baseline"]["codemap_calls"]) for t in tasks)
    c_cm = sum(max(0, t["with_codemap"]["codemap_calls"]) for t in tasks)
    all_clean = all(t["baseline"]["repo_clean"] and t["with_codemap"]["repo_clean"] for t in tasks)
    all_ok = all(t["baseline"]["exit_code"] == 0 and t["with_codemap"]["exit_code"] == 0 for t in tasks)
    return {
        "tasks_completed": len(tasks),
        "baseline": {
            "tool_calls": b_calls,
            "llm_turns": b_turns,
            "fresh_tokens": b_fresh,
            "total_tokens": b_total,
            "elapsed_s": b_time,
            "accuracy_passed": b_pass,
            "accuracy_total": b_gt,
            "codemap_calls": b_cm,
        },
        "with_codemap": {
            "tool_calls": c_calls,
            "llm_turns": c_turns,
            "fresh_tokens": c_fresh,
            "total_tokens": c_total,
            "elapsed_s": c_time,
            "accuracy_passed": c_pass,
            "accuracy_total": c_gt,
            "codemap_calls": c_cm,
        },
        "deltas": {
            "tool_calls": pct_delta(b_calls, c_calls),
            "llm_turns": pct_delta(b_turns, c_turns),
            "fresh_tokens": pct_delta(b_fresh, c_fresh),
            "total_tokens": pct_delta(b_total, c_total),
            "elapsed_s": pct_delta(b_time, c_time),
        },
        "all_repos_clean": all_clean,
        "all_exits_ok": all_ok,
    }


def save_report(out_path: Path | None, report: dict[str, Any]) -> None:
    if not out_path:
        return
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, indent=2), encoding="utf-8")


def print_agent_markdown(agent: str, agent_result: dict[str, Any], label: str, sha: str | None) -> None:
    s = agent_result["summary"]
    b = s["baseline"]
    c = s["with_codemap"]
    d = s["deltas"]
    header = f"{label} @ `{sha}`" if sha else label
    print(f"\n### End-to-End Agent Benchmark: `{agent}` ({header})\n")
    print(f"> One-time `code-map sync` before task loop: `{agent_result['index_warm_ms']:.1f} ms` | "
          f"All repos clean: `{s['all_repos_clean']}` | All exit 0: `{s['all_exits_ok']}`\n")
    print(
        "| Task | Tools (B→C) | Fresh tok (B→C) | Total tok (B→C) | Time s (B→C) | "
        "Acc (B→C) | `code-map` (B/C) |"
    )
    print("|---|---:|---:|---:|---:|---:|---:|")
    for t in agent_result["tasks"]:
        tb = t["baseline"]
        tc = t["with_codemap"]
        gb = tb["grade"]
        gc = tc["grade"]
        print(
            f"| {t['title']} | {tb['tool_calls']}→{tc['tool_calls']} | "
            f"{tb['fresh_tokens']:,}→{tc['fresh_tokens']:,} | "
            f"{tb['total_tokens']:,}→{tc['total_tokens']:,} | "
            f"{tb['elapsed_s']:.1f}→{tc['elapsed_s']:.1f} | "
            f"{gb['passed']}/{gb['total']}→{gc['passed']}/{gc['total']} | "
            f"{tb['codemap_calls']}/{tc['codemap_calls']} |"
        )
    print(
        f"| **TOTAL** | **{b['tool_calls']}→{c['tool_calls']} ({d['tool_calls']})** | "
        f"**{b['fresh_tokens']:,}→{c['fresh_tokens']:,} ({d['fresh_tokens']})** | "
        f"**{b['total_tokens']:,}→{c['total_tokens']:,} ({d['total_tokens']})** | "
        f"**{b['elapsed_s']:.1f}→{c['elapsed_s']:.1f} ({d['elapsed_s']})** | "
        f"**{b['accuracy_passed']}/{b['accuracy_total']}→{c['accuracy_passed']}/{c['accuracy_total']}** | "
        f"**{b['codemap_calls']}/{c['codemap_calls']}** |"
    )


def run_suite_for_agent(
    agent: str,
    repo: Path,
    bin_path: str,
    tasks: list[dict[str, Any]],
    model: str | None,
    timeout: int,
    report: dict[str, Any],
    out_path: Path | None,
) -> dict[str, Any]:
    runner = RUNNERS[agent]
    agent_result: dict[str, Any] = {
        "agent": agent,
        "index_warm_ms": 0.0,
        "tasks": [],
        "summary": {},
    }
    report["agents"][agent] = agent_result

    with tempfile.TemporaryDirectory(prefix=f"code-map-agent-bench-{agent}-") as tmp:
        tmp_path = Path(tmp)
        baseline_dir = tmp_path / "baseline"
        codemap_dir = tmp_path / "with_codemap"
        copy_repo(repo, baseline_dir)
        copy_repo(repo, codemap_dir)

        # Warm code-map index ONCE on the codemap arm only.
        t0 = time.perf_counter()
        sync_proc = subprocess.run(
            [bin_path, "--root", str(codemap_dir), "sync"],
            capture_output=True,
            text=True,
            check=True,
        )
        del sync_proc
        agent_result["index_warm_ms"] = (time.perf_counter() - t0) * 1000.0
        save_report(out_path, report)

        base_env = os.environ.copy()
        base_env["PATH"] = strip_bin_from_path(base_env.get("PATH", ""), bin_path)

        cm_env = os.environ.copy()
        cm_bin_dir = str(Path(bin_path).resolve().parent)
        cm_env["PATH"] = cm_bin_dir + os.pathsep + cm_env.get("PATH", "")

        for task in tasks:
            print(f"[{agent}] running {task['title']} (baseline)...", file=sys.stderr, flush=True)
            b_prompt = build_prompt(task["prompt"], with_codemap=False)
            b_res = runner(baseline_dir, b_prompt, False, base_env, model, timeout)
            b_clean, b_dirty = is_repo_clean(baseline_dir)
            b_res["repo_clean"] = b_clean
            b_res["dirty_output"] = b_dirty
            b_res["grade"] = grade_task(task, b_res["response"])
            print(
                f"[{agent}]   baseline: exit={b_res['exit_code']} tools={b_res['tool_calls']} "
                f"fresh={b_res['fresh_tokens']:,} total={b_res['total_tokens']:,} "
                f"time={b_res['elapsed_s']:.1f}s acc={b_res['grade']['passed']}/{b_res['grade']['total']} "
                f"clean={b_clean} cm={b_res['codemap_calls']}",
                file=sys.stderr,
                flush=True,
            )

            print(f"[{agent}] running {task['title']} (with code-map)...", file=sys.stderr, flush=True)
            c_prompt = build_prompt(task["prompt"], with_codemap=True)
            c_res = runner(codemap_dir, c_prompt, True, cm_env, model, timeout)
            c_clean, c_dirty = is_repo_clean(codemap_dir)
            c_res["repo_clean"] = c_clean
            c_res["dirty_output"] = c_dirty
            c_res["grade"] = grade_task(task, c_res["response"])
            print(
                f"[{agent}]   codemap:  exit={c_res['exit_code']} tools={c_res['tool_calls']} "
                f"fresh={c_res['fresh_tokens']:,} total={c_res['total_tokens']:,} "
                f"time={c_res['elapsed_s']:.1f}s acc={c_res['grade']['passed']}/{c_res['grade']['total']} "
                f"clean={c_clean} cm={c_res['codemap_calls']}",
                file=sys.stderr,
                flush=True,
            )

            agent_result["tasks"].append(
                {
                    "id": task["id"],
                    "title": task["title"],
                    "baseline": b_res,
                    "with_codemap": c_res,
                }
            )
            agent_result["summary"] = summarize_agent(agent_result)
            save_report(out_path, report)

    return agent_result


def main() -> int:
    parser = argparse.ArgumentParser(description="Real end-to-end multi-turn agent benchmark for code-map")
    parser.add_argument("repo", type=Path, help="Path to target repository (e.g. vuejs/core)")
    parser.add_argument(
        "--agent",
        choices=("codex", "agy", "claude", "both"),
        default="both",
        help="Agent CLI to benchmark (`both` runs codex and agy)",
    )
    parser.add_argument("--bin", dest="bin_path", default=None, help="Path to code-map release binary")
    parser.add_argument("--tasks-limit", type=int, default=len(TASKS), help="Limit number of tasks (default: all 5)")
    parser.add_argument("--codex-model", default=None, help="Optional model override for codex")
    parser.add_argument("--agy-model", default=None, help="Optional model override for agy")
    parser.add_argument("--claude-model", default=None, help="Optional model override for claude")
    parser.add_argument("--timeout", type=int, default=240, help="Per-task timeout in seconds (default: 240)")
    parser.add_argument("--out", type=Path, default=None, help="Optional path to save incremental JSON telemetry")
    parser.add_argument("--label", default="vuejs/core", help="Display label for the repository")
    args = parser.parse_args()

    repo = args.repo.expanduser().resolve()
    if not repo.is_dir():
        print(f"error: repository directory not found: {repo}", file=sys.stderr)
        return 1

    bin_path = detect_bin(args.bin_path)
    sha = detect_commit_sha(repo)
    selected_tasks = TASKS[: max(1, min(args.tasks_limit, len(TASKS)))]
    agents = ["codex", "agy"] if args.agent == "both" else [args.agent]
    models = {
        "codex": args.codex_model,
        "agy": args.agy_model,
        "claude": args.claude_model,
    }

    report: dict[str, Any] = {
        "label": args.label,
        "commit": sha,
        "bin": bin_path,
        "tasks_count": len(selected_tasks),
        "agents": {},
    }

    for agent in agents:
        if shutil.which(agent) is None:
            print(f"error: agent CLI `{agent}` not found in PATH", file=sys.stderr)
            return 1
        agent_result = run_suite_for_agent(
            agent=agent,
            repo=repo,
            bin_path=bin_path,
            tasks=selected_tasks,
            model=models.get(agent),
            timeout=args.timeout,
            report=report,
            out_path=args.out,
        )
        print_agent_markdown(agent, agent_result, args.label, sha)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
