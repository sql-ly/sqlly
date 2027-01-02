//! `sqlly-cli migration-check` through the binary, over two temporary SQLite
//! files: the documented exit codes, the files it writes and resume.

mod own_audit_folder;

use std::path::PathBuf;
use std::process::Command;

use sqlly_core::{
    ConnectionEnvironment, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};

const ORDERS: &str = "CREATE TABLE ORDERS (ORDER_ID INTEGER PRIMARY KEY, NOTE TEXT); INSERT INTO ORDERS VALUES (1,'a'),(2,'b'),(3,NULL)";

struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new(source: &str, target: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let profiles: Vec<ConnectionProfile> = [("Old", source), ("New", target)]
            .into_iter()
            .map(|(name, sql)| {
                let db = dir.path().join(format!("{name}.db"));
                rusqlite::Connection::open(&db)
                    .unwrap()
                    .execute_batch(sql)
                    .unwrap();
                let mut profile = ConnectionProfile::sql_login(
                    name,
                    db.to_string_lossy(),
                    "",
                    SecretRef {
                        provider: SecretProvider::InMemory,
                        key: String::new(),
                    },
                );
                profile.name = name.into();
                profile.database_type = DatabaseType::Sqlite;
                profile.environment = ConnectionEnvironment::Dev;
                profile
            })
            .collect();
        std::fs::write(
            dir.path().join("connections.json"),
            serde_json::json!({"version": 1, "profiles": profiles}).to_string(),
        )
        .unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
            .arg("migration-check")
            .args(args)
            .current_dir(self.dir.path())
            .env("SQLLY_CONNECTIONS_FILE", self.path("connections.json"))
            .env("HOME", self.dir.path())
            .output()
            .expect("spawn sqlly-cli");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn plan(&self) {
        let (code, _, stderr) = self.run(&["plan", "Old", "New", "--output", "plan.json"]);
        assert_eq!(code, 0, "{stderr}");
    }
}

