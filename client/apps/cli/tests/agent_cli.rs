use sqlly_core::{
    ConnectionEnvironment, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};
use sqlly_testkit::golden::GoldenTest;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_sqlly-cli"))
}

fn run(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    let output = cmd.output().expect("spawn sqlly-cli");
    let status = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (status, stdout, stderr)
}

fn normalize_help(text: &str) -> String {
    // On Windows the invoked binary is `sqlly-cli.exe`, so clap prints that in
    // the usage line; strip the suffix so the snapshot stays platform-neutral.
    text.replace("sqlly-cli.exe", "sqlly-cli")
        .lines()
        .map(|line| {
            if line.starts_with("sqlly ") && line.contains(char::is_numeric) {
                "sqlly <VERSION>".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_store(path: &Path, profiles: &[ConnectionProfile]) {
    let json = serde_json::json!({
        "version": 1,
        "profiles": profiles,
    });
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
}

fn sqlite_profile(name: &str, path: &Path, env: ConnectionEnvironment) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        name,
        path.to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.name = name.to_string();
    profile.database_type = DatabaseType::Sqlite;
    profile.environment = env;
    profile
}

fn seed_sqlite_db(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE t(a INTEGER, b TEXT);
         INSERT INTO t VALUES (1, NULL), (2, 'héllo');",
    )
    .unwrap();
}

#[test]
fn help_matches_snapshot() {
    let (_, stdout, _) = run(&["--help"], &[]);
    let normalized = normalize_help(&stdout);
    let snapshot = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/help.txt");
    if std::env::var("UPDATE_SNAPSHOTS").as_deref() == Ok("1") {
        GoldenTest::update(&snapshot, &normalized).unwrap();
    }
    assert!(
        GoldenTest::compare(&normalized, &snapshot).unwrap(),
        "help text changed; run UPDATE_SNAPSHOTS=1 cargo test -p sqlly-cli --locked --test agent_cli help_matches_snapshot"
    );
}

#[test]
fn usage_error_exits_2() {
    let (status, _, _) = run(&["query"], &[]);
    assert_eq!(status, 2);
}

#[test]
fn unknown_connection_exits_1_with_json_envelope() {
    let store = std::env::temp_dir().join(format!(
        "sqlly-agent-store-{}-{}.json",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    write_store(&store, &[]);
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    let (status, stdout, _) = run(&["--json", "query", "nope", "--sql", "select 1"], &env);
    let _ = fs::remove_file(store);
    assert_eq!(status, 1);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "not_found");
}

// https://github.com/HeidiSQL/HeidiSQL/issues/2162
#[test]
fn command_line_connection_parameters_never_save_a_connection() {
    let dir = std::env::temp_dir().join(format!("sqlly-adhoc-{}", uuid::Uuid::new_v4()));
    let store = dir.join("connections.json");
    write_store(&store, &[]);
    let before = fs::read_to_string(&store).unwrap();
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    let adhoc = [
        "--server",
        "127.0.0.1",
        "--port",
        "1",
        "--username",
        "sa",
        "--password",
        "pw",
    ];
    for command in ["profile", "test-connection"] {
        let mut args = vec![command];
        args.extend_from_slice(&adhoc);
        let (status, _, stderr) = run(&args, &env);
        assert_ne!(status, 2, "{command} must parse its arguments: {stderr}");
    }
    let after = fs::read_to_string(&store).unwrap();
    let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(after, before, "the connection store must be untouched");
    assert_eq!(
        entries.len(),
        1,
        "no other file is written beside the store"
    );
}

#[test]
fn write_without_allow_writes_exits_3() {
    let dir = std::env::temp_dir().join(format!("sqlly-agent-policy-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dev.sqlite");
    seed_sqlite_db(&db);
    let store = dir.join("connections.json");
    write_store(
        &store,
        &[sqlite_profile("dev", &db, ConnectionEnvironment::Dev)],
    );
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    let (status, stdout, _) = run(&["--json", "query", "dev", "--sql", "delete from t"], &env);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(status, 3);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["error"]["code"], "policy_refused");
}

#[test]
fn write_on_production_refused_even_with_allow_writes() {
    let dir = std::env::temp_dir().join(format!("sqlly-agent-prod-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("prod.sqlite");
    seed_sqlite_db(&db);
    let store = dir.join("connections.json");
    write_store(
        &store,
        &[sqlite_profile(
            "dev",
            &db,
            ConnectionEnvironment::Production,
        )],
    );
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    let (status, stdout, _) = run(
        &[
            "--json",
            "query",
            "dev",
            "--sql",
            "delete from t",
            "--allow-writes",
        ],
        &env,
    );
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(status, 3);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["error"]["code"], "policy_refused");
}

#[test]
fn select_on_sqlite_returns_rows_in_each_format() {
    let dir = std::env::temp_dir().join(format!("sqlly-agent-formats-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dev.sqlite");
    seed_sqlite_db(&db);
    let store = dir.join("connections.json");
    write_store(
        &store,
        &[sqlite_profile("dev", &db, ConnectionEnvironment::Dev)],
    );
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];

    for format in ["table", "csv", "json", "jsonl", "md"] {
        let (status, stdout, _) = run(
            &[
                "query",
                "dev",
                "--sql",
                "select * from t order by a",
                "--format",
                format,
            ],
            &env,
        );
        assert_eq!(status, 0, "format {format} failed");
        match format {
            "table" => {
                assert!(stdout.contains("NULL"));
                assert!(stdout.contains("héllo"));
            }
            "csv" => assert!(stdout.contains("1,")),
            "json" => {
                let value: serde_json::Value = serde_json::from_str(
                    stdout
                        .lines()
                        .find(|l| l.trim_start().starts_with('{'))
                        .unwrap_or(stdout.trim()),
                )
                .unwrap_or_else(|_| serde_json::from_str(stdout.trim()).expect("json output"));
                let rows = &value["result_sets"][0]["rows"];
                assert_eq!(rows[0][1], serde_json::Value::Null);
            }
            "jsonl" => assert_eq!(stdout.lines().filter(|l| !l.is_empty()).count(), 2),
            "md" => assert!(stdout.lines().any(|l| l.starts_with('|'))),
            _ => {}
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

/// `sqlly query` writes values out, so a 20 KiB cell reaches stdout whole —
/// streamed (csv) and enveloped (json) alike — with no truncation warning.
#[test]
fn query_writes_a_20_kib_cell_whole() {
    let dir = std::env::temp_dir().join(format!("sqlly-agent-bigcell-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dev.sqlite");
    seed_sqlite_db(&db);
    let store = dir.join("connections.json");
    write_store(
        &store,
        &[sqlite_profile("dev", &db, ConnectionEnvironment::Dev)],
    );
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    let sql = "select replace(hex(zeroblob(10240)), '00', 'ab') as body";
    let whole = "ab".repeat(10 * 1024);
    for format in ["csv", "json"] {
        let (status, stdout, stderr) =
            run(&["query", "dev", "--sql", sql, "--format", format], &env);
        assert_eq!(status, 0, "format {format} failed: {stderr}");
        assert!(stdout.contains(&whole), "format {format}: the cell was cut");
        assert!(!stderr.contains("cut to an 8 KiB preview"), "{stderr}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn legacy_commands_still_run_but_hidden() {
    let (status, stdout, _) = run(&["templates", "list"], &[]);
    assert_eq!(status, 0);
    assert!(!stdout.is_empty());
    let (help_status, help_stdout, _) = run(&["--help"], &[]);
    assert_eq!(help_status, 0);
    assert!(!help_stdout.contains("templates"));
}

/// A store with one SQLite connection, for commands that are refused before
/// they reach a server.
fn sqlite_store(tag: &str, environment: ConnectionEnvironment) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("sqlly-agent-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dev.sqlite");
    seed_sqlite_db(&db);
    let store = dir.join("connections.json");
    write_store(&store, &[sqlite_profile("dev", &db, environment)]);
    let store_path = store.to_string_lossy().to_string();
    (dir, store_path)
}

#[test]
fn dacpac_publish_and_bacpac_import_are_refused_on_production() {
    let (dir, store) = sqlite_store("dacpac-prod", ConnectionEnvironment::Production);
    let env = [("SQLLY_CONNECTIONS_FILE", store.as_str())];
    let package = dir.join("app.dacpac");
    let package = package.to_string_lossy();
    for args in [
        vec![
            "--json",
            "dacpac",
            "publish",
            &package,
            "--connection",
            "dev",
            "--database",
            "Shop",
        ],
        vec![
            "--json",
            "bacpac",
            "import",
            &package,
            "--connection",
            "dev",
            "--database",
            "Shop",
        ],
    ] {
        let (status, stdout, _) = run(&args, &env);
        assert_eq!(status, 3, "{args:?}: {stdout}");
        let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(value["error"]["code"], "policy_refused");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A connection to a file reads that file only, whatever `--database` says.
#[test]
fn a_command_does_not_open_another_file() {
    let (dir, store) = sqlite_store("other-file", ConnectionEnvironment::Dev);
    let env = [("SQLLY_CONNECTIONS_FILE", store.as_str())];
    let other = dir.join("other.sqlite");
    seed_sqlite_db(&other);
    let ask = |database: &str| {
        let sql = "SELECT a FROM t";
        let args = [
            "--json",
            "query",
            "dev",
            "--database",
            database,
            "--sql",
            sql,
        ];
        run(&args, &env)
    };
    let (status, stdout, _) = ask(other.to_str().unwrap());
    assert_eq!(status, 3, "{stdout}");
    assert!(stdout.contains("cannot name another"), "{stdout}");
    for name in ["main", "  "] {
        let (status, stdout, stderr) = ask(name);
        assert_eq!(status, 0, "{name:?}: {stdout} {stderr}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dacpac_bad_parameters_are_usage_errors() {
    let (dir, store) = sqlite_store("dacpac-usage", ConnectionEnvironment::Dev);
    let env = [("SQLLY_CONNECTIONS_FILE", store.as_str())];
    // An option DacFx publish profiles do not have.
    let (status, stdout, _) = run(
        &[
            "--json",
            "dacpac",
            "publish",
            "app.dacpac",
            "--connection",
            "dev",
            "--database",
            "Shop",
            "--option",
            "DropEverything=true",
        ],
        &env,
    );
    assert_eq!(status, 2, "{stdout}");
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("DropObjectsNotInSource")
    );
    // Compare needs a target.
    let (status, _, _) = run(&["--json", "dacpac", "compare", "app.dacpac"], &env);
    assert_eq!(status, 2);
    // --connection and --target-package exclude each other.
    let (status, _, _) = run(
        &[
            "dacpac",
            "compare",
            "a.dacpac",
            "--connection",
            "dev",
            "--target-package",
            "b.dacpac",
        ],
        &env,
    );
    assert_eq!(status, 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_file_sqlcmd_needs_sql_server_and_variables_need_sqlcmd() {
    let (dir, store) = sqlite_store("sqlcmd", ConnectionEnvironment::Dev);
    let env = [("SQLLY_CONNECTIONS_FILE", store.as_str())];
    let script = dir.join("s.sql");
    fs::write(&script, ":setvar T t\nSELECT * FROM $(T)\n").unwrap();
    let script = script.to_string_lossy();
    let (status, stdout, _) = run(
        &["--json", "run-file", "dev", "--file", &script, "--sqlcmd"],
        &env,
    );
    assert_eq!(status, 2, "{stdout}");
    let (status, _, stderr) = run(
        &["run-file", "dev", "--file", &script, "--var", "T=t"],
        &env,
    );
    assert_eq!(status, 2, "{stderr}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn publish_profiles_round_trip_without_secrets() {
    let dir = std::env::temp_dir().join(format!("sqlly-agent-profiles-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let folder = dir.to_string_lossy().to_string();
    let env = [("SQLLY_PUBLISH_PROFILES_DIR", folder.as_str())];
    let (status, stdout, _) = run(
        &[
            "--json",
            "dacpac",
            "profiles",
            "save",
            "Nightly",
            "--database",
            "Shop",
            "--option",
            "DropObjectsNotInSource=true",
            "--var",
            "Env=Test",
            "--var",
            "ApiPassword=hunter2",
        ],
        &env,
    );
    assert_eq!(status, 0, "{stdout}");
    let saved: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(saved["data"]["withheldVariables"][0], "ApiPassword");
    let xml = fs::read_to_string(dir.join("Nightly.publish.xml")).unwrap();
    assert!(!xml.contains("hunter2"));

    // Saving again needs --replace.
    let (status, _, _) = run(&["dacpac", "profiles", "save", "Nightly"], &env);
    assert_eq!(status, 1);

    let (status, stdout, _) = run(&["--json", "dacpac", "profiles", "show", "Nightly"], &env);
    assert_eq!(status, 0, "{stdout}");
    let shown: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(shown["data"]["database"], "Shop");
    assert_eq!(shown["data"]["options"]["DropObjectsNotInSource"], true);
    assert_eq!(shown["data"]["variables"]["Env"], "Test");

    let (status, stdout, _) = run(&["--json", "dacpac", "profiles", "list"], &env);
    assert_eq!(status, 0);
    assert!(stdout.contains("Nightly"));

    // Deleting needs --yes.
    let (status, _, _) = run(&["dacpac", "profiles", "delete", "Nightly"], &env);
    assert_eq!(status, 2);
    let (status, _, _) = run(&["dacpac", "profiles", "delete", "Nightly", "--yes"], &env);
    assert_eq!(status, 0);
    assert!(!dir.join("Nightly.publish.xml").exists());
    let _ = fs::remove_dir_all(&dir);
}

/// DDL commits at once, so "rolled back" would not be true of it.
#[test]
fn plsql_debug_refuses_ddl_before_connecting() {
    for program in ["DROP TABLE t", "/* x */ truncate table t", "GRANT DBA TO x"] {
        let (status, stdout, stderr) = run(&["plsql-debug", "ora", "--run", program], &[]);
        assert_eq!(status, 2, "{program}: {stdout}{stderr}");
        assert!(stderr.contains("commits at once"), "{program}: {stderr}");
    }
}

/// `--allow-writes` and `--compile-debug` do not lift a connection's own
/// protection. The refusal comes before anything connects.
#[test]
fn plsql_debug_honours_the_connections_own_protection() {
    let dir = std::env::temp_dir().join(format!("sqlly-plsql-own-{}", uuid::Uuid::new_v4()));
    let store = dir.join("connections.json");
    write_store(
        &store,
        &[sqlite_profile(
            "ora",
            &dir.join("unused"),
            ConnectionEnvironment::Dev,
        )],
    );
    let base: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    for (flag, message) in [
        ("block_all_but_select", "SELECT-only"),
        ("auto_wrap_rollback", "SELECT-only"),
        ("production_override", "production"),
    ] {
        let mut file = base.clone();
        let profile = &mut file["profiles"][0];
        profile["database_type"] =
            serde_json::to_value(sqlly_lang::sqlmodel::DatabaseType::Oracle).unwrap();
        profile["server"] = "127.0.0.1".into();
        profile["port"] = 1.into();
        for own in ["block_all_but_select", "auto_wrap_rollback"] {
            profile[own] = false.into();
        }
        profile[flag] = true.into();
        fs::write(&store, file.to_string()).unwrap();
        let (status, stdout, stderr) = run(
            &[
                "--json",
                "plsql-debug",
                "ora",
                "--allow-writes",
                "--compile-debug",
                "--break",
                "APP.PKG:3",
                "--run",
                "BEGIN app.pkg.run; END;",
            ],
            &env,
        );
        assert_eq!(status, 3, "{flag}: {stdout}{stderr}");
        let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(value["error"]["code"], "policy_refused", "{flag}");
        assert!(stdout.contains(message), "{flag}: {stdout}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Protection set on a project covers its connections, whatever their own
/// flags say. The refusal comes before anything connects.
#[test]
fn plsql_debug_honours_what_a_project_hands_down() {
    let dir = std::env::temp_dir().join(format!("sqlly-plsql-debug-{}", uuid::Uuid::new_v4()));
    let store = dir.join("connections.json");
    write_store(
        &store,
        &[sqlite_profile(
            "ora",
            &dir.join("unused"),
            ConnectionEnvironment::Dev,
        )],
    );
    let base: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    for flag in [
        "is_production",
        "only_allow_select",
        "use_outer_transaction_rollback_scope",
    ] {
        let mut file = base.clone();
        let profile = &mut file["profiles"][0];
        profile["database_type"] =
            serde_json::to_value(sqlly_lang::sqlmodel::DatabaseType::Oracle).unwrap();
        profile["server"] = "127.0.0.1".into();
        profile["port"] = 1.into();
        profile["project"] = "Billing".into();
        file["projects"] = serde_json::json!([{ "name": "Billing", "safety": { flag: true } }]);
        fs::write(&store, file.to_string()).unwrap();
        let (status, stdout, stderr) = run(
            &[
                "--json",
                "plsql-debug",
                "ora",
                "--allow-writes",
                "--run",
                "BEGIN NULL; END;",
            ],
            &env,
        );
        assert_eq!(status, 3, "{flag}: {stdout}{stderr}");
        let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(value["error"]["code"], "policy_refused", "{flag}");
        assert!(!stdout.contains("--allow-writes"), "{flag}: {stdout}");
        // Without protection, what is missing is the flag.
        file["projects"] = serde_json::json!([]);
        fs::write(&store, file.to_string()).unwrap();
        let (status, stdout, _) = run(
            &["--json", "plsql-debug", "ora", "--run", "BEGIN NULL; END;"],
            &env,
        );
        assert_eq!(status, 3, "{stdout}");
        assert!(stdout.contains("--allow-writes"), "{stdout}");
        assert!(stdout.contains("autonomous transaction"), "{stdout}");
    }
    let _ = fs::remove_dir_all(&dir);
}
