//! Integration tests for `sqlly-cli mcp` stdio protocol.

mod own_audit_folder;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rusqlite::Connection;
use uuid::Uuid;

#[path = "mcp_stdio/table_lists.rs"]
mod table_lists;

fn spawn_mcp(
    home: &tempfile::TempDir,
    policy_json: Option<&str>,
) -> (std::process::Child, mpsc::Receiver<String>) {
    spawn_mcp_with(home, policy_json, &[])
}

fn spawn_mcp_with(
    home: &tempfile::TempDir,
    policy_json: Option<&str>,
    env: &[(&str, &std::path::Path)],
) -> (std::process::Child, mpsc::Receiver<String>) {
    let config = home.path().join("config").join("SQLLY");
    let data = home.path().join("data").join("SQLLY");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(data.join("mcp-proposals")).unwrap();

    if let Some(policy) = policy_json {
        std::fs::write(data.join("mcp-policy.json"), policy).unwrap();
    }

    let proposals_dir = data.join("mcp-proposals");
    std::fs::create_dir_all(&proposals_dir).unwrap();

    let connections_path = config.join("connections.json");
    let policy_path = data.join("mcp-policy.json");

    let mut child = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_MCP_STORE_PATH", &connections_path)
        .env("SQLLY_MCP_POLICY_PATH", &policy_path)
        .env("SQLLY_MCP_PROPOSALS_DIR", &proposals_dir)
        .env("SQLLY_MCP_AUDIT_DIR", data.join("mcp-audit"))
        .env("SQLLY_MCP_SETTINGS_DIR", &data)
        .env("SQLLY_MCP_MEMORY_PATH", data.join("mcp-memory.json"))
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp");

    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    (child, rx)
}

fn write_json(child: &mut std::process::Child, value: serde_json::Value) {
    let stdin = child.stdin.as_mut().expect("stdin");
    writeln!(stdin, "{value}").unwrap();
    stdin.flush().unwrap();
}

fn recv_for(
    child: &mut std::process::Child,
    rx: &mpsc::Receiver<String>,
    id: i64,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200))
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
            && value.get("id") == Some(&serde_json::json!(id))
        {
            return value;
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
    }
    panic!("timed out waiting for id={id}");
}

fn handshake(child: &mut std::process::Child, rx: &mpsc::Receiver<String>) {
    write_json(
        child,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }),
    );
    let _ = recv_for(child, rx, 1);
    write_json(
        child,
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
}

fn normalize_tools_list(mut value: serde_json::Value) -> serde_json::Value {
    let tools = value
        .pointer_mut("/result/tools")
        .and_then(|v| v.as_array_mut())
        .expect("tools array");
    tools.sort_by_key(|tool| {
        tool.get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string()
    });
    value
}

fn fixture_store(sqlite_path: &std::path::Path) -> String {
    let dev_id = Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").unwrap();
    let prod_id = Uuid::parse_str("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb").unwrap();
    serde_json::json!({
        "version": 1,
        "profiles": [
            {
                "id": dev_id.to_string(),
                "name": "dev",
                "server": sqlite_path.to_string_lossy(),
                "port": 0,
                "database": sqlite_path.to_string_lossy(),
                "database_type": "Sqlite",
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "", "secret_ref": { "provider": "InMemory", "key": "" } } },
                "encrypt": false,
                "trust_server_certificate": true,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            },
            {
                "id": prod_id.to_string(),
                "name": "prod",
                "server": "prod.example.com",
                "port": 1433,
                "database": "app",
                "environment": "PRODUCTION",
                "authentication": { "SqlLogin": { "username": "sa", "secret_ref": { "provider": "InMemory", "key": "x" } } },
                "encrypt": true,
                "trust_server_certificate": false,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            }
        ],
        "environments": []
    })
    .to_string()
}

fn write_connections(home: &tempfile::TempDir, sqlite_path: &std::path::Path) {
    let dir = home.path().join("config").join("SQLLY");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("connections.json");
    std::fs::write(path, fixture_store(sqlite_path)).unwrap();
}

fn call_tool(
    child: &mut std::process::Child,
    rx: &mpsc::Receiver<String>,
    id: i64,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    write_json(
        child,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    );
    recv_for(child, rx, id)
}

#[test]
fn tools_list_matches_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE t(a INT);")
        .unwrap();
    write_connections(&home, &sqlite);

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);
    write_json(
        &mut child,
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    let response = normalize_tools_list(recv_for(&mut child, &rx, 2));
    let snapshot_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mcp_tools_list.snapshot.json");
    if std::env::var("UPDATE_SNAPSHOTS").is_ok() {
        std::fs::create_dir_all(snapshot_path.parent().unwrap()).unwrap();
        std::fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&response).unwrap(),
        )
        .unwrap();
    }
    let expected: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&snapshot_path).unwrap()).unwrap();
    assert_eq!(response, expected);
    let _ = child.kill();
}

#[test]
fn connected_client_is_listed_until_it_disconnects() {
    let home = tempfile::tempdir().unwrap();
    let sqlite_path = home.path().join("fixture.db");
    write_connections(&home, &sqlite_path);
    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);

    let clients = home.path().join("data/SQLLY/mcp-proposals-clients");
    let listed =
        || sqlly_services::mcp::presence::list_connected_in(&clients, std::time::SystemTime::now());
    assert_eq!(listed(), ["test"]);

    drop(child.stdin.take());
    child.wait().unwrap();
    assert!(listed().is_empty());
}

#[test]
fn local_only_policy_refuses_a_network_address_despite_allow_remote() {
    let home = tempfile::tempdir().unwrap();
    let policy = home.path().join("policy.json");
    std::fs::write(&policy, r#"{"http_local_only":true}"#).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["mcp", "--http", "0.0.0.0:0", "--allow-remote"])
        .env("HOME", home.path())
        .env("SQLLY_MCP_POLICY_PATH", &policy)
        .env("SQLLY_MCP_PROPOSALS_DIR", home.path().join("proposals"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("only allows HTTP connections from this computer"),
        "{stderr}"
    );
}

#[test]
fn readonly_query_over_stdio_returns_rows() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    let conn = Connection::open(&sqlite).unwrap();
    conn.execute_batch("CREATE TABLE t(a INT); INSERT INTO t VALUES (1),(2),(3);")
        .unwrap();
    write_connections(&home, &sqlite);

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "run_readonly_query",
        serde_json::json!({
            "connection": "dev",
            "sql": "SELECT a FROM t ORDER BY a",
            "limit": 2
        }),
    );
    assert_eq!(response["result"]["isError"], false);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains('1'));
    assert!(text.contains('2'));
    assert!(text.contains("truncated_rows=true"));
    let _ = child.kill();
}

