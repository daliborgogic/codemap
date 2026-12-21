use crate::db::open_db;
use crate::lang::GrammarRegistry;
use crate::tools::map_repo::{run_map_repo, MapRepoOptions, DEFAULT_MAP_BUDGET};
use crate::tools::read_slice::{
    run_read_slice, ReadSliceOptions, DEFAULT_CONTEXT_LINES, DEFAULT_MAX_SLICE_LINES,
};
use crate::tools::trace_symbol::{run_trace_symbol, TraceSymbolOptions, DEFAULT_TRACE_BUDGET};
use anyhow::{bail, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::Path;

const PROTOCOL_VERSION: &str = "2024-11-05";

/// Runs a thin newline-delimited JSON-RPC 2.0 MCP server over stdio.
/// Strictly writes only valid JSON-RPC frames to stdout; any diagnostics go to stderr.
pub fn run_stdio_server(root: &Path, db_path: &Path) -> Result<()> {
    let mut conn = open_db(db_path)?;
    let registry = GrammarRegistry::new();

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_frame(&mut out, &err)?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications (no `id`) receive no response.
        let Some(req_id) = id else {
            continue;
        };

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "code-map",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": tool_definitions()
                }
            }),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match dispatch_tool(&mut conn, root, &registry, name, &args) {
                    Ok(text) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("error: {e}") }],
                            "isError": true
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        write_frame(&mut out, &response)?;
    }

    Ok(())
}

fn write_frame(out: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn dispatch_tool(
    conn: &mut Connection,
    root: &Path,
    registry: &GrammarRegistry,
    name: &str,
    args: &Value,
) -> Result<String> {
    let as_json = args
        .get("format")
        .and_then(|v| v.as_str())
        .is_some_and(|f| f.eq_ignore_ascii_case("json"));

    match name {
        "map_repo" => {
            let focus = parse_focus(args.get("focus"));
            let budget = args
                .get("budget")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(DEFAULT_MAP_BUDGET);
            let res = run_map_repo(conn, root, registry, &MapRepoOptions { focus, budget })?;
            if as_json {
                Ok(serde_json::to_string_pretty(&res)?)
            } else {
                Ok(res.render_text())
            }
        }
        "trace_symbol" => {
            let sym_name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing required parameter 'name'"))?
                .to_string();
            let depth = args
                .get("depth")
                .and_then(|v| v.as_u64())
                .map(|v| v as u8)
                .unwrap_or(1);
            let budget = args
                .get("budget")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(DEFAULT_TRACE_BUDGET);
            let res = run_trace_symbol(
                conn,
                root,
                registry,
                &TraceSymbolOptions {
                    name: sym_name,
                    depth,
                    budget,
                },
            )?;
            if as_json {
                Ok(serde_json::to_string_pretty(&res)?)
            } else {
                Ok(res.render_text())
            }
        }
        "read_slice" => {
            let file = args
                .get("file")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing required parameter 'file'"))?
                .to_string();
            let symbol = args
                .get("symbol")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let lines = parse_lines_arg(args.get("lines"))?;
            let context = args
                .get("context")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(DEFAULT_CONTEXT_LINES);
            let with_imports = args
                .get("with_imports")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let force = args
                .get("force")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let max_lines = args
                .get("max_lines")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(DEFAULT_MAX_SLICE_LINES);
            let res = run_read_slice(
                conn,
                root,
                registry,
                &ReadSliceOptions {
                    file,
                    symbol,
                    lines,
                    context,
                    with_imports,
                    force,
                    max_lines,
                },
            )?;
            if as_json {
                Ok(serde_json::to_string_pretty(&res)?)
            } else {
                Ok(res.render_text())
            }
        }
        other => bail!("unknown tool '{other}'"),
    }
}

fn parse_focus(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_lines_arg(val: Option<&Value>) -> Result<Option<(usize, usize)>> {
    let Some(raw) = val.and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 2 {
        bail!("invalid lines format '{raw}' (expected 'START-END')");
    }
    let s: usize = parts[0].trim().parse()?;
    let e: usize = parts[1].trim().parse()?;
    Ok(Some((s, e)))
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "map_repo",
            "description": "Lazily syncs the SQLite index and returns a strictly token-budgeted skeleton map of files and symbol signatures (no bodies).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "focus": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ],
                        "description": "Optional path(s) or search term(s) to focus ranking on."
                    },
                    "budget": {
                        "type": "integer",
                        "default": DEFAULT_MAP_BUDGET,
                        "description": "Maximum token budget (~4 chars/token)."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["text", "json"],
                        "default": "text"
                    }
                }
            }
        },
        {
            "name": "trace_symbol",
            "description": "Lazily syncs the index and traces a symbol's definition, callers/imported_by, callees/imports, and top 5 git co-changes within budget.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Symbol name or `path:symbol`."
                    },
                    "depth": {
                        "type": "integer",
                        "enum": [1, 2],
                        "default": 1
                    },
                    "budget": {
                        "type": "integer",
                        "default": DEFAULT_TRACE_BUDGET
                    },
                    "format": {
                        "type": "string",
                        "enum": ["text", "json"],
                        "default": "text"
                    }
                }
            }
        },
        {
            "name": "read_slice",
            "description": "Lazily syncs the index and reads ONLY the requested symbol or line range. Returns an outline instead of dumping >200 lines unless force=true.",
            "inputSchema": {
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": { "type": "string", "description": "Relative path inside repository." },
                    "symbol": { "type": "string", "description": "Symbol name (supports `Parent::method`)." },
                    "lines": { "type": "string", "description": "1-based line range `START-END`." },
                    "context": { "type": "integer", "default": DEFAULT_CONTEXT_LINES },
                    "with_imports": { "type": "boolean", "default": false },
                    "force": { "type": "boolean", "default": false },
                    "max_lines": { "type": "integer", "default": DEFAULT_MAX_SLICE_LINES },
                    "format": {
                        "type": "string",
                        "enum": ["text", "json"],
                        "default": "text"
                    }
                }
            }
        }
    ])
}
