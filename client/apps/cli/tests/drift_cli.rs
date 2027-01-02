//! `sqlly-cli drift` through the binary, over a temporary SQLite file.

mod own_audit_folder;

use std::process::Command;

use sqlly_core::{
    ConnectionEnvironment, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};

struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new(sql: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        let mut profile = ConnectionProfile::sql_login(
            "Shop",
            db.to_string_lossy(),
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::Sqlite;
        profile.environment = ConnectionEnvironment::Dev;
        std::fs::write(
            dir.path().join("connections.json"),
            serde_json::json!({"version": 1, "profiles": [profile]}).to_string(),
        )
        .unwrap();
        Self { dir }
    }

    /// The exit code and everything that was printed.
    fn run(&self, args: &[&str]) -> (i32, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
            .arg("drift")
            .args(args)
            .current_dir(self.dir.path())
            .env(
                "SQLLY_CONNECTIONS_FILE",
                self.dir.path().join("connections.json"),
            )
            .env("HOME", self.dir.path())
            .output()
            .expect("spawn sqlly-cli");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.code().unwrap_or(-1), text)
    }
}

const SAVE: [&str; 4] = ["baseline", "Shop", "--output", "b.json"];
const CHECK: [&str; 4] = ["check", "b.json", "--connection", "Shop"];

#[test]
fn the_same_schema_exits_zero() {
    let setup = Setup::new("CREATE TABLE orders (id INTEGER PRIMARY KEY)");
    let (code, text) = setup.run(&SAVE);
    assert_eq!(code, 0, "{text}");
    let (code, text) = setup.run(&CHECK);
    assert_eq!(code, 0, "{text}");
}

#[test]
fn a_schema_that_is_not_there_is_refused() {
    let setup = Setup::new("CREATE TABLE orders (id INTEGER PRIMARY KEY)");
    let (code, text) = setup.run(&[&SAVE[..], &["--schema", "slaes"]].concat());
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("slaes"), "{text}");
    assert!(!setup.dir.path().join("b.json").exists());
}

#[test]
fn an_empty_comparison_does_not_exit_zero() {
    let setup = Setup::new("PRAGMA user_version = 1");
    let (code, text) = setup.run(&SAVE);
    assert_eq!(code, 0, "{text}");
    let (code, text) = setup.run(&CHECK);
    assert_eq!(code, 5, "{text}");
    assert!(!text.contains("matches"), "{text}");
}
