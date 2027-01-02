mod own_audit_folder;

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

/// The provisioned connections of whoever runs the tests must not take part. Changing HOME or
/// APPDATA is no way to do that: on Windows it does not move the folder they are in.
fn without_own_connections(cmd: &mut Command) {
    use sqlly_core::provisioning::{CONNECTION_ENV_PREFIX, PROVISIONED_FILE_ENV};
    let none = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/no-connections.json");
    cmd.env(PROVISIONED_FILE_ENV, none);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with(CONNECTION_ENV_PREFIX) {
            cmd.env_remove(key);
        }
    }
}

fn run(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    without_own_connections(&mut cmd);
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
    if sqlly_core::release::everything_on() {
        return;
    }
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

/// On Windows the environment does not move the folder the marker is in.
#[cfg(unix)]
#[test]
fn an_unfinished_reset_refuses_to_save_and_still_reads() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().to_string_lossy().to_string();
    let data = if cfg!(target_os = "macos") {
        home.path().join("Library/Application Support")
    } else {
        home.path().join("data")
    };
    let data_path = data.to_string_lossy().to_string();
    let env = [
        ("HOME", home_path.as_str()),
        ("XDG_DATA_HOME", data_path.as_str()),
        ("XDG_CONFIG_HOME", data_path.as_str()),
        ("SQLLY_REPORT_SERVERS_DIR", ""),
    ];
    fs::create_dir_all(&data).unwrap();
    let marker = data.join(".sqlly-reset-pending");
    fs::write(&marker, "reset pending").unwrap();

    let remove = ["--json", "ssrs", "servers", "remove", "none"];
    let (status, stdout, _) = run(&remove, &env);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(status, 1);
    assert_eq!(value["error"]["code"], "reset_pending");

    let (status, stdout, stderr) = run(&["mcp"], &env);
    assert_eq!((status, stdout.as_str()), (1, ""));
    assert!(stderr.contains("Clear all data"), "{stderr}");

    let (status, _, stderr) = run(&["ssrs", "servers", "list"], &env);
    assert_eq!(status, 0, "{stderr}");
    assert_eq!(fs::read(&marker).unwrap(), b"reset pending");

    // What a finished cleanup leaves when it could not remove the marker.
    fs::write(&marker, "reset done").unwrap();
    let (_, stdout, _) = run(&remove, &env);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["error"]["code"], "usage");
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