/// A connection to a file reads that file only, whatever `database` says.
#[test]
fn a_tool_does_not_open_another_file() {
    let home = tempfile::tempdir().unwrap();
    let own = home.path().join("own.sqlite");
    let other = home.path().join("other.sqlite");
    for (file, value) in [(&own, 11), (&other, 22)] {
        let sql = format!("CREATE TABLE t(a INT); INSERT INTO t VALUES ({value});");
        Connection::open(file).unwrap().execute_batch(&sql).unwrap();
    }
    write_connections(&home, &own);
    let missing = home.path().join("missing.sqlite");
    let same = home.path().join("data/../own.sqlite");

    let (mut child, rx) = spawn_mcp(&home, Some(r#"{"mode":"read_write_confirm"}"#));
    handshake(&mut child, &rx);
    let mut id = 10;
    let mut ask = |tool: &str, database: &str, arguments: serde_json::Value| {
        let mut arguments = arguments;
        arguments["connection"] = "dev".into();
        arguments["database"] = database.into();
        id += 1;
        let answer = call_tool(&mut child, &rx, id, tool, arguments);
        let text = answer["result"]["content"][0]["text"].to_string();
        (answer["result"]["isError"] == true, text)
    };
    let read = serde_json::json!({ "sql": "SELECT a FROM t" });
    for file in [&other, &missing] {
        let file = file.to_str().unwrap();
        for (tool, arguments) in [
            ("run_readonly_query", read.clone()),
            ("list_tables", serde_json::json!({})),
            ("describe_table", serde_json::json!({ "table": "t" })),
            (
                "propose_write",
                serde_json::json!({ "sql": "DELETE FROM t WHERE a = 1" }),
            ),
            ("open_in_app", read.clone()),
            ("open_result_window", read.clone()),
            ("open_diagram", serde_json::json!({ "tables": [] })),
        ] {
            let (refused, text) = ask(tool, file, arguments);
            assert!(
                refused && text.contains("cannot name another"),
                "{tool}: {text}"
            );
        }
    }
    assert!(!missing.exists());
    for name in [own.to_str().unwrap(), same.to_str().unwrap(), "main", "  "] {
        let (refused, text) = ask("run_readonly_query", name, read.clone());
        assert!(!refused && text.contains("11"), "{name}: {text}");
    }
    let _ = child.kill();
}

/// `SQLLY mcp` and `sqlly-cli mcp` both start in `serve_mcp`: a connection
/// with a saved tunnel goes through it, and never to its address directly.
#[test]
fn a_saved_tunnel_is_used_over_stdio() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listen = || {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        thread::spawn(move || {
            while listener.accept().is_ok() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        (port, seen)
    };
    let (direct_port, direct) = listen();
    let (proxy_port, proxy) = listen();
    let tunnel = Uuid::new_v4().to_string();
    let profile = |name: &str, tunnel: &str| {
        serde_json::json!({
            "id": Uuid::new_v4().to_string(),
            "name": name,
            "server": "127.0.0.1",
            "port": direct_port,
            "database": "app",
            "database_type": "Postgres",
            "environment": "DEV",
            "authentication": { "SqlLogin": { "username": "me", "secret_ref": { "provider": "InMemory", "key": "x" } } },
            "encrypt": false,
            "trust_server_certificate": true,
            "timeout_seconds": 5,
            "application_name": "SQLLY",
            "tunnel_profile": tunnel
        })
    };
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config").join("SQLLY");
    std::fs::create_dir_all(&dir).unwrap();
    let store = serde_json::json!({
        "version": 1,
        "profiles": [
            profile("tunneled", &tunnel),
            profile("deleted", &Uuid::new_v4().to_string())
        ],
        "environments": [],
        "tunnel_profiles": [{
            "id": tunnel,
            "name": "bastion",
            "chain": { "proxy": { "kind": "socks5", "host": "127.0.0.1", "port": proxy_port } }
        }]
    });
    std::fs::write(dir.join("connections.json"), store.to_string()).unwrap();

    // The CLI's own lookup finds nothing, so only the MCP server's can help:
    // `SQLLY mcp` has no other.
    let missing = home.path().join("missing.json");
    let (mut child, rx) = spawn_mcp_with(&home, None, &[("SQLLY_CONNECTIONS_FILE", &missing)]);
    handshake(&mut child, &rx);
    for (id, name) in [(3, "tunneled"), (4, "deleted")] {
        let response = call_tool(
            &mut child,
            &rx,
            id,
            "run_readonly_query",
            serde_json::json!({ "connection": name, "sql": "SELECT 1" }),
        );
        assert_ne!(response["result"]["isError"], false, "{name}: {response}");
    }
    let _ = child.kill();
    assert!(proxy.load(Ordering::SeqCst) >= 1, "the tunnel was not used");
    assert_eq!(direct.load(Ordering::SeqCst), 0, "connected directly");
}

#[test]
fn delete_over_stdio_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    let conn = Connection::open(&sqlite).unwrap();
    conn.execute_batch("CREATE TABLE t(a INT); INSERT INTO t VALUES (1);")
        .unwrap();
    write_connections(&home, &sqlite);

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "run_readonly_query",
        serde_json::json!({
            "connection": "dev",
            "sql": "DELETE FROM t"
        }),
    );
    assert_eq!(response["result"]["isError"], true);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("refused"));
    let check = call_tool(
        &mut child,
        &rx,
        4,
        "run_readonly_query",
        serde_json::json!({
            "connection": "dev",
            "sql": "SELECT COUNT(*) AS c FROM t"
        }),
    );
    let body = check["result"]["content"][0]["text"].as_str().unwrap();
    assert!(body.contains('1'));
    let _ = child.kill();
}

#[test]
fn production_connection_refused_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE t(a INT);")
        .unwrap();
    write_connections(&home, &sqlite);

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "list_tables",
        serde_json::json!({ "connection": "prod", "database": "app" }),
    );
    assert_eq!(response["result"]["isError"], true);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Production"));
    let _ = child.kill();
}

#[test]
fn propose_write_in_read_only_policy_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    write_connections(&home, &sqlite);
    let policy = r#"{"version":1,"mode":"read_only","connections":"all"}"#;

    let (mut child, rx) = spawn_mcp(&home, Some(policy));
    handshake(&mut child, &rx);
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "propose_write",
        serde_json::json!({
            "connection": "dev",
            "database": "main",
            "sql": "UPDATE t SET a = 2"
        }),
    );
    assert_eq!(response["result"]["isError"], true);
    let proposals = home.path().join("data").join("SQLLY").join("mcp-proposals");
    assert!(std::fs::read_dir(proposals).unwrap().next().is_none());
    let _ = child.kill();
}

#[test]
fn propose_write_in_read_write_policy_writes_pending_file() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    write_connections(&home, &sqlite);
    let policy = r#"{"version":1,"mode":"read_write_confirm","connections":"all"}"#;

    let (mut child, rx) = spawn_mcp(&home, Some(policy));
    handshake(&mut child, &rx);
    let sql = "UPDATE t SET a = 2";
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "propose_write",
        serde_json::json!({
            "connection": "dev",
            "database": "main",
            "sql": sql
        }),
    );
    assert_eq!(response["result"]["isError"], false);
    let proposals_dir = home.path().join("data").join("SQLLY").join("mcp-proposals");
    let file = std::fs::read_dir(&proposals_dir)
        .unwrap()
        .next()
        .expect("proposal file")
        .unwrap();
    let proposal: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file.path()).unwrap()).unwrap();
    assert_eq!(proposal["status"], "pending");
    assert_eq!(proposal["sql"], sql);
    let _ = child.kill();
}

#[test]
fn env_cannot_widen_policy() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    write_connections(&home, &sqlite);
    let policy = r#"{"version":1,"mode":"read_only","connections":"all"}"#;

    let config_root = home.path().join("config");
    let data_root = home.path().join("data");
    std::fs::create_dir_all(config_root.join("SQLLY")).unwrap();
    std::fs::create_dir_all(data_root.join("SQLLY").join("mcp-proposals")).unwrap();
    std::fs::write(data_root.join("SQLLY").join("mcp-policy.json"), policy).unwrap();
    std::fs::write(
        config_root.join("SQLLY").join("connections.json"),
        fixture_store(&sqlite),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", &config_root)
        .env("XDG_DATA_HOME", &data_root)
        .env(
            "SQLLY_MCP_STORE_PATH",
            config_root.join("SQLLY").join("connections.json"),
        )
        .env(
            "SQLLY_MCP_POLICY_PATH",
            data_root.join("SQLLY").join("mcp-policy.json"),
        )
        .env(
            "SQLLY_MCP_PROPOSALS_DIR",
            data_root.join("SQLLY").join("mcp-proposals"),
        )
        .env("SQLLY_MCP_MODE", "read_write_confirm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    handshake(&mut child, &rx);
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "propose_write",
        serde_json::json!({
            "connection": "dev",
            "sql": "UPDATE t SET a = 1"
        }),
    );
    assert_eq!(response["result"]["isError"], true);
    let _ = child.kill();
}

