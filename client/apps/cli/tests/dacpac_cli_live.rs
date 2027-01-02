//! `sqlly-cli dacpac`, `bacpac`, `databases` and `run-file --sqlcmd` against a
//! real SQL Server and the real DacFx helper.
//!
//! Self-skips unless `SQLLY_SQL_SERVER` and `SQLLY_SQL_PASSWORD` are set (the
//! local config file is not read: this test creates and drops databases) and
//! the helper is built (`scripts/build-dacfx-host.sh`) or named by
//! `SQLLY_DACFX_HOST`, and Microsoft's components are installed
//! (`sqlly-cli dacpac components install --accept-license`, or a settings
//! file named by `SQLLY_DACPAC_SETTINGS`). The saved connection reads the password from
//! `SQLLY_SQL_PASSWORD`; it is never written to disk or passed as an argument.

#![cfg(not(target_arch = "wasm32"))]

mod own_audit_folder;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sqlly_core::{SecretProvider, SecretRef};
use sqlly_testkit::LiveSqlConfig;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_sqlly-cli"))
}

fn helper_available() -> bool {
    if let Some(path) = std::env::var_os("SQLLY_DACFX_HOST") {
        return Path::new(&path).is_file();
    }
    let name = "sqlly-dacfx.dll";
    bin()
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .take(4)
        .any(|dir| dir.join("dacfx-host").join(name).is_file())
}

struct Env {
    dir: PathBuf,
    store: String,
    profiles: String,
}

impl Env {
    fn run(&self, args: &[&str]) -> (i32, serde_json::Value, String) {
        let output = Command::new(bin())
            .arg("--json")
            .args(args)
            .env("SQLLY_CONNECTIONS_FILE", &self.store)
            .env("SQLLY_PUBLISH_PROFILES_DIR", &self.profiles)
            .output()
            .expect("run sqlly-cli");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let value = serde_json::from_str(stdout.trim()).unwrap_or(serde_json::Value::Null);
        (output.status.code().unwrap_or(-1), value, stderr)
    }

    fn ok(&self, args: &[&str]) -> serde_json::Value {
        let (status, value, stderr) = self.run(args);
        assert_eq!(status, 0, "{args:?}\n{value}\n{stderr}");
        value["data"].clone()
    }

    fn script(&self, name: &str, text: &str) -> String {
        let path = self.dir.join(name);
        fs::write(&path, text).expect("write script");
        path.to_string_lossy().to_string()
    }

    fn count(&self, database: &str, table: &str) -> i64 {
        let sql = format!("SELECT COUNT_BIG(*) AS n FROM {table}");
        let data = self.ok(&["query", "live", "--database", database, "--sql", &sql]);
        let cell = &data["result_sets"]["result_sets"][0]["rows"][0][0];
        cell.as_i64()
            .or_else(|| cell.as_str().and_then(|text| text.parse().ok()))
            .unwrap_or_else(|| panic!("count of {table}: {data}"))
    }
}

/// Drops the test databases whatever happens.
struct Cleanup<'a> {
    env: &'a Env,
    databases: Vec<String>,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        let mut text = String::new();
        for database in &self.databases {
            text.push_str(&format!(
                "IF DB_ID('{database}') IS NOT NULL BEGIN \
                 ALTER DATABASE [{database}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
                 DROP DATABASE [{database}]; END\nGO\n"
            ));
        }
        let script = self.env.script("cleanup.sql", &text);
        let _ = self.env.run(&[
            "run-file",
            "live",
            "--database",
            "master",
            "--file",
            &script,
        ]);
        let _ = fs::remove_dir_all(&self.env.dir);
    }
}

