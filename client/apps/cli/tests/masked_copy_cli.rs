//! `sqlly-cli masked-copy` on SQLite files: no server and no keychain.

mod own_audit_folder;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use sqlly_core::{
    ConnectionEnvironment, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};
use sqlly_services::masked_copy::{ColumnRule, CopyPlan, MaskKind, RowMode};

const SECRET: (&str, &str) = ("COPY_SECRET", "cli test masking secret");

struct Fixture {
    folder: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            folder: tempfile::tempdir().expect("folder"),
        };
        let source = rusqlite::Connection::open(fixture.path("source.db")).expect("open");
        source
            .execute_batch(
                "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE);
                 CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL REFERENCES customers(id), note TEXT);
                 INSERT INTO customers VALUES (1, 'ann@realcompany.test'), (2, 'bob@realcompany.test');
                 INSERT INTO orders VALUES (10, 1, 'gift'), (20, 2, 'ask bob@realcompany.test');",
            )
            .expect("seed");
        let profiles: Vec<ConnectionProfile> = [
            ("source", ConnectionEnvironment::Production),
            ("dev", ConnectionEnvironment::Dev),
            ("live", ConnectionEnvironment::Production),
            ("handed-down", ConnectionEnvironment::Dev),
            ("look-only", ConnectionEnvironment::Dev),
            ("undone", ConnectionEnvironment::Dev),
            ("undone-by-project", ConnectionEnvironment::Dev),
            ("approved", ConnectionEnvironment::Dev),
            ("approved-by-project", ConnectionEnvironment::Dev),
            ("approved-by-environment", ConnectionEnvironment::Staging),
        ]
        .into_iter()
        .map(|(name, environment)| {
            let mut profile = ConnectionProfile::sql_login(
                name,
                fixture.path(&format!("{name}.db")).to_string_lossy(),
                "",
                SecretRef {
                    provider: SecretProvider::InMemory,
                    key: String::new(),
                },
            );
            profile.name = name.to_string();
            profile.database_type = DatabaseType::Sqlite;
            profile.environment = environment;
            profile.project = matches!(
                name,
                "handed-down" | "look-only" | "undone-by-project" | "approved-by-project"
            )
            .then(|| name.into());
            profile.require_approved_changes = name == "approved";
            profile.auto_wrap_rollback = name == "undone";
            profile
        })
        .collect();
        std::fs::write(
            fixture.path("connections.json"),
            serde_json::json!({
                "version": 1,
                "profiles": profiles,
                "projects": [
                    { "name": "handed-down", "safety": { "is_production": true } },
                    { "name": "look-only", "safety": { "only_allow_select": true } },
                    {
                        "name": "undone-by-project",
                        "safety": { "use_outer_transaction_rollback_scope": true },
                    },
                    {
                        "name": "approved-by-project",
                        "safety": { "require_approved_changes": true },
                    },
                ],
                "environments": [{
                    "id": "3f0c6c1e-2f55-4a37-9d3f-6a1f0a5f7c11",
                    "name": "Staging",
                    "safety": { "require_approved_changes": true },
                }],
            })
            .to_string(),
        )
        .expect("store");
        std::fs::write(fixture.path("provisioned.json"), r#"{ "connections": [] }"#)
            .expect("provisioned");
        std::fs::create_dir(fixture.path("settings")).expect("settings");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// Keeps the program away from the profile of whoever runs the tests.
    /// `HOME` is not enough: Windows asks the system for the folder.
    fn command(&self) -> Command {
        // Set to run this test away from the build folder, on another machine.
        let built = env!("CARGO_BIN_EXE_sqlly-cli").into();
        let mut command = Command::new(std::env::var_os("SQLLY_CLI_BIN").unwrap_or(built));
        command
            .env("SQLLY_CONNECTIONS_FILE", self.path("connections.json"))
            .env(
                "SQLLY_PROVISIONED_CONNECTIONS_FILE",
                self.path("provisioned.json"),
            )
            .env("SQLLY_MCP_SETTINGS_DIR", self.path("settings"))
            .env(SECRET.0, SECRET.1);
        command
    }

    fn run(&self, action: &str, more: &[&str]) -> (i32, Value, String) {
        let plan = self.path("copy.toml");
        let output = self
            .command()
            .args(["--json", "masked-copy", action, "source", "--plan"])
            .arg(&plan)
            .args(more)
            .output()
            .expect("spawn sqlly-cli");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        (
            output.status.code().unwrap_or(-1),
            serde_json::from_str(&text).unwrap_or(Value::Null),
            text + &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn decide(&self, from: &str, to: &str) {
        let path = self.path("copy.toml");
        let text = std::fs::read_to_string(&path).expect("plan");
        assert!(text.contains(from), "{text}");
        std::fs::write(&path, text.replace(from, to)).expect("plan");
    }
}

fn count(path: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(path)
        .expect("open")
        .query_row(sql, [], |row| row.get(0))
        .expect(sql)
}

#[test]
fn a_plan_goes_from_init_to_a_masked_copy() {
    let fixture = Fixture::new();
    let (status, _, text) = fixture.run("init", &["--start", "customers"]);
    assert_eq!(status, 0, "{text}");
    let plan = std::fs::read_to_string(fixture.path("copy.toml")).expect("plan");
    assert!(plan.contains("email = \"email\""), "{plan}");
    assert!(!plan.contains(SECRET.1));
    assert_eq!(fixture.run("init", &[]).0, 2);

    // The free text was found by its content, so a run needs no edits.
    let (status, checked, text) = fixture.run("check", &[]);
    assert_eq!(status, 0, "{text}");
    assert_eq!(checked["data"]["blocking"], 0);

    let (status, counted, text) = fixture.run("count", &[]);
    assert_eq!(status, 0, "{text}");
    assert_eq!(counted["data"]["rows"], 4);

    let run = [
        "--secret-env",
        SECRET.0,
        "--target-profile",
        "dev",
        "--create-structure",
    ];
    let (status, done, text) = fixture.run("run", &run);
    assert_eq!(status, 0, "{text}");
    assert_eq!(done["data"]["kept"], true);
    assert!(!text.contains(SECRET.1));
    let dev = fixture.path("dev.db");
    assert_eq!(count(&dev, "SELECT count(*) FROM orders"), 2);
    assert_eq!(
        count(
            &dev,
            "SELECT count(*) FROM customers WHERE email LIKE '%realcompany%'"
        ),
        0
    );
}

#[test]
fn a_failed_condition_quotes_no_value_in_output_or_logs() {
    let fixture = Fixture::new();
    rusqlite::Connection::open(fixture.path("source.db"))
        .and_then(|db| db.execute_batch("UPDATE orders SET note = 'MARKER7731'"))
        .expect("marker");
    assert_eq!(fixture.run("init", &[]).0, 0);
    let path = fixture.path("copy.toml");
    let mut plan = CopyPlan::load(&path).expect("plan");
    let orders = plan.tables.get_mut("orders").expect("orders");
    orders.rows = RowMode::Start;
    orders.condition = Some("json_extract('{}', note) IS NULL".into());
    orders
        .columns
        .insert("note".into(), ColumnRule::new(MaskKind::Null));
    plan.save(&path).expect("save");
    let script = fixture.path("copy.sql");
    for json in [true, false] {
        for action in ["count", "run"] {
            let mut command = fixture.command();
            if json {
                command.arg("--json");
            }
            command
                .args(["masked-copy", action, "source", "--plan"])
                .arg(&path);
            if action == "run" {
                command
                    .arg("--script")
                    .arg(&script)
                    .args(["--secret-env", SECRET.0]);
            }
            let output = command
                .env("RUST_LOG", "trace")
                .output()
                .expect("spawn sqlly-cli");
            let text = String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr);
            assert_ne!(output.status.code(), Some(0), "{text}");
            assert!(!text.contains("MARKER"), "{action}: {text}");
            assert!(text.contains("error 1."), "{action}: {text}");
            assert!(!script.exists());
        }
    }
}

#[test]
fn display_masks_count_only_while_masking_is_on() {
    let fixture = Fixture::new();
    rusqlite::Connection::open(fixture.path("source.db"))
        .and_then(|db| {
            db.execute_batch(
                "CREATE TABLE members (id INTEGER PRIMARY KEY, tier INTEGER);
                 INSERT INTO members VALUES (1, 41), (2, 42);",
            )
        })
        .expect("members");
    let warned = |enabled: bool| {
        let rules = serde_json::json!({
            "enabled": enabled,
            "patterns": [{ "pattern": "tier", "scope": "columnName" }],
        });
        std::fs::write(
            fixture.path("settings").join("masking-rules.json"),
            rules.to_string(),
        )
        .expect("rules");
        let output = fixture
            .command()
            .args(["--json", "masked-copy", "init", "source", "--plan"])
            .arg(fixture.path("copy.toml"))
            .output()
            .expect("spawn sqlly-cli");
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{text}");
        let path = fixture.path("copy.toml");
        let plan = CopyPlan::load(&path).expect("plan");
        std::fs::remove_file(&path).expect("next plan");
        plan.tables["members"]
            .columns
            .get("tier")
            .is_some_and(|rule| rule.mask.hides())
    };
    assert!(warned(true), "a hidden column gets a mask");
    assert!(!warned(false), "masking is switched off");
}

#[test]
fn checks_that_fail_have_their_own_exit_code() {
    let fixture = Fixture::new();
    fixture.run("init", &["--start", "customers"]);
    fixture.decide("note = \"filler\"", "note = \"undecided\"");
    let (status, checked, text) = fixture.run("check", &[]);
    assert_eq!(status, 4, "{text}");
    assert_eq!(checked["error"]["code"], "plan_blocked");

    fixture.decide("note = \"undecided\"", "note = \"keep\"");
    let run = [
        "--secret-env",
        SECRET.0,
        "--target-profile",
        "dev",
        "--create-structure",
    ];
    let (status, leaked, text) = fixture.run("run", &run);
    assert_eq!(status, 4, "{text}");
    assert_eq!(leaked["error"]["code"], "leak_found");
    assert_eq!(leaked["data"]["kept"], false);
    // Not even a part of the value it found: this ends up in CI logs.
    assert!(text.contains("\"findings\""), "{text}");
    assert!(
        !text.contains("\"example\"") && !text.contains("***"),
        "{text}"
    );
    assert!(!text.contains("bob@realcompany.test"), "{text}");
    assert_eq!(
        count(&fixture.path("dev.db"), "SELECT count(*) FROM orders"),
        0
    );
}

#[test]
fn json_field_names_need_approval_or_a_mask() {
    let fixture = Fixture::new();
    rusqlite::Connection::open(fixture.path("source.db"))
        .expect("open")
        .execute_batch(
            "CREATE TABLE prefs (id INTEGER PRIMARY KEY, data TEXT);
             INSERT INTO prefs VALUES (1, '{\"mlopez\": {\"theme\": \"dark\"}}');
             UPDATE orders SET note = 'gift';",
        )
        .expect("prefs");
    let (status, _, text) = fixture.run("init", &["--start", "customers"]);
    assert_eq!(status, 0, "{text}");
    let path = fixture.path("copy.toml");
    let write = |change: &dyn Fn(&mut ColumnRule)| {
        let mut plan = CopyPlan::load(&path).expect("plan");
        let prefs = plan.tables.get_mut("prefs").expect("prefs");
        prefs.rows = RowMode::All;
        let mut rule = ColumnRule::new(MaskKind::Json);
        change(&mut rule);
        prefs.columns.insert("data".into(), rule);
        plan.save(&path).expect("save");
    };
    let run = [
        "--secret-env",
        SECRET.0,
        "--target-profile",
        "dev",
        "--create-structure",
    ];
    write(&|_| {});
    let (status, done, text) = fixture.run("run", &run);
    assert_eq!(status, 4, "{text}");
    assert_eq!(done["error"]["code"], "needs_review");
    assert_eq!(done["data"]["clean"], false);
    let names = &done["data"]["unapproved_field_names"][0]["names"];
    assert_eq!(names.as_array().map(Vec::len), Some(2), "{text}");

    std::fs::remove_file(fixture.path("dev.db")).expect("remove");
    write(&|rule| {
        rule.fields = vec!["theme".into()];
        rule.mask_fields = true;
    });
    let (status, done, text) = fixture.run("run", &run);
    assert_eq!(status, 0, "{text}");
    assert_eq!(
        done["data"]["unapproved_field_names"],
        serde_json::json!([]),
        "{text}"
    );
    assert_eq!(
        count(
            &fixture.path("dev.db"),
            "SELECT count(*) FROM prefs WHERE data LIKE '%theme%' AND data NOT LIKE '%mlopez%'"
        ),
        1
    );
}

#[test]
fn kept_text_passes_only_after_somebody_reviewed_it() {
    let fixture = Fixture::new();
    rusqlite::Connection::open(fixture.path("source.db"))
        .expect("open")
        .execute_batch("UPDATE orders SET note = 'call back after lunch'")
        .expect("notes");
    fixture.run("init", &["--start", "customers"]);
    let path = fixture.path("copy.toml");
    let run = [
        "--secret-env",
        SECRET.0,
        "--target-profile",
        "dev",
        "--create-structure",
    ];
    for reviewed in [false, true] {
        let mut plan = CopyPlan::load(&path).expect("plan");
        let mut rule = ColumnRule::new(MaskKind::Keep);
        rule.suggested = !reviewed;
        plan.tables
            .get_mut("orders")
            .expect("orders")
            .columns
            .insert("note".into(), rule);
        plan.save(&path).expect("save");
        let (status, done, text) = fixture.run("run", &run);
        assert_eq!(status, if reviewed { 0 } else { 4 }, "{text}");
        let data = &done["data"];
        assert_eq!(data["points_to_check"]["count"], 1, "{text}");
        assert!(
            data["points_to_check"]["points"][0]
                .as_str()
                .is_some_and(|point| point.contains("orders.note")),
            "{text}"
        );
        assert_eq!(data["clean"], false);
        let unreviewed = data["unreviewed_columns"].as_array().map(Vec::len);
        assert_eq!(unreviewed, Some(usize::from(!reviewed)), "{text}");
        std::fs::remove_file(fixture.path("dev.db")).expect("remove");
    }
}

#[test]
fn targets_that_only_take_approved_changes_are_refused() {
    let fixture = Fixture::new();
    fixture.run("init", &["--start", "customers"]);
    std::fs::remove_file(fixture.path("source.db")).expect("source");
    for name in ["approved", "approved-by-project", "approved-by-environment"] {
        for write in ["--create-structure", "--replace-rows"] {
            let args = ["--secret-env", SECRET.0, "--target-profile", name, write];
            let (status, _, text) = fixture.run("run", &args);
            assert_eq!(status, 3, "{name}: {text}");
            assert!(text.contains("through an approved request"), "{text}");
            assert!(!fixture.path(&format!("{name}.db")).exists());
        }
    }
}

#[test]
fn production_targets_and_missing_secrets_are_refused() {
    let fixture = Fixture::new();
    fixture.run("init", &["--start", "customers"]);
    // Nothing is read either: without a source the refusal is the same.
    std::fs::remove_file(fixture.path("source.db")).expect("source");
    // Protected itself, or by its project.
    for name in [
        "live",
        "handed-down",
        "look-only",
        "undone",
        "undone-by-project",
    ] {
        let (status, _, text) = fixture.run(
            "run",
            &[
                "--secret-env",
                SECRET.0,
                "--target-profile",
                name,
                "--create-structure",
            ],
        );
        assert_eq!(status, 3, "{name}: {text}");
        assert!(!fixture.path(&format!("{name}.db")).exists());
        assert!(!fixture.path("source.db").exists());
    }
    let (status, _, text) = fixture.run(
        "run",
        &[
            "--secret-env",
            "NOT_SET_ANYWHERE",
            "--target-profile",
            "dev",
        ],
    );
    assert_eq!(status, 2, "{text}");
}

/// SQL Server names a primary key itself when nobody else does. Such a name
/// is no secret, so nothing is left to review.
#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn a_sql_server_copy_with_unnamed_keys_needs_no_review() {
    use sqlly_services::masked_copy::session::Session;
    let address = std::env::var("SQLLY_MASKED_COPY_MSSQL").expect("host:port:user");
    let [host, port, user] = address.split(':').collect::<Vec<_>>()[..] else {
        panic!("{address} is not host:port:user");
    };
    let profile = |name: &str, database: &str| {
        let mut profile = ConnectionProfile::sql_login(
            name,
            host,
            user,
            SecretRef {
                provider: SecretProvider::Environment,
                key: "SQLLY_MASKED_COPY_PASSWORD".into(),
            },
        );
        profile.name = name.into();
        profile.port = port.parse().expect("port");
        profile.database = Some(database.into());
        profile.trust_server_certificate = true;
        profile
    };
    let mut home = Session::open(&profile("home", "master"))
        .await
        .expect("home");
    let (from, to) = ("masked_copies_unnamed", "masked_copies_unnamed_to");
    for name in [from, to] {
        for sql in [
            format!(
                "IF DB_ID('{name}') IS NOT NULL ALTER DATABASE {name} SET SINGLE_USER WITH ROLLBACK IMMEDIATE"
            ),
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            home.execute(&sql).await.expect(&sql);
        }
    }
    let mut db = Session::open(&profile("source", from))
        .await
        .expect("source");
    for sql in [
        "CREATE TABLE customers (id int NOT NULL PRIMARY KEY, email nvarchar(80))",
        "INSERT INTO customers VALUES (1, 'ann@realcompany.test')",
        "DECLARE @v nvarchar(max) = (SELECT 'CREATE VIEW key_name AS SELECT object_id FROM sys.objects WHERE name = ''' + name + '''' FROM sys.key_constraints); EXEC(@v)",
    ] {
        db.execute(sql).await.expect(sql);
    }

    let fixture = Fixture::new();
    std::fs::write(
        fixture.path("connections.json"),
        serde_json::json!({
            "version": 1,
            "profiles": [profile("source", from), profile("dev", to)],
        })
        .to_string(),
    )
    .expect("store");
    let (status, _, text) = fixture.run("init", &["--start", "dbo.customers"]);
    assert_eq!(status, 0, "{text}");
    let (status, done, text) = fixture.run(
        "run",
        &[
            "--secret-env",
            SECRET.0,
            "--target-profile",
            "dev",
            "--create-structure",
        ],
    );
    assert_eq!(status, 0, "{text}");
    assert_eq!(done["data"]["points_to_check"]["count"], 0, "{text}");
    let mut copy = Session::open(&profile("dev", to)).await.expect("copy");
    let names = copy
        .query(
            "SELECT name FROM sys.objects WHERE name LIKE 'PK[_][_]customer%' OR name = 'key_name'",
        )
        .await
        .expect("names");
    assert_eq!(names.len(), 2, "the key and the view: {text}");
}
