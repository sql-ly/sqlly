//! `sqlly-cli team viewer-run`, the way a team server starts it.

mod own_audit_folder;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

fn answer(credentials: &Path, home: &Path, sql: &str) -> serde_json::Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["team", "viewer-run"])
        .env("SQLLY_ENGINE_PROXY_CREDENTIALS", credentials)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let job = serde_json::json!({ "op": "run", "sql": sql, "rows": 10, "seconds": 20 });
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(job.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The author of a query on a DuckDB file must not read the files of the
/// server that runs it.
#[test]
fn a_shared_duckdb_query_cannot_read_the_servers_files() {
    if !sqlly_core::release::is_released(sqlly_core::release::Feature::TeamLibrary) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "hunter2").unwrap();
    let credentials = dir.path().join("credentials.json");
    let document = serde_json::json!({
        "format": "sqlly-credentials", "version": 1, "connections": [
            { "name": "db", "engine": "duckdb", "server": dir.path().join("shop.duckdb") },
        ],
    });
    std::fs::write(&credentials, document.to_string()).unwrap();

    let works = answer(&credentials, dir.path(), "select 41 + 1 as n");
    assert_eq!(works["reply"], "rows", "{works}");
    let path = secret.to_string_lossy().replace('\'', "''");
    for sql in [
        format!("select content as n from read_text('{path}')"),
        format!("select * from read_csv('{path}')"),
        format!("select * from '{path}'"),
    ] {
        let reply = answer(&credentials, dir.path(), &sql);
        assert_eq!(reply["reply"], "failed", "{sql}: {reply}");
        assert!(!reply.to_string().contains("hunter2"), "{sql}: {reply}");
    }
}

/// The statements put the marker together themselves, so it does not count as
/// text of the link's author.
#[test]
fn a_link_shows_no_masked_value_in_a_row_or_an_error() {
    if !sqlly_core::release::is_released(sqlly_core::release::Feature::TeamLibrary) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let credentials = dir.path().join("credentials.json");
    let document = serde_json::json!({
        "format": "sqlly-credentials", "version": 1, "connections": [
            { "name": "db", "engine": "duckdb", "server": dir.path().join("shop.duckdb") },
        ],
    });
    std::fs::write(&credentials, document.to_string()).unwrap();

    let sql = "SELECT password, city FROM (SELECT 'hunt' || 'er2' AS password, 'Oslo' AS city) s";
    let reply = answer(&credentials, dir.path(), sql);
    let text = reply.to_string();
    assert_eq!(reply["reply"], "rows", "{text}");
    assert!(text.contains("Oslo") && !text.contains("hunter2"), "{text}");

    let sql = "SELECT CAST(password AS INTEGER) AS n FROM (SELECT 'hunt' || 'er2' AS password) s";
    let reply = answer(&credentials, dir.path(), sql);
    let text = reply.to_string();
    assert_eq!(reply["reply"], "failed", "{text}");
    assert!(text.contains("convert"), "not from the server: {text}");
    assert!(!text.contains("hunter2"), "{text}");
}