#[test]
fn matching_databases_exit_zero_and_write_every_report() {
    let setup = Setup::new(
        ORDERS,
        &ORDERS
            .replace("ORDERS", "orders")
            .replace("ORDER_ID", "orderId"),
    );
    setup.plan();
    let (code, stdout, stderr) = setup.run(&[
        "run",
        "plan.json",
        "--html",
        "r.html",
        "--report-json",
        "r.json",
        "--csv",
        "r.csv",
    ]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        stdout.starts_with("Everything in the plan matched\n"),
        "{stdout}"
    );
    assert!(
        std::fs::read_to_string(setup.path("r.html"))
            .unwrap()
            .contains("Accepted by")
    );
    assert!(
        std::fs::read_to_string(setup.path("r.csv"))
            .unwrap()
            .contains("ORDERS,orders,Matched,3,3,3")
    );
    assert!(
        std::fs::read_to_string(setup.path("r.json"))
            .unwrap()
            .contains(concat!("sqlly-cli ", env!("CARGO_PKG_VERSION")))
    );
    assert!(!setup.path("plan.json.progress").exists());

    let (code, stdout, _) = setup.run(&["report", "r.json", "--format", "csv"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("ORDERS,orders,Matched"));

    // A result edited by hand is refused.
    let edited = std::fs::read_to_string(setup.path("r.json"))
        .unwrap()
        .replacen("\"equal\": 3", "\"equal\": 2", 1);
    std::fs::write(setup.path("r.json"), edited).unwrap();
    assert_eq!(setup.run(&["report", "r.json"]).0, 2);
}

#[test]
fn differences_exit_four() {
    let setup = Setup::new(
        ORDERS,
        &format!("{ORDERS}; UPDATE ORDERS SET NOTE = '' WHERE ORDER_ID = 3"),
    );
    setup.plan();
    let (code, stdout, stderr) = setup.run(&["run", "plan.json", "--quiet"]);
    assert_eq!(code, 4, "{stdout}{stderr}");
    assert!(
        stdout.contains("empty text on one side, NULL on the other"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn a_file_that_cannot_be_written_does_not_lose_the_result() {
    let setup = Setup::new(ORDERS, ORDERS);
    setup.plan();
    let (code, _, stderr) = setup.run(&[
        "run",
        "plan.json",
        "--html",
        "missing/r.html",
        "--csv",
        "r.csv",
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("Everything in the plan matched"),
        "{stderr}"
    );
    assert!(stderr.contains("could not write"), "{stderr}");
    assert!(setup.path("r.csv").exists());
    assert!(setup.path("plan.json.progress").exists());
}

#[test]
fn unproven_tables_exit_five() {
    let setup = Setup::new(
        &format!("{ORDERS}; CREATE TABLE LEFT_BEHIND (X TEXT)"),
        ORDERS,
    );
    setup.plan();
    let (code, stdout, stderr) = setup.run(&["run", "plan.json"]);
    assert_eq!(code, 5, "{stdout}{stderr}");
    assert!(stdout.contains("LEFT_BEHIND"), "{stdout}");
}

#[test]
fn mistakes_exit_two() {
    let setup = Setup::new(ORDERS, ORDERS);
    setup.plan();
    // An existing plan may hold hours of corrections.
    assert_eq!(
        setup
            .run(&["plan", "Old", "New", "--output", "plan.json"])
            .0,
        2
    );
    assert_eq!(
        setup
            .run(&["plan", "Old", "Old", "--output", "same.json"])
            .0,
        0
    );
    let (code, _, stderr) = setup.run(&["run", "same.json"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("same database"), "{stderr}");
    let text = std::fs::read_to_string(setup.path("plan.json")).unwrap();
    std::fs::write(
        setup.path("plan.json"),
        text.replacen("\"structure\"", "\"structur\"", 1),
    )
    .unwrap();
    assert_eq!(setup.run(&["run", "plan.json"]).0, 2);
}

#[test]
fn resume_needs_the_same_plan() {
    let setup = Setup::new(ORDERS, ORDERS);
    setup.plan();
    assert_eq!(
        setup.run(&["run", "plan.json", "--progress-file", "p"]).0,
        0
    );
    // Finished: nothing is left to resume, so a new run starts cleanly.
    assert_eq!(
        setup.run(&["run", "plan.json", "--progress-file", "p"]).0,
        0
    );
    // Somebody else's file is neither resumed nor replaced.
    std::fs::write(setup.path("p"), "notes\n").unwrap();
    for flag in ["--resume", "--restart"] {
        let (code, _, stderr) = setup.run(&["run", "plan.json", "--progress-file", "p", flag]);
        assert_eq!(code, 2, "{stderr}");
    }
    assert_eq!(std::fs::read_to_string(setup.path("p")).unwrap(), "notes\n");
}

/// An unknown ends with exit code 5 until it is accepted, and an acceptance
/// ends with the connection it was given for.
#[test]
fn an_unknown_is_not_a_match_until_it_is_accepted() {
    let setup = Setup::new(ORDERS, ORDERS);
    let plan = |also: &[&str]| {
        let mut args = vec!["plan", "Old", "New", "--output", "plan.json", "--force"];
        // No table is there, so whether any is missing stays open.
        args.extend(["--source-schema", "elsewhere"]);
        args.extend(also);
        let (code, _, stderr) = setup.run(&args);
        assert_eq!(code, 0, "{stderr}");
    };
    let run = |also: &[&str]| {
        let mut args = vec!["run", "plan.json", "--quiet", "--no-progress-file"];
        args.extend(also);
        let (code, stdout, stderr) = setup.run(&args);
        assert!(stdout.contains("elsewhere"), "{stdout}{stderr}");
        (code, stdout)
    };
    plan(&[]);
    let (code, text) = run(&[]);
    assert_eq!(code, 5, "{text}");
    assert!(text.contains("3 source rows, 3 target rows"), "{text}");
    // Accepting something else does not help.
    assert_eq!(run(&["--accept-unverified", "redaction"]).0, 5);
    let (code, text) = run(&["--accept-unverified", "missing-tables"]);
    assert_eq!(code, 0, "{text}");
    let remark = text.lines().nth(1).unwrap();
    assert!(remark.starts_with("ACCEPTED, NOT VERIFIED: Old"), "{text}");

    plan(&["--accept-unverified", "missing-tables"]);
    assert_eq!(run(&[]).0, 0);
    // The same saved connection now signs in as someone else.
    let store = setup.path("connections.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
    value["profiles"][0]["authentication"]["SqlLogin"]["username"] = "someone".into();
    std::fs::write(&store, value.to_string()).unwrap();
    assert_eq!(run(&[]).0, 5);
}

/// Refused before anything is read, so nothing of a model gets into a file.
#[test]
fn a_semantic_model_is_refused_as_either_end() {
    for end in [0, 1] {
        let setup = Setup::new(ORDERS, ORDERS);
        setup.plan();
        let store = setup.path("connections.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
        let profile = &mut value["profiles"][end];
        profile["database_type"] = serde_json::json!(DatabaseType::AnalysisServices);
        profile["server"] = "http://127.0.0.1:1/olap/msmdpump.dll".into();
        profile["database"] = "Sales".into();
        std::fs::write(&store, value.to_string()).unwrap();
        for args in [
            &["plan", "Old", "New", "--output", "new.json"][..],
            &["run", "plan.json", "--html", "r.html"],
            &["run", "plan.json", "--resume", "--report-json", "r.json"],
        ] {
            let (code, _, stderr) = setup.run(args);
            assert_eq!(code, 2, "{stderr}");
            let refused = "not supported by migration-check";
            assert!(stderr.contains(refused), "{stderr}");
        }
        for file in ["new.json", "r.html", "r.json", "plan.json.progress"] {
            assert!(!setup.path(file).exists(), "{file}");
        }
    }
}