#[test]
fn stdout_is_protocol_only() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    write_connections(&home, &sqlite);
    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);
    write_json(
        &mut child,
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    let _ = recv_for(&mut child, &rx, 2);
    drop(rx);
    let _ = child.kill();
}

#[test]
fn new_read_tools_work_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    let conn = Connection::open(&sqlite).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;\
         CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT);\
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id), note TEXT);\
         INSERT INTO users VALUES (1, 'alice@example.com');\
         INSERT INTO orders VALUES (10, 1, 'rush delivery');",
    )
    .unwrap();
    write_connections(&home, &sqlite);

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);

    let schemas = call_tool(
        &mut child,
        &rx,
        3,
        "list_schemas",
        serde_json::json!({ "connection": "dev" }),
    );
    assert_eq!(schemas["result"]["isError"], false);

    let rels = call_tool(
        &mut child,
        &rx,
        4,
        "list_relationships",
        serde_json::json!({ "connection": "dev", "table": "orders" }),
    );
    assert_eq!(rels["result"]["isError"], false);
    let rels_text = rels["result"]["content"][0]["text"].as_str().unwrap();
    assert!(rels_text.contains("orders(user_id) ->"), "got: {rels_text}");
    assert!(rels_text.contains("users(id)"), "got: {rels_text}");

    let sample = call_tool(
        &mut child,
        &rx,
        5,
        "get_sample_rows",
        serde_json::json!({ "connection": "dev", "table": "users", "limit": 5 }),
    );
    assert_eq!(sample["result"]["isError"], false);
    let sample_text = sample["result"]["content"][0]["text"].as_str().unwrap();
    // Default PII masking partially masks `email` columns.
    assert!(
        sample_text.contains("@example.com") && sample_text.contains("PII masking"),
        "got: {sample_text}"
    );
    assert!(sample["result"]["structuredContent"].is_object());

    let plan = call_tool(
        &mut child,
        &rx,
        6,
        "explain_query",
        serde_json::json!({
            "connection": "dev",
            "sql": "SELECT * FROM orders WHERE user_id = 1"
        }),
    );
    assert_eq!(plan["result"]["isError"], false);
    let plan_text = plan["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!plan_text.trim().is_empty());

    let search = call_tool(
        &mut child,
        &rx,
        7,
        "search_across_tables",
        serde_json::json!({
            "connection": "dev",
            "value": "rush"
        }),
    );
    assert_eq!(search["result"]["isError"], false);
    let search_text = search["result"]["content"][0]["text"].as_str().unwrap();
    assert!(search_text.contains("orders.note"), "got: {search_text}");

    let _ = child.kill();
}

#[test]
fn resources_and_prompts_work_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    let conn = Connection::open(&sqlite).unwrap();
    conn.execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);")
        .unwrap();
    write_connections(&home, &sqlite);

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);

    // resources/list exposes non-prod `dev` only, never `prod`.
    write_json(
        &mut child,
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"resources/list"}),
    );
    let list = recv_for(&mut child, &rx, 3);
    let resources = list["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0]["uri"], "sqlly://connection/dev/schema");

    // resources/templates/list exposes all 4 templates.
    write_json(
        &mut child,
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"resources/templates/list"}),
    );
    let templates = recv_for(&mut child, &rx, 4);
    assert_eq!(
        templates["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    // resources/read returns schema content for `dev`.
    write_json(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":5,
            "method":"resources/read",
            "params":{"uri":"sqlly://connection/dev/schema"}
        }),
    );
    let read = recv_for(&mut child, &rx, 5);
    let schema_text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(schema_text.contains("items"));

    // resources/read refuses `prod`.
    write_json(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":6,
            "method":"resources/read",
            "params":{"uri":"sqlly://connection/prod/schema"}
        }),
    );
    let prod_read = recv_for(&mut child, &rx, 6);
    assert!(prod_read.get("error").is_some());

    // prompts/list and prompts/get work.
    write_json(
        &mut child,
        serde_json::json!({"jsonrpc":"2.0","id":7,"method":"prompts/list"}),
    );
    let prompts = recv_for(&mut child, &rx, 7);
    assert_eq!(prompts["result"]["prompts"].as_array().unwrap().len(), 5);

    write_json(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":8,
            "method":"prompts/get",
            "params":{
                "name":"explore-database",
                "arguments":{"connection":"dev"}
            }
        }),
    );
    let prompt = recv_for(&mut child, &rx, 8);
    let prompt_text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(prompt_text.contains("dev"));

    let _ = child.kill();
}

#[test]
fn rate_limited_returns_retry_after_ms_in_meta() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE t(a INT);")
        .unwrap();
    write_connections(&home, &sqlite);
    let policy =
        r#"{"version":1,"mode":"read_only","connections":"all","max_queries_per_minute":1}"#;

    let (mut child, rx) = spawn_mcp(&home, Some(policy));
    handshake(&mut child, &rx);
    let first = call_tool(
        &mut child,
        &rx,
        3,
        "list_connections",
        serde_json::json!({}),
    );
    assert_eq!(first["result"]["isError"], false);

    let second = call_tool(
        &mut child,
        &rx,
        4,
        "list_connections",
        serde_json::json!({}),
    );
    assert_eq!(second["result"]["isError"], true);
    let retry_ms = second["result"]["_meta"]["retry_after_ms"]
        .as_u64()
        .expect("retry_after_ms in _meta");
    assert!(retry_ms > 0);
    let _ = child.kill();
}

#[test]
fn propose_write_warns_when_app_heartbeat_absent_and_tags_client() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    write_connections(&home, &sqlite);
    let policy = r#"{"version":1,"mode":"read_write_confirm","connections":"all"}"#;

    let (mut child, rx) = spawn_mcp(&home, Some(policy));
    handshake(&mut child, &rx);
    let response = call_tool(
        &mut child,
        &rx,
        3,
        "propose_write",
        serde_json::json!({
            "connection": "dev",
            "database": "main",
            "sql": "UPDATE t SET a = 2"
        }),
    );
    assert_eq!(response["result"]["isError"], false);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("SQLLY is not running"), "got: {text}");
    let proposals_dir = home.path().join("data").join("SQLLY").join("mcp-proposals");
    let file = std::fs::read_dir(&proposals_dir)
        .unwrap()
        .next()
        .expect("proposal file")
        .unwrap();
    let proposal: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file.path()).unwrap()).unwrap();
    assert_eq!(proposal["client"], "test");
    let _ = child.kill();
}