/// A client, project or environment that allows SELECT only hands that to its
/// connections: nothing is written to them, and reading works as before.
#[test]
fn an_inherited_select_only_rule_stops_every_write() {
    let on = serde_json::json!({ "only_allow_select": true });
    for rule in ["none", "clients", "projects", "environments"] {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let (kept, open) = (dir.path().join("kept.db"), dir.path().join("open.db"));
        seed_sqlite_db(&kept);
        seed_sqlite_db(&open);
        let mut guarded = sqlite_profile("guarded", &kept, ConnectionEnvironment::Staging);
        guarded.client = Some("Acme".into());
        guarded.project = Some("Acme".into());
        let mut store = serde_json::json!({
            "version": 1,
            "profiles": [guarded, sqlite_profile("open", &open, ConnectionEnvironment::Dev)],
        });
        let name = if rule == "environments" {
            "Staging"
        } else {
            "Acme"
        };
        if rule != "none" {
            let id = uuid::Uuid::new_v4();
            store[rule] = serde_json::json!([{ "id": id, "name": name, "safety": on }]);
        }
        fs::write(path("connections.json"), store.to_string()).unwrap();
        fs::write(path("add.sql"), "INSERT INTO t VALUES (3, 'x');").unwrap();
        fs::write(path("read.sql"), "SELECT a FROM t;").unwrap();
        fs::write(path("shop.dump"), "PGDMP").unwrap();
        let file = path("connections.json");
        let env = [("SQLLY_CONNECTIONS_FILE", file.as_str())];
        let rows = |db: &Path, table: &str| -> i64 {
            let conn = rusqlite::Connection::open(db).unwrap();
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        let transfer = |from: &str, to: &str| {
            let args = ["transfer", from, "--target-profile", to];
            let what = ["--mode", "append", "--table", "main.t"];
            run(&[&args[..], &what[..]].concat(), &env)
        };
        let guarded = rule != "none";
        let named = |(status, stdout, stderr): (i32, String, String), code: i32| {
            let said = format!("{stdout}{stderr}");
            let refused = said.contains("SELECT only") && said.contains("client, project or");
            assert_eq!(refused, guarded, "{rule}: {said}");
            assert!(!guarded || status == code, "{rule}: {status} {said}");
        };

        let (add, read) = (path("add.sql"), path("read.sql"));
        named(run(&["run-file", "guarded", "--file", &add], &env), 1);
        assert_eq!(rows(&kept, "t"), if guarded { 2 } else { 3 }, "{rule}");
        let delete = ["--sql", "DELETE FROM t WHERE a = 3", "--allow-writes"];
        named(run(&[&["query", "guarded"], &delete[..]].concat(), &env), 3);
        assert_eq!(rows(&kept, "t"), 2, "{rule}");
        named(transfer("open", "guarded"), 3);
        assert_eq!(rows(&kept, "t"), if guarded { 2 } else { 4 }, "{rule}");
        let dump = path("shop.dump");
        named(run(&["restore-file", "guarded", "main", &dump], &env), 3);
        let import = ["bacpac", "import", &dump, "--connection", "guarded"];
        let import = [&import[..], &["--database", "Shop"]].concat();
        named(run(&import, &env), 3);

        for args in [
            vec!["run-file", "guarded", "--file", &read],
            vec!["query", "guarded", "--sql", "SELECT a FROM t"],
            vec![
                "query",
                "guarded",
                "--sql",
                "SELECT a FROM t",
                "--allow-writes",
            ],
            vec!["dump-database", "guarded", "main", &path("out.sql")],
        ] {
            let (status, stdout, stderr) = run(&args, &env);
            assert_eq!(status, 0, "{rule} {args:?}: {stdout}{stderr}");
        }
        let (status, stdout, stderr) = transfer("guarded", "open");
        assert_eq!(status, 0, "{rule}: {stdout}{stderr}");
        assert!(rows(&open, "t") > 2, "{rule}");
    }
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

/// Through a tunnel or a relay, an address is another server than without one.
#[test]
fn access_review_goes_through_the_tunnel_or_not_at_all() {
    use sqlly_core::connection::{ConnectionRoute, TunnelProfile};
    let dir = std::env::temp_dir().join(format!("sqlly-review-{}", uuid::Uuid::new_v4()));
    let store = dir.join("connections.json");
    let tunnel = uuid::Uuid::new_v4();
    let connection = |name: &str| {
        let mut p = sqlite_profile(name, Path::new("127.0.0.1"), ConnectionEnvironment::Local);
        p.database_type = DatabaseType::Postgres;
        p.port = 1;
        p
    };
    let mut good = connection("good");
    good.tunnel_profile = Some(tunnel);
    let mut lost = connection("lost");
    lost.tunnel_profile = Some(uuid::Uuid::new_v4());
    let mut relayed = connection("relayed");
    relayed.route = ConnectionRoute::ViaRelay {
        relay_device_id: "device".to_string(),
        pair_id: "pair".to_string(),
        relay_hint: None,
    };
    let chain = serde_json::from_value(serde_json::json!({
        "ssh": {
            "target": { "host": "127.0.0.1", "port": 1, "username": "u", "auth": "Agent" },
        },
    }))
    .expect("tunnel shape");
    let tunnels = vec![TunnelProfile {
        id: tunnel,
        name: "bastion".to_string(),
        chain,
    }];
    fs::create_dir_all(&dir).unwrap();
    let json = serde_json::json!({
        "version": 1, "profiles": [good, lost, relayed], "tunnel_profiles": tunnels,
    });
    fs::write(&store, json.to_string()).unwrap();
    let store = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store.as_str())];
    let collect = |name: &str| {
        let output = dir.join(format!("{name}.json"));
        let path = output.to_string_lossy().to_string();
        let args = [
            "access-review",
            "collect",
            "--connection",
            name,
            "--name",
            "Q4",
            "--output",
            &path,
        ];
        let (status, _, stderr) = run(&args, &env);
        (status, fs::read_to_string(&output).ok(), stderr)
    };
    let results = (collect("lost"), collect("relayed"), collect("good"));
    let _ = fs::remove_dir_all(&dir);
    for (status, written, stderr) in [&results.0, &results.1] {
        assert_eq!(*status, 2, "{stderr}");
        assert!(written.is_none());
    }
    let (status, written, stderr) = results.2;
    assert_eq!(status, 5, "{stderr}");
    let written = written.expect("a review that says what failed");
    assert!(written.contains("127.0.0.1:1 via ssh 127.0.0.1:1"));
}

