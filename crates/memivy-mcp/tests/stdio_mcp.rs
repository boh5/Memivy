use memivy_core::vault::{VaultConfig, VaultStore, locks};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

fn rpc(
    stdin: &mut std::process::ChildStdin,
    stdout: &mut BufReader<std::process::ChildStdout>,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();
    let mut resp = String::new();
    stdout.read_line(&mut resp).unwrap();
    serde_json::from_str(&resp).unwrap()
}

#[test]
fn stdio_server_exposes_four_wiki_tools_captures_raw_and_drains_on_update() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_dir = dir.path().join("vault");
    std::fs::create_dir_all(&app_dir).unwrap();
    VaultConfig {
        vault_path: vault_dir.clone(),
    }
    .save(&app_dir)
    .unwrap();
    let _store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_memivy-mcp"))
        .env("MEMIVY_DATA_DIR", &app_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init = rpc(
        &mut stdin,
        &mut stdout,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0.1.0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "memivy");
    let server_instructions = init["result"]["instructions"].as_str().unwrap_or_default();
    for term in [
        "wiki_index",
        "wiki_search",
        "wiki_read",
        "memory_capture",
        "memory_search",
    ] {
        assert!(
            server_instructions.contains(term),
            "MCP server instructions should mention {term}"
        );
    }

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let listed = rpc(&mut stdin, &mut stdout, 2, "tools/list", json!({}));
    let mut tool_names: Vec<String> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    tool_names.sort();
    assert_eq!(
        tool_names,
        vec!["memory_capture", "wiki_index", "wiki_read", "wiki_search"]
    );

    // Every tool must declare openWorldHint = false (100% local offline I/O).
    for tool in listed["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["annotations"]["openWorldHint"], json!(false));
    }

    // Capture a raw note over stdio.
    let cap = rpc(
        &mut stdin,
        &mut stdout,
        3,
        "tools/call",
        json!({
            "name": "memory_capture",
            "arguments": {
                "request_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Stdio capture",
                "context": "Testing end-to-end stdio capture",
                "text": "I prefer dark roast pour-over coffee in the morning.",
                "source_app": "Codex",
                "project": "coffee"
            }
        }),
    );
    let cap_sc = &cap["result"]["structuredContent"];
    assert_eq!(cap_sc["action"], "raw_captured");
    let raw_path = cap_sc["rel_path"].as_str().unwrap().to_owned();

    // Verify wiki_index immediately lists the new pending raw note.
    let idx = rpc(
        &mut stdin,
        &mut stdout,
        4,
        "tools/call",
        json!({"name": "wiki_index", "arguments": {}}),
    );
    let idx_sc = &idx["result"]["structuredContent"];
    assert_eq!(idx_sc["pending_raw_count"], 1);
    assert_eq!(idx_sc["recent_pending"][0]["raw_path"], raw_path);

    // Verify wiki_search finds it immediately.
    let search = rpc(
        &mut stdin,
        &mut stdout,
        5,
        "tools/call",
        json!({"name": "wiki_search", "arguments": {"queries": ["pour-over coffee"]}}),
    );
    assert_eq!(
        search["result"]["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Verify wiki_read returns the verbatim raw text.
    let read = rpc(
        &mut stdin,
        &mut stdout,
        6,
        "tools/call",
        json!({"name": "wiki_read", "arguments": {"raw_paths": [raw_path]}}),
    );
    assert!(
        read["result"]["structuredContent"]["raws"][0]["text"]
            .as_str()
            .unwrap()
            .contains("dark roast")
    );

    // Verify app-update drain closes the stdio server cleanly!
    let guard = locks::prepare_app_update(&app_dir, std::time::Duration::from_secs(3)).unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "MCP server should exit cleanly on update drain"
    );
    let _sessions = guard.wait_for_sessions().unwrap();
}

#[test]
fn stdio_handshake_succeeds_when_disabled_and_never_creates_vault() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app-disabled");
    let vault_dir = dir.path().join("untouched-vault");
    std::fs::create_dir_all(&app_dir).unwrap();
    VaultConfig {
        vault_path: vault_dir.clone(),
    }
    .save(&app_dir)
    .unwrap();
    locks::set_mcp_enabled(&app_dir, false).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_memivy-mcp"))
        .env("MEMIVY_DATA_DIR", &app_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init = rpc(
        &mut stdin,
        &mut stdout,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "diag-test", "version": "0.1.0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "memivy");
    let server_instructions = init["result"]["instructions"].as_str().unwrap_or_default();
    for term in [
        "wiki_index",
        "wiki_search",
        "wiki_read",
        "memory_capture",
        "memory_search",
    ] {
        assert!(
            server_instructions.contains(term),
            "MCP server instructions should mention {term}"
        );
    }
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let listed = rpc(&mut stdin, &mut stdout, 2, "tools/list", json!({}));
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 4);
    assert!(!vault_dir.exists());

    let call = rpc(
        &mut stdin,
        &mut stdout,
        3,
        "tools/call",
        json!({"name": "wiki_index", "arguments": {}}),
    );
    assert_eq!(call["result"]["isError"], json!(true));
    assert_eq!(call["result"]["structuredContent"]["code"], "mcp_disabled");
    assert!(!vault_dir.exists());

    drop(stdin);
    let _ = child.wait();
}