#[test]
fn five_pillar_tools_and_doctor_work_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let left_db = home.path().join("dev.sqlite");
    let right_db = home.path().join("staging.sqlite");

    Connection::open(&left_db)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = ON;\
             CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, score INTEGER);\
             CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id), total REAL);\
             CREATE VIEW active_users AS SELECT id, email FROM users;\
             INSERT INTO users VALUES (1, 'a@example.com', 10), (2, 'b@example.com', 20);\
             INSERT INTO orders VALUES (100, 1, 42.5);",
        )
        .unwrap();

    Connection::open(&right_db)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = ON;\
             CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, score INTEGER, tier TEXT);\
             CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id), total REAL);\
             INSERT INTO users VALUES (1, 'a@example.com', 10, 'pro'), (2, 'b-changed@example.com', 25, 'free'), (3, 'c@example.com', 30, 'free');",
        )
        .unwrap();

    let config_dir = home.path().join("config").join("SQLLY");
    std::fs::create_dir_all(&config_dir).unwrap();
    let connections_path = config_dir.join("connections.json");
    let connections = serde_json::json!({
        "version": 1,
        "profiles": [
            {
                "id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "name": "dev",
                "server": left_db.to_string_lossy(),
                "port": 0,
                "database": left_db.to_string_lossy(),
                "database_type": "Sqlite",
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "", "secret_ref": { "provider": "InMemory", "key": "" } } },
                "encrypt": false,
                "trust_server_certificate": true,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            },
            {
                "id": "cccccccc-cccc-cccc-cccc-cccccccccccc",
                "name": "staging",
                "server": right_db.to_string_lossy(),
                "port": 0,
                "database": right_db.to_string_lossy(),
                "database_type": "Sqlite",
                "environment": "STAGING",
                "authentication": { "SqlLogin": { "username": "", "secret_ref": { "provider": "InMemory", "key": "" } } },
                "encrypt": false,
                "trust_server_certificate": true,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            }
        ],
        "environments": []
    });
    std::fs::write(
        &connections_path,
        serde_json::to_string_pretty(&connections).unwrap(),
    )
    .unwrap();

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);

    let diff = call_tool(
        &mut child,
        &rx,
        3,
        "diff_schemas",
        serde_json::json!({
            "left_connection": "dev",
            "right_connection": "staging"
        }),
    );
    assert_eq!(diff["result"]["isError"], false);
    let diff_text = diff["result"]["content"][0]["text"].as_str().unwrap();
    assert!(diff_text.contains("tier"), "got: {diff_text}");

    let cmp = call_tool(
        &mut child,
        &rx,
        4,
        "compare_table_data",
        serde_json::json!({
            "left_connection": "dev",
            "left_table": "users",
            "right_connection": "staging",
            "right_table": "users",
            "key_columns": ["id"]
        }),
    );
    assert_eq!(cmp["result"]["isError"], false);
    let cmp_text = cmp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        cmp_text.contains("score: `20` -> `25`") && cmp_text.contains("PII masking"),
        "got: {cmp_text}"
    );
    assert!(cmp["result"]["structuredContent"].is_object());

    let prof = call_tool(
        &mut child,
        &rx,
        5,
        "profile_table",
        serde_json::json!({ "connection": "dev", "table": "users" }),
    );
    assert_eq!(prof["result"]["isError"], false);
    let prof_text = prof["result"]["content"][0]["text"].as_str().unwrap();
    assert!(prof_text.contains("# Table Profile:"), "got: {prof_text}");

    let plans = call_tool(
        &mut child,
        &rx,
        6,
        "compare_query_plans",
        serde_json::json!({
            "connection": "dev",
            "baseline_sql": "SELECT * FROM users WHERE email = 'a@example.com'",
            "candidate_sql": "SELECT * FROM users WHERE id = 1"
        }),
    );
    assert_eq!(plans["result"]["isError"], false);
    let plans_text = plans["result"]["content"][0]["text"].as_str().unwrap();
    assert!(plans_text.contains("Verdict:"), "got: {plans_text}");

    let idx = call_tool(
        &mut child,
        &rx,
        7,
        "inspect_indexes",
        serde_json::json!({ "connection": "dev" }),
    );
    assert_eq!(idx["result"]["isError"], false);
    let idx_text = idx["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        idx_text.contains("Unindexed Foreign Keys"),
        "got: {idx_text}"
    );

    let code = call_tool(
        &mut child,
        &rx,
        8,
        "list_code_objects",
        serde_json::json!({ "connection": "dev" }),
    );
    assert_eq!(code["result"]["isError"], false);
    let code_text = code["result"]["content"][0]["text"].as_str().unwrap();
    assert!(code_text.contains("active_users"), "got: {code_text}");

    let ddl = call_tool(
        &mut child,
        &rx,
        9,
        "get_object_ddl",
        serde_json::json!({ "connection": "dev", "object": "users", "kind": "table" }),
    );
    assert_eq!(ddl["result"]["isError"], false);
    let ddl_text = ddl["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ddl_text.contains("CREATE TABLE"), "got: {ddl_text}");

    let impact = call_tool(
        &mut child,
        &rx,
        10,
        "impact_analysis",
        serde_json::json!({ "connection": "dev", "table": "users", "column": "id" }),
    );
    assert_eq!(impact["result"]["isError"], false);
    let impact_text = impact["result"]["content"][0]["text"].as_str().unwrap();
    assert!(impact_text.contains("orders"), "got: {impact_text}");

    // Also test the new profile and ddl resources.
    write_json(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":11,
            "method":"resources/read",
            "params":{"uri":"sqlly://connection/dev/profile/users"}
        }),
    );
    let prof_res = recv_for(&mut child, &rx, 11);
    assert!(
        prof_res["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("# Table Profile:")
    );

    write_json(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":12,
            "method":"resources/read",
            "params":{"uri":"sqlly://connection/dev/ddl/users"}
        }),
    );
    let ddl_res = recv_for(&mut child, &rx, 12);
    assert!(
        ddl_res["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("CREATE TABLE")
    );

    let _ = child.kill();

    // Test `sqlly-cli mcp doctor --json`.
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["mcp", "doctor", "--json"])
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("APPDATA", home.path().join("data"))
        .env("HOME", home.path())
        .env("SQLLY_MCP_STORE_PATH", &connections_path)
        .env(
            "SQLLY_MCP_POLICY_PATH",
            home.path()
                .join("data")
                .join("SQLLY")
                .join("mcp-policy.json"),
        )
        .output()
        .expect("run mcp doctor");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["total_connections"], 2);
    assert_eq!(report["exposed_connections"], 2);
    assert_eq!(report["clients"].as_array().unwrap().len(), 9);
    assert_eq!(report["pii_masking_enabled"], true);
    assert_eq!(report["saved_resources_enabled"], false);
}