#[test]
fn the_cli_runs_the_whole_dacpac_and_bacpac_cycle() {
    let Some(config) = LiveSqlConfig::from_env() else {
        eprintln!("skipping: set SQLLY_SQL_SERVER and SQLLY_SQL_PASSWORD");
        return;
    };
    if !helper_available() {
        eprintln!("skipping: run scripts/build-dacfx-host.sh first");
        return;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let source = format!("sqlly_cli_src_{}", &id[..8]);
    let copy = format!("sqlly_cli_copy_{}", &id[..8]);
    let dir = std::env::temp_dir().join(format!("sqlly-cli-live-{}", &id[..8]));
    fs::create_dir_all(dir.join("parts")).expect("mkdir");
    fs::create_dir_all(dir.join("profiles")).expect("mkdir");

    let mut profile = config.to_profile("live");
    profile.name = "live".into();
    if let sqlly_core::AuthenticationType::SqlLogin { secret_ref, .. } = &mut profile.authentication
    {
        *secret_ref = SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_SQL_PASSWORD".into(),
        };
    }
    let store = dir.join("connections.json");
    fs::write(
        &store,
        serde_json::to_string_pretty(&serde_json::json!({ "version": 1, "profiles": [profile] }))
            .expect("store"),
    )
    .expect("write store");
    assert!(
        !fs::read_to_string(&store)
            .expect("store")
            .contains(&config.password),
        "the password must not be saved"
    );
    let env = Env {
        store: store.to_string_lossy().to_string(),
        profiles: dir.join("profiles").to_string_lossy().to_string(),
        dir: dir.clone(),
    };
    let _cleanup = Cleanup {
        env: &env,
        databases: vec![source.clone(), copy.clone()],
    };

    // SQLCMD mode: variables, an include read beside the script, GO n.
    fs::write(
        dir.join("parts/view.sql"),
        "CREATE VIEW dbo.Expensive AS SELECT Id, Name FROM dbo.Products WHERE Price > $(Limit)\n",
    )
    .expect("write include");
    let setup = env.script(
        "setup.sql",
        &format!(
            ":setvar Db {source}\n\
             :on error exit\n\
             CREATE DATABASE [$(Db)]\nGO\n\
             USE [$(Db)]\nGO\n\
             CREATE TABLE dbo.Products (Id int IDENTITY PRIMARY KEY, Name nvarchar(50) NOT NULL, Price money NOT NULL)\nGO\n\
             INSERT dbo.Products (Name, Price) VALUES (N'$(Item)', 10)\nGO 3\n\
             :r parts/view.sql\nGO\n"
        ),
    );
    env.ok(&[
        "run-file",
        "live",
        "--database",
        "master",
        "--file",
        &setup,
        "--sqlcmd",
        "--var",
        "Item=Pen",
        "--var",
        "Limit=5",
    ]);
    assert_eq!(env.count(&source, "dbo.Products"), 3);
    assert_eq!(env.count(&source, "dbo.Expensive"), 3);
    // The `:on error exit` mark is never sent, so it is not stored as the
    // first line of the view's definition.
    assert_eq!(
        env.count(
            &source,
            "sys.sql_modules WHERE definition LIKE N'%SQLLY: on error exit%'"
        ),
        0
    );

    // `:on error exit` stops at the failing batch; the next one never runs.
    let failing = env.script(
        "failing.sql",
        ":on error exit\nINSERT dbo.Nope VALUES (1)\nGO\nINSERT dbo.Products (Name, Price) VALUES (N'Late', 1)\nGO\n",
    );
    let (status, _, _) = env.run(&[
        "run-file",
        "live",
        "--database",
        &source,
        "--file",
        &failing,
        "--sqlcmd",
        "--on-error",
        "continue",
    ]);
    assert_eq!(status, 1);
    assert_eq!(env.count(&source, "dbo.Products"), 3);
    // A missing variable is caught before anything runs.
    let (status, value, _) = env.run(&[
        "run-file",
        "live",
        "--database",
        &source,
        "--file",
        &setup,
        "--sqlcmd",
    ]);
    assert_eq!(status, 2, "{value}");

    let databases = env.ok(&["databases", "list", "live"]);
    assert!(
        databases
            .as_array()
            .expect("list")
            .iter()
            .any(|db| db["name"] == source.as_str())
    );

    // Extract, inspect.
    let dacpac = dir.join("app.dacpac").to_string_lossy().to_string();
    env.ok(&[
        "dacpac",
        "extract",
        "live",
        "--database",
        &source,
        "--output",
        &dacpac,
    ]);
    let info = env.ok(&["dacpac", "inspect", &dacpac]);
    assert_eq!(info["kind"], "dacpac");
    let (status, _, _) = env.run(&[
        "dacpac",
        "extract",
        "live",
        "--database",
        &source,
        "--output",
        &dacpac,
    ]);
    assert_eq!(status, 1, "an existing file is not replaced unasked");

    // Reference rows in a DACPAC: only tables that exist, by their real name.
    let with_rows = dir.join("rows.dacpac").to_string_lossy().to_string();
    let (status, value, _) = env.run(&[
        "dacpac",
        "extract",
        "live",
        "--database",
        &source,
        "--output",
        &with_rows,
        "--table",
        "dbo.Products",
        "--table",
        "dbo.NoSuchTable",
    ]);
    assert_eq!(status, 1, "{value}");
    assert_eq!(value["error"]["code"], "not_found", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("NoSuchTable") && !m.contains("Products")),
        "{value}"
    );
    assert!(!Path::new(&with_rows).exists(), "nothing is written");
    let extracted = env.ok(&[
        "dacpac",
        "extract",
        "live",
        "--database",
        &source,
        "--output",
        &with_rows,
        "--table",
        "[dbo].[Products]",
    ]);
    assert_eq!(
        extracted["package"]["containsTableData"], true,
        "{extracted}"
    );
    let plain = env.ok(&["dacpac", "inspect", &dacpac]);
    assert_eq!(plain["containsTableData"], false, "{plain}");

    // A table the package does not have: compare lists its deletion.
    let extra = env.script(
        "extra.sql",
        "CREATE TABLE dbo.Extra (Id int PRIMARY KEY)\nGO\nINSERT dbo.Extra VALUES (1)\nGO\n",
    );
    env.ok(&["run-file", "live", "--database", &source, "--file", &extra]);
    let compared = env.ok(&[
        "dacpac",
        "compare",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
    ]);
    let deletion = compared["differences"]
        .as_array()
        .expect("differences")
        .iter()
        .find(|d| d["name"].as_str().is_some_and(|n| n.contains("Extra")))
        .unwrap_or_else(|| panic!("no Extra difference: {compared}"));
    let key = deletion["key"].as_str().expect("key").to_string();

    // A saved profile carries the option; the script shows the drop.
    env.ok(&[
        "dacpac",
        "profiles",
        "save",
        "Strict",
        "--option",
        "DropObjectsNotInSource=true",
        "--option",
        "BlockOnPossibleDataLoss=false",
    ]);
    let script_file = dir.join("update.sql").to_string_lossy().to_string();
    let planned = env.ok(&[
        "dacpac",
        "script",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
        "--profile",
        "Strict",
        "--output",
        &script_file,
    ]);
    assert_eq!(planned["destructive"], true, "{planned}");
    let fingerprint = planned["fingerprint"]
        .as_str()
        .expect("fingerprint")
        .to_string();
    assert!(
        fs::read_to_string(&script_file)
            .expect("script")
            .contains("Extra")
    );

    // Destructive publishes need --allow-destructive; a wrong fingerprint is refused.
    let (status, value, _) = env.run(&[
        "dacpac",
        "publish",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
        "--profile",
        "Strict",
    ]);
    assert_eq!(status, 3, "{value}");
    let (status, value, _) = env.run(&[
        "dacpac",
        "publish",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
        "--profile",
        "Strict",
        "--allow-destructive",
        "--expect-fingerprint",
        "0000",
    ]);
    assert_eq!(status, 3, "{value}");
    assert_eq!(env.count(&source, "dbo.Extra"), 1);

    // Leaving the drop out leaves nothing to do, and the table stays.
    let kept = env.ok(&[
        "dacpac",
        "publish",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
        "--profile",
        "Strict",
        "--exclude",
        &key,
    ]);
    assert_eq!(kept["changed"], false, "{kept}");
    assert_eq!(env.count(&source, "dbo.Extra"), 1);

    // A key that names no difference stops the plan instead of being
    // dropped quietly, which would leave the change in the script.
    let (status, value, _) = env.run(&[
        "dacpac",
        "script",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
        "--exclude",
        "delete|Table|[dbo].[NoSuchTable]",
    ]);
    assert_eq!(status, 3, "{value}");
    assert_eq!(value["error"]["code"], "policy_refused", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("changed")),
        "{value}"
    );

    // The reviewed plan, confirmed: the table goes.
    env.ok(&[
        "dacpac",
        "publish",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &source,
        "--profile",
        "Strict",
        "--allow-destructive",
        "--expect-fingerprint",
        &fingerprint,
    ]);
    let (status, _, _) = env.run(&[
        "query",
        "live",
        "--database",
        &source,
        "--sql",
        "SELECT 1 FROM dbo.Extra",
    ]);
    assert_ne!(status, 0, "dbo.Extra should be gone");

    // BACPAC: schema and rows into a new database.
    let bacpac = dir.join("app.bacpac").to_string_lossy().to_string();
    let (status, value, _) = env.run(&[
        "bacpac",
        "export",
        "live",
        "--database",
        &source,
        "--output",
        &bacpac,
        "--table",
        "dbo.NoSuchTable",
    ]);
    assert_eq!(value["error"]["code"], "not_found", "{status} {value}");
    assert!(!Path::new(&bacpac).exists(), "nothing is written");
    let exported = env.ok(&[
        "bacpac",
        "export",
        "live",
        "--database",
        &source,
        "--output",
        &bacpac,
    ]);
    assert_eq!(exported["package"]["kind"], "bacpac");
    let (status, value, _) = env.run(&[
        "bacpac",
        "import",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &copy,
    ]);
    assert_eq!(status, 2, "a DACPAC is not imported: {value}");
    env.ok(&[
        "bacpac",
        "import",
        &bacpac,
        "--connection",
        "live",
        "--database",
        &copy,
    ]);
    assert_eq!(env.count(&copy, "dbo.Products"), 3);
    let (status, value, _) = env.run(&[
        "bacpac",
        "import",
        &bacpac,
        "--connection",
        "live",
        "--database",
        &copy,
    ]);
    assert_ne!(
        status, 0,
        "an existing database is not imported into: {value}"
    );
    assert_eq!(env.count(&copy, "dbo.Products"), 3, "and is left as it was");

    // A script DacFx writes runs in SQLCMD mode, from master: its :setvar,
    // :on error exit and USE [$(DatabaseName)] are honoured.
    let extra = env.script(
        "extra2.sql",
        "CREATE TABLE dbo.Extra2 (Id int PRIMARY KEY)\nGO\n",
    );
    env.ok(&["run-file", "live", "--database", &copy, "--file", &extra]);
    let update = dir.join("copy-update.sql").to_string_lossy().to_string();
    env.ok(&[
        "dacpac",
        "script",
        &dacpac,
        "--connection",
        "live",
        "--database",
        &copy,
        "--profile",
        "Strict",
        "--output",
        &update,
    ]);
    let text = fs::read_to_string(&update).expect("script");
    assert!(
        text.contains(":setvar DatabaseName") && text.contains("Extra2"),
        "{text}"
    );
    env.ok(&[
        "run-file",
        "live",
        "--database",
        "master",
        "--file",
        &update,
        "--sqlcmd",
    ]);
    let (status, _, _) = env.run(&[
        "query",
        "live",
        "--database",
        &copy,
        "--sql",
        "SELECT 1 FROM dbo.Extra2",
    ]);
    assert_ne!(status, 0, "the saved script dropped dbo.Extra2");
    assert_eq!(env.count(&copy, "dbo.Products"), 3);
}

