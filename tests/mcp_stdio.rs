mod common;

use common::{commit_all, init_git_repo, write_file};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn mcp_stdio_lifecycle_and_all_three_tools_emit_clean_jsonrpc() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_git_repo(root);

    write_file(
        root,
        "src/math.ts",
        "export function doubleIt(n: number): number {\n  return n * 2;\n}\n",
    );
    write_file(
        root,
        "src/index.ts",
        "import { doubleIt } from './math';\nexport function run(n: number): number {\n  return doubleIt(n);\n}\n",
    );
    commit_all(root, "initial");

    let exe = PathBuf::from(env!("CARGO_BIN_EXE_code-map"));
    let mut child = Command::new(exe)
        .args(["--root", root.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn code-map mcp");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());

    let requests = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "map_repo", "arguments": {"focus": "doubleIt", "budget": 400}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "trace_symbol", "arguments": {"name": "doubleIt", "depth": 1, "budget": 500}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "read_slice", "arguments": {"file": "src/math.ts", "symbol": "doubleIt"}}}),
    ];

    for req in &requests {
        writeln!(stdin, "{}", serde_json::to_string(req).unwrap()).unwrap();
    }
    stdin.flush().unwrap();
    drop(stdin);

    let mut responses: Vec<Value> = Vec::new();
    for line in stdout.lines() {
        let l = line.unwrap();
        let parsed: Value = serde_json::from_str(&l)
            .unwrap_or_else(|e| panic!("non-JSON-RPC line emitted to stdout: {l:?} ({e})"));
        assert_eq!(parsed["jsonrpc"], "2.0");
        responses.push(parsed);
    }

    let status = child.wait().unwrap();
    assert!(status.success());

    // 6 responses (notification produces no response)
    assert_eq!(responses.len(), 6);
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "code-map");
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[2]["id"], 3);
    assert_eq!(responses[2]["result"]["tools"].as_array().unwrap().len(), 3);

    let map_text = responses[3]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(map_text.contains("src/math.ts"));
    assert_eq!(responses[3]["result"]["isError"], false);

    let trace_text = responses[4]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(trace_text.contains("src/index.ts"));
    assert_eq!(responses[4]["result"]["isError"], false);

    let read_text = responses[5]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(read_text.contains("export function doubleIt"));
    assert_eq!(responses[5]["result"]["isError"], false);
}