#[test]
fn intelligence_simulation_and_structured_content_tools_work_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let left_db = home.path().join("left.sqlite");
    let right_db = home.path().join("right.sqlite");

    Connection::open(&left_db)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = ON;\
             CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), amount REAL);\
             CREATE TABLE line_items (id INTEGER PRIMARY KEY, order_id INTEGER REFERENCES orders(id), sku TEXT);\
             INSERT INTO customers VALUES (1, 'Acme'), (2, 'Globex');\
             INSERT INTO orders VALUES (10, 1, 99.5), (11, 2, 40.0);\
             INSERT INTO line_items VALUES (100, 10, 'SKU-1');",
        )
        .unwrap();

    Connection::open(&right_db)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = ON;\
             CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, tier TEXT);\
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), amount REAL);",
        )
        .unwrap();

    let config_dir = home.path().join("config").join("SQLLY");
    std::fs::create_dir_all(&config_dir).unwrap();
    let connections = serde_json::json!({
        "version": 1,
        "profiles": [
            {
                "id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "name": "dev",
                "server": left_db.to_string_lossy(),
                "port": 0,
                "database": left_db.to_string_lossy(),
                "database_type": "Sqlite",
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "", "secret_ref": { "provider": "InMemory", "key": "" } } },
                "encrypt": false,
                "trust_server_certificate": true,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            },
            {
                "id": "cccccccc-cccc-cccc-cccc-cccccccccccc",
                "name": "staging",
                "server": right_db.to_string_lossy(),
                "port": 0,
                "database": right_db.to_string_lossy(),
                "database_type": "Sqlite",
                "environment": "STAGING",
                "authentication": { "SqlLogin": { "username": "", "secret_ref": { "provider": "InMemory", "key": "" } } },
                "encrypt": false,
                "trust_server_certificate": true,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            }
        ],
        "environments": []
    });
    std::fs::write(
        config_dir.join("connections.json"),
        serde_json::to_string_pretty(&connections).unwrap(),
    )
    .unwrap();

    let policy = r#"{"version":1,"mode":"read_write_confirm","connections":"all"}"#;
    let (mut child, rx) = spawn_mcp(&home, Some(policy));
    handshake(&mut child, &rx);

    // 1. lint_sql
    let lint = call_tool(
        &mut child,
        &rx,
        10,
        "lint_sql",
        serde_json::json!({
            "dialect": "postgres",
            "sql": "SELECT * FROM customers; DELETE FROM orders;"
        }),
    );
    assert_eq!(lint["result"]["isError"], false, "lint={lint}");
    assert!(lint["result"]["structuredContent"].is_object());

    // 2. translate_sql
    let tr = call_tool(
        &mut child,
        &rx,
        11,
        "translate_sql",
        serde_json::json!({
            "sql": "SELECT TOP 5 id, ISNULL(name, 'n/a') FROM customers",
            "source_dialect": "tsql",
            "target_dialect": "postgres"
        }),
    );
    assert_eq!(tr["result"]["isError"], false, "tr={tr}");
    assert!(tr["result"]["structuredContent"].is_object());
    let tr_text = tr["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        tr_text.contains("COALESCE") || tr_text.contains("LIMIT"),
        "got: {tr_text}"
    );

    // 3. simulate_write (must roll back!)
    let sim = call_tool(
        &mut child,
        &rx,
        12,
        "simulate_write",
        serde_json::json!({
            "connection": "dev",
            "sql": "UPDATE orders SET amount = 0 WHERE id = 10"
        }),
    );
    assert_eq!(sim["result"]["isError"], false, "sim={sim}");
    assert!(sim["result"]["structuredContent"].is_object());
    let verify = call_tool(
        &mut child,
        &rx,
        13,
        "run_readonly_query",
        serde_json::json!({
            "connection": "dev",
            "sql": "SELECT amount FROM orders WHERE id = 10"
        }),
    );
    assert_eq!(verify["result"]["isError"], false);
    assert!(verify["result"]["structuredContent"].is_object());
    let verify_text = verify["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        verify_text.contains("99.5"),
        "simulate_write must roll back; got: {verify_text}"
    );

    // 4. find_join_path
    let join = call_tool(
        &mut child,
        &rx,
        14,
        "find_join_path",
        serde_json::json!({
            "connection": "dev",
            "from_table": "customers",
            "to_table": "line_items",
            "max_hops": 4
        }),
    );
    assert_eq!(join["result"]["isError"], false, "join={join}");
    assert!(join["result"]["structuredContent"].is_object());
    let join_text = join["result"]["content"][0]["text"].as_str().unwrap();
    assert!(join_text.contains("orders"), "got: {join_text}");

    // 5. get_er_diagram
    let er = call_tool(
        &mut child,
        &rx,
        15,
        "get_er_diagram",
        serde_json::json!({
            "connection": "dev",
            "format": "mermaid"
        }),
    );
    assert_eq!(er["result"]["isError"], false, "er={er}");
    assert!(er["result"]["structuredContent"].is_object());
    let er_text = er["result"]["content"][0]["text"].as_str().unwrap();
    assert!(er_text.contains("erDiagram"), "got: {er_text}");

    // 6. generate_migration_sql
    let mig = call_tool(
        &mut child,
        &rx,
        16,
        "generate_migration_sql",
        serde_json::json!({
            "left_connection": "dev",
            "right_connection": "staging",
            "include_drops": false,
            "include_rollback": true
        }),
    );
    assert_eq!(mig["result"]["isError"], false, "mig={mig}");
    assert!(mig["result"]["structuredContent"].is_object());

    // 7. check_referential_integrity
    let ri = call_tool(
        &mut child,
        &rx,
        17,
        "check_referential_integrity",
        serde_json::json!({
            "connection": "dev",
            "include_soft_fks": false
        }),
    );
    assert_eq!(ri["result"]["isError"], false, "ri={ri}");
    assert!(ri["result"]["structuredContent"].is_object());

    // 8. inspect_server_activity
    let act = call_tool(
        &mut child,
        &rx,
        18,
        "inspect_server_activity",
        serde_json::json!({
            "connection": "dev"
        }),
    );
    assert_eq!(act["result"]["isError"], false, "act={act}");
    assert!(act["result"]["structuredContent"].is_object());

    let _ = child.kill();
}

