//! Faults a second review found in Masked Copy: field names nobody approved,
//! scripts run by clients that ignore errors, and names the check passed over.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sqlly_core::StudioResult;
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_lang::sqllex::StreamSplitter;
use sqlly_services::Services;
use sqlly_services::masked_copy::mask::{Masker, Shape};
use sqlly_services::masked_copy::suggest::new_plan;
use sqlly_services::masked_copy::{
    self, Column, ColumnRule, CopyCancel, CopyOutcome, CopyPlan, CopyRequest, CopyTarget, MaskKey,
    MaskKind, RowMode, Severity, TypeClass, inspect, load_schema, run_copy,
};
use tokio::sync::mpsc::unbounded_channel;

struct Files(tempfile::TempDir);

impl Files {
    fn new(sql: &str) -> Self {
        let files = Self(tempfile::tempdir().expect("folder"));
        files.open("source.db").execute_batch(sql).expect("source");
        files
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// A session closes its file on a thread of its own, a moment after it is
    /// dropped, and Windows does not delete a file that is still open.
    fn remove(&self, name: &str) {
        for _ in 0..100 {
            if std::fs::remove_file(self.path(name)).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::fs::remove_file(self.path(name)).expect(name);
    }

    fn open(&self, name: &str) -> Connection {
        Connection::open(self.path(name)).expect("open")
    }

    /// Everything the tool suggests, every table whole, then `rules`.
    async fn plan(&self, rules: &[(&str, &str, MaskKind)]) -> CopyPlan {
        let found = inspect(&profile(&self.path("source.db")), &CopyCancel::default())
            .await
            .expect("inspect");
        let mut plan = new_plan(&found.schema);
        found.fill(&mut plan);
        for table in plan.tables.values_mut() {
            table.rows = RowMode::All;
        }
        for (table, column, kind) in rules {
            plan.tables
                .get_mut(*table)
                .expect("table")
                .columns
                .insert((*column).into(), ColumnRule::new(*kind));
        }
        plan
    }

    fn request(&self, plan: CopyPlan) -> CopyRequest {
        CopyRequest {
            source: profile(&self.path("source.db")),
            plan,
            key: key(),
            target: CopyTarget::Database {
                profile: Box::new(profile(&self.path("target.db"))),
                production: false,
            },
            create_structure: true,
            replace_rows: false,
            undo_on_leak: true,
        }
    }
}

fn profile(path: &Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "masked copy review test",
        path.to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;
    profile
}

fn key() -> MaskKey {
    MaskKey::new("independent review secret").expect("key")
}

async fn run(request: &CopyRequest) -> StudioResult<CopyOutcome> {
    let (events, _keep) = unbounded_channel();
    run_copy(&Services::new(), request, &CopyCancel::default(), &events).await
}

fn texts(db: &Connection, sql: &str) -> Vec<String> {
    let mut statement = db.prepare(sql).expect(sql);
    statement
        .query_map([], |row| row.get(0))
        .expect(sql)
        .collect::<Result<_, _>>()
        .expect(sql)
}

fn said(outcome: &CopyOutcome) -> String {
    let lines: Vec<&str> = outcome
        .warnings
        .iter()
        .chain(&outcome.points)
        .map(|warning| warning.fallback())
        .collect();
    lines.join("\n")
}

const DEMO: &str = "CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR(80), prefs TEXT);
     INSERT INTO people VALUES (1, 'Mariazel Quintovic', '{\"mlopez\": {\"theme\": \"dark\"}, \"maria\": 1}');";

fn blocked_or_named(problems: &[masked_copy::Problem], part: &str) -> bool {
    problems
        .iter()
        .any(|problem| problem.message.fallback().contains(part))
}

#[tokio::test]
async fn every_json_field_name_that_is_copied_is_named() {
    let files = Files::new(DEMO);
    let plan = files
        .plan(&[
            ("people", "name", MaskKind::FullName),
            ("people", "prefs", MaskKind::Json),
        ])
        .await;
    let schema = load_schema(&profile(&files.path("source.db")))
        .await
        .expect("schema");
    assert!(blocked_or_named(&plan.check(&schema, None), "field names"));
    let outcome = run(&files.request(plan)).await.expect("run");
    let said = said(&outcome);
    for name in ["mlopez (1)", "maria (1)", "theme (1)"] {
        assert!(said.contains(name), "{name}: {said}");
    }
}

#[tokio::test]
async fn approved_field_names_stay_and_the_others_can_be_masked() {
    let files = Files::new(&format!(
        "{DEMO} CREATE TABLE log (id INTEGER PRIMARY KEY, entry VARCHAR(80)); INSERT INTO log VALUES (1, '{{\"by\": \"maria\"}}');"
    ));
    let plan = files
        .plan(&[
            ("people", "name", MaskKind::FullName),
            ("people", "prefs", MaskKind::Json),
            ("log", "entry", MaskKind::Keep),
        ])
        .await;
    let path = files.path("plan.toml");
    plan.save(&path).expect("save");
    let text = std::fs::read_to_string(&path).expect("plan");
    let approved = text.replace(
        "prefs = \"json\"",
        "prefs = { mask = \"json\", fields = [\"theme\"], mask_fields = true }",
    );
    assert_ne!(text, approved, "{text}");
    std::fs::write(&path, approved).expect("write");
    let mut plan = CopyPlan::load(&path).expect("load");
    // The masked name is looked for in the rest of the copy.
    let outcome = run(&files.request(plan.clone())).await.expect("run");
    assert!(!outcome.kept, "maria is still in log.entry");
    plan.tables.get_mut("log").expect("log").rows = RowMode::None;
    files.remove("target.db");
    let outcome = run(&files.request(plan)).await.expect("run");
    assert!(outcome.kept);
    let copied = texts(&files.open("target.db"), "SELECT prefs FROM people").concat();
    assert!(copied.contains("theme"), "{copied}");
    assert!(
        !copied.contains("mlopez") && !copied.contains("maria"),
        "{copied}"
    );
}

/// Runs a script the way a client does that goes on after errors and takes
/// trigger bodies apart, so that their `END` arrives as a `COMMIT`.
fn run_ignoring_errors(db: &Connection, script: &str) -> usize {
    let mut units = Vec::new();
    let mut splitter = StreamSplitter::new(DatabaseType::Sqlite.family());
    splitter.push(script, &mut units);
    let _ = splitter.finish(&mut units);
    units
        .iter()
        .filter(|unit| db.execute_batch(&unit.text).is_err())
        .count()
}

#[tokio::test]
async fn a_script_changes_nothing_when_the_client_ignores_errors() {
    // No keys, so nothing but the script itself can refuse a second row.
    let files = Files::new(
        "CREATE TABLE notes (body VARCHAR(80)); INSERT INTO notes VALUES ('one');
         CREATE VIEW bodies AS SELECT body FROM notes;
         CREATE TRIGGER count_up AFTER DELETE ON notes BEGIN SELECT 1; END;",
    );
    let plan = files.plan(&[("notes", "body", MaskKind::Keep)]).await;
    for create_structure in [true, false] {
        let path = files.path(&format!("copy-{create_structure}.sql"));
        let mut request = files.request(plan.clone());
        request.create_structure = create_structure;
        request.target = CopyTarget::Script {
            path: path.clone(),
            overwrite: false,
        };
        run(&request).await.expect("script");
        let script = std::fs::read_to_string(&path).expect("script");
        let everything = |db: &Connection| {
            let mut all = texts(db, "SELECT name FROM main.sqlite_master ORDER BY name");
            all.extend(texts(db, "SELECT body FROM notes"));
            all
        };
        let source = files.open("source.db");
        let before = everything(&source);
        assert!(run_ignoring_errors(&source, &script) > 0);
        drop(source);
        let source = files.open("source.db");
        assert_eq!(everything(&source), before, "create {create_structure}");

        let other = files.open(&format!("other-{create_structure}.db"));
        other
            .execute_batch("CREATE TABLE orders (id INTEGER); INSERT INTO orders VALUES (7);")
            .expect("another database");
        if create_structure {
            assert!(run_ignoring_errors(&other, &script) > 0);
            let left = texts(&other, "SELECT name FROM main.sqlite_master");
            assert_eq!(left, ["orders"], "nothing was created");
            other.execute_batch(&script).expect_err("stops");
        }
        let empty = files.open(&format!("empty-{create_structure}.db"));
        if !create_structure {
            empty
                .execute_batch("CREATE TABLE notes (body VARCHAR(80))")
                .expect("table");
        }
        empty.execute_batch(&script).expect("an empty database");
        assert_eq!(texts(&empty, "SELECT body FROM notes"), ["one"]);
    }
}

#[tokio::test]
async fn names_in_kept_text_are_found_or_mentioned() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR(80));
         INSERT INTO people VALUES (1, 'Mariazel Quintovic'), (2, '王小明');
         CREATE TABLE log (id INTEGER PRIMARY KEY, note VARCHAR(80));
         INSERT INTO log VALUES (1, 'Quintovic called back');",
    );
    let plan = files
        .plan(&[
            ("people", "name", MaskKind::FullName),
            ("log", "note", MaskKind::Keep),
        ])
        .await;
    let outcome = run(&files.request(plan.clone())).await.expect("run");
    let words = said(&outcome);
    assert!(words.contains("people.name"), "part of a name: {words}");
    assert!(words.contains("log.note"), "kept text: {words}");

    files
        .open("source.db")
        .execute_batch("INSERT INTO log VALUES (2, '昨天王小明打电话来了')")
        .expect("row");
    files.remove("target.db");
    let outcome = run(&files.request(plan)).await.expect("run");
    assert!(!outcome.kept, "a Chinese name in a sentence");
}