/// `run-file` keeps one connection for the whole script, as `sqlcmd` does:
/// temporary tables, transactions and `USE` last across batches, and
/// `--transaction single` really is one transaction.
#[test]
fn run_file_keeps_one_session_like_sqlcmd() {
    let Some(config) = LiveSqlConfig::from_env() else {
        eprintln!("skipping: set SQLLY_SQL_SERVER and SQLLY_SQL_PASSWORD");
        return;
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let database = format!("sqlly_cli_session_{}", &id[..8]);
    let dir = std::env::temp_dir().join(format!("sqlly-cli-session-{}", &id[..8]));
    fs::create_dir_all(&dir).expect("mkdir");
    let mut profile = config.to_profile("live");
    profile.name = "live".into();
    if let sqlly_core::AuthenticationType::SqlLogin { secret_ref, .. } = &mut profile.authentication
    {
        *secret_ref = SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_SQL_PASSWORD".into(),
        };
    }
    let store = dir.join("connections.json");
    fs::write(
        &store,
        serde_json::to_string(&serde_json::json!({ "version": 1, "profiles": [profile] }))
            .expect("store"),
    )
    .expect("write store");
    let env = Env {
        store: store.to_string_lossy().to_string(),
        profiles: dir.to_string_lossy().to_string(),
        dir: dir.clone(),
    };
    let _cleanup = Cleanup {
        env: &env,
        databases: vec![database.clone()],
    };
    let exists = |table: &str| {
        let sql = format!("SELECT 1 FROM {table}");
        env.run(&["query", "live", "--database", &database, "--sql", &sql])
            .0
            == 0
    };
    let run = |name: &str, text: &str, extra: &[&str]| {
        let file = env.script(&format!("{name}.sql"), text);
        let mut args = vec![
            "run-file",
            "live",
            "--database",
            "master",
            "--file",
            file.as_str(),
        ];
        args.extend_from_slice(extra);
        let (status, value, _) = env.run(&args);
        (
            status,
            format!("{} {}", value["data"]["messages"], value["data"]["notices"]),
        )
    };
    let create = format!("CREATE DATABASE [{database}]\nGO\n");
    assert_eq!(run("create", &create, &[]).0, 0);
    let in_db = |body: &str| format!("USE [{database}]\nGO\n{body}");

    let (status, messages) = run(
        "temp",
        &in_db(
            "CREATE TABLE #t (i int)\nGO\nINSERT #t VALUES (1)\nGO\nSELECT COUNT(*) FROM #t\nGO\n",
        ),
        &[],
    );
    assert_eq!(status, 0, "{messages}");

    let (status, messages) = run(
        "tran",
        &in_db("BEGIN TRANSACTION\nGO\nCREATE TABLE dbo.T1 (i int)\nGO\nCOMMIT\nGO\n"),
        &[],
    );
    assert_eq!(status, 0, "{messages}");
    assert!(exists("dbo.T1"));

    let (status, messages) = run(
        "single",
        &in_db("CREATE TABLE dbo.T2 (i int)\nGO\nINSERT dbo.Nope VALUES (1)\nGO\n"),
        &["--transaction", "single"],
    );
    assert_eq!(status, 1, "{messages}");
    assert!(
        !exists("dbo.T2"),
        "the single transaction was rolled back: {messages}"
    );

    let (status, messages) = run(
        "single_ok",
        &in_db("CREATE TABLE dbo.T4 (i int)\nGO\nINSERT dbo.T4 VALUES (1)\nGO\n"),
        &["--transaction", "single"],
    );
    assert_eq!(status, 0, "{messages}");
    assert!(exists("dbo.T4"));

    let (status, messages) = run(
        "left_open",
        &in_db("BEGIN TRANSACTION\nGO\nCREATE TABLE dbo.T3 (i int)\nGO\n"),
        &[],
    );
    assert!(!exists("dbo.T3"));
    assert!(messages.contains("left a transaction open"), "{messages}");
    // Work thrown away is not a success.
    assert_eq!(status, 1, "{messages}");

    // The summary names the database the script ends in, and nothing once
    // it is back where it started.
    let ends_in = |name: &str, text: &str| {
        let file = env.script(&format!("{name}.sql"), text);
        let (status, value, _) = env.run(&[
            "run-file",
            "live",
            "--database",
            "master",
            "--file",
            file.as_str(),
        ]);
        assert_eq!(status, 0, "{value}");
        value["data"]["database_changed_to"].clone()
    };
    assert_eq!(
        ends_in("stays", &in_db("SELECT 1\nGO\n")),
        serde_json::json!(database)
    );
    assert_eq!(
        ends_in("returns", &in_db("SELECT 1\nGO\nUSE master\nGO\n")),
        serde_json::Value::Null
    );
}
