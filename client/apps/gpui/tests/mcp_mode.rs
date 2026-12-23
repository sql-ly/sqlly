//! `SQLLY mcp` must answer as an MCP server instead of opening the app window:
//! that is the command the MCP settings page writes into AI clients' configs.
#![cfg(all(not(target_arch = "wasm32"), not(feature = "app-store")))]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn app_binary_serves_mcp_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_SQLLY"))
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_MCP_STORE_PATH", home.path().join("connections.json"))
        .env("SQLLY_MCP_POLICY_PATH", home.path().join("policy.json"))
        .env("SQLLY_MCP_PROPOSALS_DIR", home.path().join("proposals"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" }
        }
    });
    writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
    let line = rx.recv_timeout(Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    let reply: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
    assert_eq!(reply["id"], 1);
    assert!(reply["result"]["serverInfo"].is_object(), "{reply}");
}