#[tokio::test]
async fn definitions_with_masked_values_and_what_uses_a_left_out_view_are_named() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, rep VARCHAR(80) DEFAULT 'Mariazel Quintovic');
         INSERT INTO people VALUES (1, 'Mariazel Quintovic');
         CREATE VIEW z_secret AS SELECT id FROM people WHERE 'a' = 'password=hunter2222';
         CREATE VIEW a_uses AS SELECT id FROM z_secret;",
    );
    let plan = files.plan(&[("people", "rep", MaskKind::FullName)]).await;
    let outcome = run(&files.request(plan)).await.expect("run");
    let words = said(&outcome);
    assert!(words.contains("masked in people.rep"), "{words}");
    assert!(words.contains("a_uses"), "{words}");
    let views = texts(
        &files.open("target.db"),
        "SELECT name FROM sqlite_master WHERE type = 'view'",
    );
    assert!(views.is_empty(), "{views:?}");
}

#[tokio::test]
async fn a_shift_by_a_computed_column_and_text_in_a_number_column_are_named() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, born DATE, twice INTEGER GENERATED ALWAYS AS (id * 2) VIRTUAL, extension INTEGER);
         INSERT INTO people (id, born, extension) VALUES (1, '1980-01-02', 'ask Ana');",
    );
    let mut plan = files.plan(&[("people", "extension", MaskKind::Keep)]).await;
    let columns = &mut plan.tables.get_mut("people").expect("people").columns;
    let mut rule = ColumnRule::new(MaskKind::DateShift);
    rule.by = Some("twice".into());
    columns.insert("born".into(), rule);
    let schema = load_schema(&profile(&files.path("source.db")))
        .await
        .expect("schema");
    let problems = plan.check(&schema, None);
    assert!(
        problems
            .iter()
            .any(|problem| problem.severity == Severity::Block),
        "the offset would silently be another one"
    );
    let columns = &mut plan.tables.get_mut("people").expect("people").columns;
    columns.insert("born".into(), ColumnRule::new(MaskKind::DateShift));
    let outcome = run(&files.request(plan)).await.expect("run");
    let words = said(&outcome);
    assert!(words.contains("people.extension"), "{words}");
}