/// A password that would cross the network readable is said before it does,
/// and never in the output a script reads.
#[test]
fn a_readable_analysis_services_password_is_warned_about() {
    let dir = std::env::temp_dir().join(format!("sqlly-dax-plain-{}", uuid::Uuid::new_v4()));
    let store = dir.join("connections.json");
    let model = |name: &str, server: &str| {
        let mut profile = ConnectionProfile::sql_login(
            name,
            server,
            "ann",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = sqlly_core::DatabaseType::AnalysisServices;
        profile.database = Some("Sales".into());
        profile
    };
    // `.invalid` never resolves, and nothing listens on port 1.
    write_store(
        &store,
        &[
            model("plain", "http://bi.invalid/olap/msmdpump.dll"),
            model("local", "http://127.0.0.1:1/olap/msmdpump.dll"),
        ],
    );
    let store_path = store.to_string_lossy().to_string();
    let env = [("SQLLY_CONNECTIONS_FILE", store_path.as_str())];
    let warned = |name: &str| {
        let (_, stdout, stderr) = run(&["--json", "query", name, "--sql", "EVALUATE A"], &env);
        assert!(!stdout.contains("not encrypted"), "{stdout}");
        stderr.matches("not encrypted").count()
    };
    let counts = ["plain", "local"].map(warned);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(counts, [1, 0]);
}

/// A connection from the environment that would show more than it names is
/// not used at all.
#[test]
fn a_misspelled_role_in_the_environment_is_refused() {
    let dir = std::env::temp_dir().join(format!("sqlly-dax-role-{}", uuid::Uuid::new_v4()));
    let store = dir.join("connections.json");
    write_store(&store, &[]);
    let store_path = store.to_string_lossy().to_string();
    for (option, says) in [
        ("Role=West", "did you mean Roles=?"),
        ("CustomData=ann", "CustomData="),
    ] {
        let model = format!(
            "Data Source=http://127.0.0.1:1/olap/msmdpump.dll;Initial Catalog=M;User ID=u;Password=hunter2;{option}"
        );
        let (code, stdout, stderr) = run(
            &["query", "BI", "--sql", "EVALUATE A"],
            &[
                ("SQLLY_CONNECTIONS_FILE", store_path.as_str()),
                ("SQLLY_CONNECTION_BI", model.as_str()),
            ],
        );
        assert_ne!(code, 0, "{stdout}");
        assert!(stderr.contains(says), "{stderr}");
        assert!(
            !stderr.contains("cannot reach"),
            "nothing was contacted: {stderr}"
        );
        assert!(!stderr.contains("hunter2"), "{stderr}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A saved "always roll back", on the connection or handed down to it.
struct RollbackStore {
    dir: tempfile::TempDir,
    file: String,
}

impl RollbackStore {
    fn new(rule: &str, database_type: DatabaseType) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.db");
        seed_sqlite_db(&db);
        let mut profile = sqlite_profile("shop", &db, ConnectionEnvironment::Staging);
        profile.database_type = database_type;
        if database_type != DatabaseType::Sqlite {
            profile.server = "127.0.0.1".into();
            profile.port = 1;
        }
        profile.client = Some("Acme".into());
        profile.project = Some("Acme".into());
        profile.auto_wrap_rollback = rule == "own";
        let mut store = serde_json::json!({ "version": 1, "profiles": [profile] });
        if ["clients", "projects", "environments"].contains(&rule) {
            let name = if rule == "environments" {
                "Staging"
            } else {
                "Acme"
            };
            let safety = serde_json::json!({ "use_outer_transaction_rollback_scope": true });
            let id = uuid::Uuid::new_v4();
            store[rule] = serde_json::json!([{ "id": id, "name": name, "safety": safety }]);
        }
        let file = dir.path().join("connections.json");
        fs::write(&file, store.to_string()).unwrap();
        let file = file.to_string_lossy().into_owned();
        Self { dir, file }
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        run(args, &[("SQLLY_CONNECTIONS_FILE", self.file.as_str())])
    }

    fn run_file(&self, sql: &str, more: &[&str]) -> (i32, String, String) {
        let script = self.dir.path().join("script.sql");
        fs::write(&script, sql).unwrap();
        let script = script.to_string_lossy().into_owned();
        self.run(&[&["--json", "run-file", "shop", "--file", &script], more].concat())
    }

    /// The rows of `t`: how many, and the sum of `a`.
    fn rows(&self) -> (i64, i64) {
        let conn = rusqlite::Connection::open(self.dir.path().join("shop.db")).unwrap();
        conn.query_row("SELECT count(*), sum(a) FROM t", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
    }
}

fn json_of(stdout: &str) -> serde_json::Value {
    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| panic!("{error}: {stdout}"))
}

const ROLLBACK_NOTE: &str = "\"always roll back\"";

/// "Always roll back" counts for `query --allow-writes` the same way from the
/// connection, its client, its project or its environment.
#[test]
fn query_follows_always_roll_back_from_every_level() {
    let update = "UPDATE t SET a = a + 10";
    for rule in ["none", "clients", "projects", "environments", "own"] {
        let on = rule != "none";
        let whole: &[&str] = &["--json"];
        let streamed: &[&str] = &["--format", "csv"];
        for format in [whole, streamed] {
            let store = RollbackStore::new(rule, DatabaseType::Sqlite);
            let saved = fs::read(&store.file).unwrap();
            let query = |sql: &str| {
                let args = ["query", "shop", "--sql", sql, "--allow-writes"];
                store.run(&[&args[..], format].concat())
            };
            let (status, stdout, stderr) = query(update);
            assert_eq!(status, 0, "{rule} {format:?}: {stdout}{stderr}");
            assert_eq!(store.rows(), if on { (2, 3) } else { (2, 23) }, "{rule}");
            assert_eq!(stderr.contains(ROLLBACK_NOTE), on, "{rule}: {stderr}");
            assert!(!stdout.contains(ROLLBACK_NOTE), "{rule}: {stdout}");

            let (status, stdout, stderr) = query("SELECT count(*) AS n FROM t");
            assert_eq!(status, 0, "{rule} {format:?}: {stdout}{stderr}");
            assert_eq!(stderr.contains(ROLLBACK_NOTE), on, "{rule}: {stderr}");

            let before = store.rows();
            let (status, stdout, stderr) = query("DELETE FROM t; COMMIT");
            assert_ne!(status, 0, "{rule} {format:?}: {stdout}{stderr}");
            if on {
                assert_eq!(store.rows(), before, "{rule}");
                let said = format!("{stdout}{stderr}");
                assert!(said.contains("contains COMMIT"), "{rule}: {said}");
            }
            assert_eq!(fs::read(&store.file).unwrap(), saved, "{rule}");
        }
    }
}

/// `run-file` rolls every statement back by itself under the rule, whichever
/// level it is set on.
#[test]
fn run_file_follows_always_roll_back_from_every_level() {
    for rule in ["none", "clients", "projects", "environments", "own"] {
        let on = rule != "none";
        let store = RollbackStore::new(rule, DatabaseType::Sqlite);
        let saved = fs::read(&store.file).unwrap();
        let rows = |changed| if on { (2, 3) } else { changed };

        let (status, stdout, stderr) = store.run_file("UPDATE t SET a = a + 10;", &[]);
        assert_eq!(status, 0, "{rule}: {stdout}{stderr}");
        assert_eq!(json_of(&stdout)["data"]["units_done"], 1, "{rule}");
        assert_eq!(store.rows(), rows((2, 23)), "{rule}");
        assert_eq!(stderr.contains(ROLLBACK_NOTE), on, "{rule}: {stderr}");
        assert!(!stdout.contains(ROLLBACK_NOTE), "{rule}: {stdout}");

        let (status, stdout, stderr) = store.run_file("SELECT a FROM t;", &[]);
        assert_eq!(status, 0, "{rule}: {stdout}{stderr}");

        // After a failed statement SQLite's transaction stays open until the
        // run ends: a good one after it fails under the rule, and is not kept.
        let script = "INSERT INTO nowhere VALUES (1);\nINSERT INTO t VALUES (7, 'x');";
        let (status, stdout, stderr) = store.run_file(script, &["--on-error", "continue"]);
        assert_eq!(status, 1, "{rule}: {stdout}{stderr}");
        let data = &json_of(&stdout)["data"];
        let failed = if on { 2 } else { 1 };
        assert_eq!(data["units_failed"], failed, "{rule}: {stdout}");
        assert_eq!(data["units_done"], 2 - failed, "{rule}: {stdout}");
        assert_eq!(store.rows(), rows((3, 30)), "{rule}");

        let script = "CREATE TABLE later(a INTEGER);\nINSERT INTO later VALUES (1);";
        let (status, stdout, stderr) = store.run_file(script, &[]);
        assert_eq!(status, i32::from(on), "{rule}: {stdout}{stderr}");
        assert_eq!(
            json_of(&stdout)["data"]["units_done"],
            if on { 1 } else { 2 }
        );

        if on {
            let script = "INSERT INTO t VALUES (8, 'y');\nCOMMIT;";
            let (status, stdout, stderr) = store.run_file(script, &["--on-error", "continue"]);
            assert_eq!(status, 1, "{rule}: {stdout}{stderr}");
            assert_eq!(json_of(&stdout)["data"]["units_failed"], 1, "{rule}");
            assert!(stdout.contains("contains COMMIT"), "{rule}: {stdout}");
            assert_eq!(store.rows(), (2, 3), "{rule}");
        }

        let single = ["--transaction", "single"];
        let (status, stdout, stderr) = store.run_file("DELETE FROM t;", &single);
        assert_eq!(status != 0, on, "{rule}: {stdout}{stderr}");
        let said = format!("{stdout}{stderr}");
        assert_eq!(said.contains("rolls back every statement"), on, "{said}");
        assert_eq!(fs::read(&store.file).unwrap(), saved, "{rule}");
    }
}

/// An inherited rule gives what the connection's own gives: exit code, output
/// and data afterwards.
#[test]
fn an_inherited_always_roll_back_does_what_the_own_rule_does() {
    let outcomes = ["own", "clients", "projects", "environments"].map(|rule| {
        let store = RollbackStore::new(rule, DatabaseType::Sqlite);
        let mut seen = Vec::new();
        for sql in [
            "UPDATE t SET a = a + 10",
            "SELECT a, b FROM t ORDER BY a",
            "INSERT INTO nowhere VALUES (1)",
            "CREATE TABLE later(a INTEGER)",
            "DELETE FROM t; COMMIT",
        ] {
            let query = ["query", "shop", "--format", "csv", "--allow-writes"];
            let (status, stdout, stderr) = store.run(&[&query[..], &["--sql", sql]].concat());
            seen.push((sql, status, stdout, stderr, store.rows()));
            let (status, stdout, stderr) = store.run_file(sql, &[]);
            let mut result = json_of(&stdout);
            result["data"]["elapsed_ms"] = 0.into();
            assert!(stderr.contains(ROLLBACK_NOTE), "{rule}: {stderr}");
            seen.push((sql, status, result.to_string(), String::new(), store.rows()));
        }
        seen
    });
    for inherited in &outcomes[1..] {
        assert_eq!(inherited, &outcomes[0]);
    }
}

/// ClickHouse has no transactions: under an inherited rule a read goes to the
/// server without it, a write goes with it, and `run-file` does not start.
#[test]
fn clickhouse_reads_under_an_inherited_always_roll_back() {
    for rule in ["clients", "projects", "environments"] {
        let store = RollbackStore::new(rule, DatabaseType::ClickHouse);
        let query = |sql: &str| {
            let (status, stdout, stderr) =
                store.run(&["--json", "query", "shop", "--sql", sql, "--allow-writes"]);
            assert_ne!(status, 0, "nothing listens there: {stdout}{stderr}");
            format!("{stdout}{stderr}")
        };
        let said = query("SELECT 1");
        assert!(said.contains("cannot reach"), "{rule}: {said}");
        assert!(!said.contains(ROLLBACK_NOTE), "{rule}: {said}");
        let said = query("ALTER TABLE t DELETE WHERE a = 1");
        assert!(said.contains(ROLLBACK_NOTE), "{rule}: {said}");

        let (status, stdout, stderr) = store.run_file("SELECT 1;", &[]);
        assert_eq!(status, 3, "{rule}: {stdout}{stderr}");
        assert_eq!(json_of(&stdout)["error"]["code"], "policy_refused");
        assert!(stdout.contains("no transactions"), "{rule}: {stdout}");
    }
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