#[test]
fn workspace_config_filters_connections_via_flag() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE t(a INT);")
        .unwrap();
    write_connections(&home, &sqlite);

    // Deny `dev` in `.sqlly-mcp.json`.
    std::fs::write(
        workspace.path().join(".sqlly-mcp.json"),
        r#"{"deny_connections": ["dev"]}"#,
    )
    .unwrap();

    let config = home.path().join("config").join("SQLLY");
    let data = home.path().join("data").join("SQLLY");
    std::fs::create_dir_all(data.join("mcp-proposals")).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["mcp", "--workspace"])
        .arg(workspace.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_MCP_STORE_PATH", config.join("connections.json"))
        .env("SQLLY_MCP_POLICY_PATH", data.join("mcp-policy.json"))
        .env("SQLLY_MCP_PROPOSALS_DIR", data.join("mcp-proposals"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp with workspace");

    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    handshake(&mut child, &rx);
    let listed = call_tool(
        &mut child,
        &rx,
        2,
        "list_connections",
        serde_json::json!({}),
    );
    assert_eq!(listed["result"]["isError"], false);
    let conns = listed["result"]["structuredContent"]["connections"]
        .as_array()
        .expect("connections array");
    assert!(
        conns.iter().all(|c| c["name"] != "dev"),
        "dev should be filtered by .sqlly-mcp.json; got: {conns:?}"
    );
    let _ = child.kill();
}

#[test]
fn http_sse_transport_auth_and_tools_work() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("test.sqlite");
    Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE t(a INT); INSERT INTO t VALUES (42);")
        .unwrap();
    write_connections(&home, &sqlite);

    let config = home.path().join("config").join("SQLLY");
    let data = home.path().join("data").join("SQLLY");
    std::fs::create_dir_all(data.join("mcp-proposals")).unwrap();

    let token = "test-secret-bearer-token-123456";
    let mut child = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["mcp", "--http", "127.0.0.1:0", "--token", token])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_MCP_STORE_PATH", config.join("connections.json"))
        .env("SQLLY_MCP_POLICY_PATH", data.join("mcp-policy.json"))
        .env("SQLLY_MCP_PROPOSALS_DIR", data.join("mcp-proposals"))
        .env("SQLLY_MCP_AUDIT_DIR", data.join("mcp-audit"))
        .env("SQLLY_MCP_SETTINGS_DIR", &data)
        .env("SQLLY_MCP_MEMORY_PATH", data.join("mcp-memory.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn http mcp");

    let stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            if line.contains("http://") {
                let _ = tx.send(line);
                break;
            }
        }
    });

    let banner = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("waiting for HTTP MCP listening banner");
    let url_start = banner.find("http://").expect("http:// in banner");
    let mcp_url = banner[url_start..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let health_url = mcp_url.replace("/mcp", "/health");

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let client = reqwest::Client::new();

        // /health -> 200 OK
        let health = client.get(&health_url).send().await.unwrap();
        assert_eq!(health.status(), 200);

        // /mcp without token -> 401
        let unauth = client
            .post(&mcp_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "ping"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), 401);

        // initialize with bearer token -> 200 + Mcp-Session-Id
        let init_resp = client
            .post(&mcp_url)
            .bearer_auth(token)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "http-test", "version": "0" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), 200);
        let session_id = init_resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .expect("mcp-session-id header")
            .to_string();

        // tools/list
        let list_resp: serde_json::Value = client
            .post(&mcp_url)
            .bearer_auth(token)
            .header("mcp-session-id", &session_id)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 124);

        // Every listed tool can be called. The arguments are malformed so that
        // tools which take any stop before doing something.
        for tool in tools {
            let answer: serde_json::Value = client
                .post(&mcp_url)
                .bearer_auth(token)
                .header("mcp-session-id", &session_id)
                .json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 20,
                    "method": "tools/call",
                    "params": { "name": tool["name"], "arguments": "malformed" }
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(!answer.to_string().contains("unknown tool"), "{answer}");
        }

        // tools/call JSON with structuredContent
        let call_resp: serde_json::Value = client
            .post(&mcp_url)
            .bearer_auth(token)
            .header("mcp-session-id", &session_id)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "run_readonly_query",
                    "arguments": { "connection": "dev", "sql": "SELECT a FROM t" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(call_resp["result"]["isError"], false);
        assert!(call_resp["result"]["structuredContent"].is_object());
        assert!(
            call_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("42")
        );

        // tools/call SSE (Accept: text/event-stream)
        let sse_resp = client
            .post(&mcp_url)
            .bearer_auth(token)
            .header("mcp-session-id", &session_id)
            .header("accept", "text/event-stream")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "run_readonly_query",
                    "arguments": { "connection": "dev", "sql": "SELECT a FROM t" },
                    "_meta": { "progressToken": "tok-1" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), 200);
        let content_type = sse_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("text/event-stream"),
            "got content-type: {content_type}"
        );
        let sse_body = sse_resp.text().await.unwrap().replace("\r\n", "\n");
        assert!(sse_body.contains("data:"), "got SSE body: {sse_body}");
        assert!(sse_body.contains("42"), "got SSE body: {sse_body}");
    });

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn mcp_replay_subcommand_runs_against_sqlite_and_emits_json() {
    let home = tempfile::tempdir().unwrap();
    let sqlite = home.path().join("replay.sqlite");
    Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT); INSERT INTO items VALUES (1, 'alpha');")
        .unwrap();
    write_connections(&home, &sqlite);

    let config = home.path().join("config").join("SQLLY");
    let data = home.path().join("data").join("SQLLY");
    std::fs::create_dir_all(data.join("mcp-proposals")).unwrap();

    let suite_path = home.path().join("suite.json");
    let suite = serde_json::json!({
        "version": 1,
        "exported_at": "2026-12-20T00:00:00Z",
        "source_records": 2,
        "cases": [
            {
                "id": "case_0001",
                "tool": "list_tables",
                "connection": "conn_1",
                "database": null,
                "arguments": { "connection": "conn_1" },
                "expected_outcome": "ok",
                "baseline_duration_ms": 10,
                "tags": ["schema"]
            },
            {
                "id": "case_0002",
                "tool": "run_readonly_query",
                "connection": "conn_1",
                "database": null,
                "arguments": { "connection": "conn_1", "sql": "SELECT id, label FROM items" },
                "expected_outcome": "ok",
                "baseline_duration_ms": 15,
                "tags": ["query"]
            }
        ]
    });
    std::fs::write(&suite_path, serde_json::to_string_pretty(&suite).unwrap()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["mcp", "replay"])
        .arg(&suite_path)
        .args(["--connection", "dev", "--json", "--max-p95-ms", "10000"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_MCP_STORE_PATH", config.join("connections.json"))
        .env("SQLLY_MCP_POLICY_PATH", data.join("mcp-policy.json"))
        .env("SQLLY_MCP_PROPOSALS_DIR", data.join("mcp-proposals"))
        .output()
        .expect("run mcp replay");

    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["total_cases"], 2);
    assert_eq!(summary["passed"], 2);
    assert_eq!(summary["failed"], 0);
}

/// A shop on SQLite, reachable as `dev`, `live` (its client is production) and
/// `careful` (its project only allows SELECT).
struct Shop {
    _home: tempfile::TempDir,
    child: std::process::Child,
    rx: mpsc::Receiver<String>,
    next: i64,
}

impl Shop {
    fn open(policy: serde_json::Value, tenant: Option<&str>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let sqlite = home.path().join("shop.sqlite");
        Connection::open(&sqlite)
            .unwrap()
            .execute_batch(
                "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT, ssn TEXT);
                 CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER, total REAL, placed TEXT);
                 INSERT INTO customers VALUES (1,'Ada','111-22-3333'),(2,'Bo','444-55-6666');
                 INSERT INTO orders VALUES (10,1,5.0,'2026-01-05'),(11,1,7.0,'2026-02-05'),(12,9,1.0,'2026-02-06');",
            )
            .unwrap();
        let path = sqlite.to_string_lossy().to_string();
        let profile = |id: u8, name: &str| {
            serde_json::json!({
                "id": Uuid::from_bytes([id; 16]),
                "name": name,
                "server": path, "port": 0, "database": path,
                "database_type": "Sqlite",
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "", "secret_ref": { "provider": "InMemory", "key": "" } } },
                "encrypt": false, "trust_server_certificate": true,
                "timeout_seconds": 30, "application_name": "SQLLY"
            })
        };
        let mut live = profile(2, "live");
        live["client"] = "Acme".into();
        let mut careful = profile(3, "careful");
        careful["project"] = "Audit".into();
        let store = serde_json::json!({
            "version": 1,
            "profiles": [profile(1, "dev"), live, careful],
            "environments": [],
            "clients": [{ "name": "Acme", "safety": { "is_production": true } }],
            "projects": [{ "name": "Audit", "safety": { "only_allow_select": true } }],
        });
        let config = home.path().join("config").join("SQLLY");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("connections.json"), store.to_string()).unwrap();
        if let Some(mode) = tenant {
            let data = home.path().join("data").join("SQLLY");
            std::fs::create_dir_all(&data).unwrap();
            let key = format!("{0}\u{1f}{0}", path.to_lowercase());
            let file = serde_json::json!({
                "version": 2,
                "databases": { key: { "mode": mode, "column": "customer_id" } }
            });
            std::fs::write(data.join("tenant-scoping.json"), file.to_string()).unwrap();
        }
        let (mut child, rx) = spawn_mcp(&home, Some(&policy.to_string()));
        handshake(&mut child, &rx);
        Self {
            _home: home,
            child,
            rx,
            next: 10,
        }
    }

    /// The tool's text, as `Err` when it reports an error.
    fn call(&mut self, name: &str, arguments: serde_json::Value) -> Result<String, String> {
        self.next += 1;
        let response = call_tool(&mut self.child, &self.rx, self.next, name, arguments);
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{response}"))
            .to_string();
        if result["isError"] == true {
            Err(text)
        } else {
            Ok(text)
        }
    }
}

