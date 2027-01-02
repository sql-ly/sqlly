mod own_audit_folder;

use sqlly_core::{
    ConnectionEnvironment, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};
use std::path::PathBuf;
use std::process::Command;

/// Runs against a store with one Kusto connection to a port nothing listens
/// on, so a command that got past its checks fails with exit code 1.
fn run(environment: ConnectionEnvironment, args: &[&str]) -> (i32, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("connections.json");
    let mut profile = ConnectionProfile::sql_login(
        "adx",
        "https://127.0.0.1:1",
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Kusto;
    profile.database = Some("Telemetry".to_string());
    profile.environment = environment;
    let json = serde_json::json!({ "version": 1, "profiles": [profile] });
    std::fs::write(&store, json.to_string()).unwrap();
    std::fs::write(
        dir.path().join("change.kql"),
        "T | count\n\n.drop table T\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("cancel.kql"), ".cancel query 'x'\n").unwrap();
    let output = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_sqlly-cli")))
        .arg("--json")
        .arg("kusto")
        .args(args)
        .current_dir(dir.path())
        .env("SQLLY_CONNECTIONS_FILE", &store)
        .env("HOME", dir.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let answer = serde_json::from_str(text.trim()).unwrap_or(serde_json::Value::Null);
    (output.status.code().unwrap_or(-1), answer)
}

#[test]
fn a_query_that_is_not_a_plain_read_is_refused_before_it_is_sent() {
    for kql in [
        ".drop table T",
        ".set-or-append T <| T | take 1",
        "evaluate http_request('https://example.com')",
        "externaldata(a:string)['https://example.com/a.csv']",
        "cluster('other').database('db').T",
        "database('Other').T | take 1",
    ] {
        let (status, answer) = run(ConnectionEnvironment::Dev, &["query", "adx", "--kql", kql]);
        assert_eq!(status, 3, "{kql}: {answer}");
        assert_eq!(answer["error"]["code"], "policy_refused", "{kql}");
    }
}

#[test]
fn a_script_with_a_change_in_it_runs_nothing_without_permission() {
    let (status, answer) = run(ConnectionEnvironment::Dev, &["script", "adx", "change.kql"]);
    assert_eq!(status, 3, "{answer}");
    let (status, answer) = run(
        ConnectionEnvironment::Production,
        &["script", "adx", "change.kql", "--allow-writes"],
    );
    assert_eq!(status, 3, "{answer}");
    let (status, answer) = run(
        ConnectionEnvironment::Production,
        &["script", "adx", "change.kql", "--dry-run"],
    );
    assert_eq!(status, 0, "{answer}");
    assert_eq!(answer["data"]["blocks"][0]["writes"], false);
    assert_eq!(answer["data"]["blocks"][1]["writes"], true);
    assert_eq!(answer["data"]["blocks"][1]["line"], 3);
    let (status, answer) = run(
        ConnectionEnvironment::Dev,
        &["script", "adx", "cancel.kql", "--dry-run"],
    );
    assert_eq!(status, 0, "{answer}");
    assert_eq!(answer["data"]["blocks"][0]["writes"], true);
}

#[test]
fn format_check_has_its_own_exit_code() {
    let args = ["format", "--check", "--kql", "T|take 1"];
    let (status, answer) = run(ConnectionEnvironment::Dev, &args);
    assert_eq!(status, 4, "{answer}");
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["data"]["changed"], true);
}