#[test]
fn negative_digits_stay_apart() {
    let mut column = Column::new("c", "integer", TypeClass::Integer);
    column.unique = true;
    let masker = Masker::new(&ColumnRule::new(MaskKind::Format), Shape::of(&column)).expect("fits");
    let masked: std::collections::BTreeSet<String> = (-9..=9)
        .map(|number| format!("{:?}", masker.apply(&key(), &CellValue::I64(number), None)))
        .collect();
    assert_eq!(masked.len(), 19);
}

/// SQLite's checks are not read beforehand, so a mask can break one. The copy
/// must then fail as a whole, in a script too, whatever the client does after
/// an error.
#[tokio::test]
async fn a_mask_that_breaks_a_check_leaves_no_rows_behind() {
    let files = Files::new(
        "CREATE TABLE plans (id INTEGER PRIMARY KEY, n INTEGER);
         CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT CHECK (email LIKE '%@realcompany.test'), plan INTEGER REFERENCES plans(id));
         INSERT INTO plans VALUES (1, 5), (2, 6);
         INSERT INTO people VALUES (1, 'ann@realcompany.test', 1), (2, 'bob@realcompany.test', 2);",
    );
    let before = std::fs::read(files.path("source.db")).expect("source");
    let rows = "SELECT CAST((SELECT count(*) FROM plans) + (SELECT count(*) FROM people) AS TEXT)";
    let plan = files.plan(&[("people", "email", MaskKind::Email)]).await;
    let mut request = files.request(plan);

    let error = run(&request).await.expect_err("the check").to_string();
    assert!(error.contains("people"), "{error}");
    assert!(!error.contains("realcompany"), "{error}");
    assert_eq!(texts(&files.open("target.db"), rows), ["0"]);

    // The tables are there by now, so the script brings rows only.
    for create_structure in [true, false] {
        let path = files.path(&format!("copy-{create_structure}.sql"));
        request.create_structure = create_structure;
        request.target = CopyTarget::Script {
            path: path.clone(),
            overwrite: false,
        };
        run(&request).await.expect("script");
        let script = std::fs::read_to_string(&path).expect("script");
        let mut names = vec![format!("new-{create_structure}.db")];
        if !create_structure {
            names.push("target.db".into());
        }
        for name in names {
            let target = files.open(&name);
            assert!(run_ignoring_errors(&target, &script) > 0, "{name}");
            let filled = texts(&target, "SELECT name FROM main.sqlite_master")
                .iter()
                .any(|table| table == "plans");
            if filled {
                assert_eq!(texts(&target, rows), ["0"], "{name}");
            }
        }
        let stopping = files.open(&format!("stopping-{create_structure}.db"));
        assert!(stopping.execute_batch(&script).is_err());
    }
    assert_eq!(
        std::fs::read(files.path("source.db")).expect("source"),
        before
    );
}