impl Drop for Shop {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn read_write() -> serde_json::Value {
    serde_json::json!({ "mode": "read_write_confirm" })
}

#[test]
fn masked_columns_never_come_back_readable() {
    let mut shop = Shop::open(read_write(), None);
    for sql in [
        "SELECT * FROM customers",
        "SELECT ssn AS nickname FROM customers",
        "SELECT name || ssn AS x FROM customers",
        "SELECT name FROM customers UNION SELECT ssn FROM customers",
        "SELECT v FROM (SELECT ssn AS v FROM customers) q",
        "WITH q AS (SELECT ssn AS v FROM customers) SELECT v FROM q",
        "SELECT upper(substr(ssn, 1, 11)) FROM customers",
    ] {
        let out = shop
            .call(
                "run_readonly_query",
                serde_json::json!({ "connection": "dev", "sql": sql }),
            )
            .unwrap_or_else(|error| error);
        assert!(!out.contains("111-22-3333"), "{sql}\n{out}");
    }
    let story = shop
        .call(
            "row_story",
            serde_json::json!({ "connection": "dev", "table": "customers", "key": ["1"] }),
        )
        .unwrap();
    assert!(story.contains("name=Ada"), "{story}");
    assert!(story.contains("ssn=[masked]"), "{story}");
    let found = shop
        .call(
            "search_across_tables",
            serde_json::json!({ "connection": "dev", "value": "111-22-3333" }),
        )
        .unwrap();
    assert!(found.starts_with("0 hits"), "{found}");
    let smuggled = shop.call(
        "trace_rows",
        serde_json::json!({ "connection": "dev", "from": "orders o UNION SELECT ssn FROM customers" }),
    );
    assert!(smuggled.unwrap_err().contains("UNION"));
}

#[test]
fn production_is_closed_until_it_gets_full_access() {
    let query = serde_json::json!({ "connection": "live", "sql": "SELECT name FROM customers" });
    let write =
        serde_json::json!({ "connection": "live", "sql": "DELETE FROM orders WHERE id = 10" });

    // The connection itself is not marked; its client is.
    let mut shop = Shop::open(read_write(), None);
    let refused = shop.call("run_readonly_query", query.clone()).unwrap_err();
    assert!(refused.contains("Production"), "{refused}");
    for tool in ["tour_database", "schema_checkup", "list_databases"] {
        let refused = shop
            .call(tool, serde_json::json!({ "connection": "live" }))
            .unwrap_err();
        assert!(refused.contains("Production"), "{tool}: {refused}");
    }

    let mut policy = read_write();
    policy["production_full_access"] = serde_json::json!([Uuid::from_bytes([2; 16])]);
    let mut shop = Shop::open(policy.clone(), None);
    assert!(
        shop.call("run_readonly_query", query)
            .unwrap()
            .contains("Ada")
    );
    // A change is still only proposed, and never test-run on production.
    shop.call("propose_write", write.clone()).unwrap();
    let refused = shop.call("simulate_write", write.clone()).unwrap_err();
    assert!(refused.contains("Production"), "{refused}");

    // The rules every connection has still apply.
    policy["mode"] = "read_only".into();
    let mut shop = Shop::open(policy, None);
    assert!(shop.call("propose_write", write).is_err());
}

#[test]
fn a_table_rule_covers_the_investigation_tools() {
    let mut policy = read_write();
    policy["global_table_policy"] = serde_json::json!({ "deny": ["customers"] });
    let mut shop = Shop::open(policy, None);
    let dev = |more: serde_json::Value| {
        let mut arguments = serde_json::json!({ "connection": "dev" });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        arguments
    };
    for (tool, arguments) in [
        (
            "row_story",
            serde_json::json!({ "table": "customers", "key": ["1"] }),
        ),
        ("blast_radius", serde_json::json!({ "table": "customers" })),
        (
            "preflight_query",
            serde_json::json!({ "sql": "SELECT * FROM customers" }),
        ),
        ("trace_rows", serde_json::json!({ "from": "customers c" })),
        (
            "open_diagram",
            serde_json::json!({ "tables": ["customers"] }),
        ),
        (
            "open_result_window",
            serde_json::json!({ "sql": "SELECT name FROM customers" }),
        ),
    ] {
        let answer = shop.call(tool, dev(arguments));
        assert!(answer.is_err(), "{tool}: {answer:?}");
    }
    let tour = shop
        .call("tour_database", dev(serde_json::json!({})))
        .unwrap();
    assert!(!tour.contains("customers"), "{tour}");
}

#[test]
fn a_select_only_project_refuses_proposed_changes() {
    let mut shop = Shop::open(read_write(), None);
    let refused = shop
        .call(
            "propose_write",
            serde_json::json!({ "connection": "careful", "sql": "DELETE FROM orders WHERE id = 10" }),
        )
        .unwrap_err();
    assert!(refused.contains("SELECT"), "{refused}");
    let rules = shop
        .call(
            "get_connection_rules",
            serde_json::json!({ "connection": "careful" }),
        )
        .unwrap();
    assert!(rules.contains("only allows SELECT"), "{rules}");
}

#[test]
fn a_required_tenant_filter_is_enforced() {
    let unscoped = serde_json::json!({ "connection": "dev", "sql": "SELECT total FROM orders" });
    let scoped = serde_json::json!({ "connection": "dev", "sql": "SELECT total FROM orders WHERE customer_id = 1" });
    let mut shop = Shop::open(read_write(), Some("required"));
    assert!(shop.call("run_readonly_query", unscoped.clone()).is_err());
    assert!(
        shop.call("run_readonly_query", scoped)
            .unwrap()
            .contains('7')
    );
    // The queries SQLLY writes for an agent get no exemption.
    assert!(
        shop.call(
            "blast_radius",
            serde_json::json!({ "connection": "dev", "table": "orders" })
        )
        .is_err()
    );

    let mut shop = Shop::open(read_write(), Some("warn"));
    let out = shop.call("run_readonly_query", unscoped).unwrap();
    assert!(out.contains("note:"), "{out}");
}

#[test]
fn investigations_find_what_is_wrong() {
    let mut shop = Shop::open(read_write(), None);
    let orphans = shop
        .call(
            "check_referential_integrity",
            serde_json::json!({ "connection": "dev", "include_soft_fks": true }),
        )
        .unwrap();
    assert!(orphans.contains("customer_id"), "{orphans}");
    let trace = shop
        .call(
            "trace_rows",
            serde_json::json!({
                "connection": "dev", "from": "orders o", "key": "o.id",
                "joins": ["JOIN customers c ON c.id = o.customer_id"]
            }),
        )
        .unwrap();
    assert!(
        trace.starts_with("1 row disappears at: JOIN customers"),
        "{trace}"
    );
    let found = shop
        .call(
            "search_across_tables",
            serde_json::json!({ "connection": "dev", "value": "Ada" }),
        )
        .unwrap();
    assert!(found.contains("customers.name: Ada"), "{found}");
    let change = shop
        .call(
            "explain_change",
            serde_json::json!({
                "connection": "dev", "table": "orders", "measure": "total", "date_column": "placed",
                "before": { "from": "2026-01-01", "to": "2026-02-01" },
                "after": { "from": "2026-02-01", "to": "2026-03-01" },
                "dimensions": ["customer_id"]
            }),
        )
        .unwrap();
    assert!(change.contains("5 before, 8 after: +3 (+60%)"), "{change}");
}

#[test]
fn memory_is_kept_per_connection() {
    let mut shop = Shop::open(read_write(), None);
    shop.call(
        "remember",
        serde_json::json!({ "connection": "dev", "title": "regular", "text": "two or more orders" }),
    )
    .unwrap();
    let dev = shop
        .call("recall", serde_json::json!({ "connection": "dev" }))
        .unwrap();
    assert!(dev.contains("regular: two or more orders"), "{dev}");
    let other = shop
        .call("recall", serde_json::json!({ "connection": "careful" }))
        .unwrap();
    assert!(other.contains("nothing saved"), "{other}");
}

#[tokio::test]
async fn lance_hybrid_diagnose_miss_and_sql_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let docs = home.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(
        docs.join("refunds.md"),
        "# Refunds\n\nRefunds take five business days.\n",
    )
    .unwrap();
    std::fs::write(
        docs.join("returns.md"),
        "# Returns\n\nReturns require a receipt.\n",
    )
    .unwrap();

    let config = home.path().join("pipeline.json");
    std::fs::write(
        &config,
        r#"{
  "schema_version": 1,
  "name": "mcp-lance-fixture",
  "source": { "kind": "documents", "root": "docs" },
  "chunking": { "strategy": "heading_aware", "max_tokens": 40, "overlap_tokens": 4 },
  "tokenizer": { "kind": "whitespace" },
  "embedding": { "provider": "fixture", "model": "fixture-v1", "dimensions": 8, "batch_size": 4 },
  "target": { "path": "lance", "table": "docs" }
}
"#,
    )
    .unwrap();

    let ingest = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args([
            "--json",
            "ingest",
            "--config",
            config.to_str().unwrap(),
            "--write",
        ])
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_LANCE_AUDIT_DIR", home.path().join("audit"))
        .output()
        .expect("run ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&ingest.stderr)
    );
    let ingest_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&ingest.stdout).trim()).unwrap();
    let table = ingest_json["data"]["target"]["table"]
        .as_str()
        .expect("table name")
        .to_owned();
    let lance_dir = home.path().join("lance");

    // Build an FTS index on `text` for `lance_hybrid_search`.
    let cancel = sqlly_lance::CancellationToken::new();
    let adapter = sqlly_lance::LanceAdapter::open_writable_embedded(&lance_dir, true)
        .await
        .expect("open writable lance");
    let preview = adapter
        .preview_catalog_action(
            sqlly_lance::ddl::CatalogIntent::CreateIndex {
                table: table.clone(),
                column: "text".to_owned(),
                name: None,
                spec: sqlly_lance::ddl::IndexBuildSpec::FullText,
            },
            &cancel,
        )
        .await
        .expect("preview FTS index");
    adapter
        .commit_catalog_action(
            sqlly_lance::ddl::ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
            &cancel,
        )
        .await
        .expect("commit FTS index");

    // Write a connections.json containing the LanceDB profile.
    let profile = sqlly_core::ConnectionProfile::lance_local(
        "lance_dev",
        lance_dir.to_string_lossy().as_ref(),
        sqlly_core::DatabaseType::LanceDb,
    )
    .expect("lance_local profile");
    let store_json = serde_json::json!({
        "version": 1,
        "profiles": [profile],
        "environments": []
    })
    .to_string();
    let config_dir = home.path().join("config").join("SQLLY");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("connections.json"), store_json).unwrap();

    let (mut child, rx) = spawn_mcp(&home, None);
    handshake(&mut child, &rx);

    // 1. lance_sql
    let sql_resp = call_tool(
        &mut child,
        &rx,
        10,
        "lance_sql",
        serde_json::json!({
            "connection": "lance_dev",
            "sql": format!("SELECT chunk_id, source_id FROM {table} ORDER BY chunk_id"),
            "limit": 5
        }),
    );
    assert_eq!(sql_resp["result"]["isError"], false, "sql_resp={sql_resp}");
    let sql_payload: serde_json::Value =
        serde_json::from_str(sql_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let rows = sql_payload["rows"].as_array().expect("sql rows");
    assert!(!rows.is_empty());
    let expected_id = rows[0]["chunk_id"].as_str().unwrap().to_owned();

    // 2. lance_hybrid_search
    let hybrid_resp = call_tool(
        &mut child,
        &rx,
        11,
        "lance_hybrid_search",
        serde_json::json!({
            "connection": "lance_dev",
            "table": table,
            "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
            "query": "refunds",
            "vector_column": "vector",
            "text_column": "text",
            "limit": 3,
            "rrf_k": 60,
            "metric": "cosine"
        }),
    );
    assert_eq!(
        hybrid_resp["result"]["isError"], false,
        "hybrid_resp={hybrid_resp}"
    );
    let hybrid_payload: serde_json::Value = serde_json::from_str(
        hybrid_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(hybrid_payload["row_count"].as_u64().unwrap_or(0) > 0);

    // 3. lance_diagnose_miss
    let diag_resp = call_tool(
        &mut child,
        &rx,
        12,
        "lance_diagnose_miss",
        serde_json::json!({
            "connection": "lance_dev",
            "table": table,
            "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
            "id_column": "chunk_id",
            "expected_id": expected_id,
            "vector_column": "vector",
            "limit": 5,
            "metric": "l2",
            "filter": "chunk_ordinal = 9999"
        }),
    );
    assert_eq!(
        diag_resp["result"]["isError"], false,
        "diag_resp={diag_resp}"
    );
    let diag_payload: serde_json::Value =
        serde_json::from_str(diag_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(diag_payload["expected_id"], expected_id);
    assert!(
        diag_payload["verdict"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );

    // 4. lance_sql refuses mutations over stdio
    let mut_resp = call_tool(
        &mut child,
        &rx,
        13,
        "lance_sql",
        serde_json::json!({
            "connection": "lance_dev",
            "sql": format!("DELETE FROM {table}")
        }),
    );
    assert_eq!(mut_resp["result"]["isError"], true, "mut_resp={mut_resp}");

    let _ = child.kill();

    // 5. CLI subcommands: `sqlly lance hybrid`, `sqlly lance diagnose-miss`, `sqlly lance sql`
    let lance_uri = lance_dir.to_string_lossy().into_owned();
    let cli_hybrid = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args([
            "--json",
            "lance",
            "hybrid",
            &lance_uri,
            "--table",
            &table,
            "--vector",
            "[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]",
            "--query",
            "refunds",
            "--rrf-k",
            "60",
            "--k",
            "3",
        ])
        .output()
        .expect("run lance hybrid");
    assert!(
        cli_hybrid.status.success(),
        "lance hybrid failed: {}",
        String::from_utf8_lossy(&cli_hybrid.stderr)
    );
    let cli_hybrid_rows: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&cli_hybrid.stdout)).unwrap();
    assert!(!cli_hybrid_rows.as_array().unwrap().is_empty());

    let cli_diag = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args([
            "--json",
            "lance",
            "diagnose-miss",
            &lance_uri,
            "--table",
            &table,
            "--vector",
            "[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]",
            "--id-column",
            "chunk_id",
            "--expected-id",
            &expected_id,
            "--filter",
            "chunk_ordinal = 9999",
            "--limit",
            "5",
        ])
        .output()
        .expect("run lance diagnose-miss");
    assert!(
        cli_diag.status.success(),
        "lance diagnose-miss failed: {}",
        String::from_utf8_lossy(&cli_diag.stderr)
    );
    let cli_diag_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&cli_diag.stdout)).unwrap();
    assert_eq!(cli_diag_json["expected_id"], expected_id);
    assert!(cli_diag_json["verdict"].as_str().is_some());

    let cli_sql = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args([
            "--json",
            "lance",
            "sql",
            &lance_uri,
            "--query",
            &format!("SELECT chunk_id FROM {table} ORDER BY chunk_id"),
            "--limit",
            "5",
        ])
        .output()
        .expect("run lance sql");
    assert!(
        cli_sql.status.success(),
        "lance sql failed: {}",
        String::from_utf8_lossy(&cli_sql.stderr)
    );
    let cli_sql_rows: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&cli_sql.stdout)).unwrap();
    assert!(!cli_sql_rows.as_array().unwrap().is_empty());

    let cli_sql_mut = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args([
            "lance",
            "sql",
            &lance_uri,
            "--query",
            &format!("DELETE FROM {table}"),
        ])
        .output()
        .expect("run lance sql mutation");
    assert!(!cli_sql_mut.status.success());
}
