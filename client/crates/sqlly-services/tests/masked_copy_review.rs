//! Faults an independent review found in Masked Copy, each through the real
//! path: a source file, a plan, a run and its leak check.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sqlly_core::StudioResult;
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, MaskRule, RuleScope, SecretProvider, SecretRef,
};
use sqlly_services::Services;
use sqlly_services::masked_copy::mask::{Masked, Masker, Shape};
use sqlly_services::masked_copy::suggest::new_plan;
use sqlly_services::masked_copy::{
    Column, ColumnRule, CopyCancel, CopyOutcome, CopyPlan, CopyRequest, CopyTarget, MaskKey,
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

fn masked(kind: MaskKind, class: TypeClass, text: &str) -> String {
    let column = Column::new("c", "text", class);
    let masker = Masker::new(&ColumnRule::new(kind), Shape::of(&column)).expect("fits");
    match masker.apply(&key(), &CellValue::String(text.into()), None) {
        Masked::Changed(CellValue::String(text)) => text,
        other => panic!("{kind:?} left {text:?} as {other:?}"),
    }
}

/// Words and numbers somebody could be recognised by.
fn pieces(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|piece| piece.chars().count() >= 4 || !piece.is_ascii() && !piece.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[test]
fn no_mask_lets_part_of_the_original_through() {
    const VALUES: &[&str] = &[
        "Mariazel Quintovic 212-867-5309",
        "212-867-5309 ext. Mariazel",
        "+1 (212) 867-5309 x4477 (Quintovic)",
        "Quintovic <mariazel.q@quintovic.org>",
        "Mariazel said: mail josé.ñandú@quintovic.org or call",
        "٠١٢٣٤٥٦٧٨٩",
        "212-867-5309 ٤٥٦٧",
        "山田太郎 090-1234-5678",
        "1980-02-03 Mariazel",
        "born 1980-02-03",
        "6f9619ff8b86d011b42d00cf4fc964ff",
        "6F9619FF-8B86-D011-B42D-00CF4FC964FF",
    ];
    for kind in MaskKind::ALL {
        let class = match kind {
            MaskKind::DateShift => TypeClass::Date,
            MaskKind::Json => TypeClass::Json,
            // Redact only takes out patterns and is reported in every run.
            MaskKind::Undecided
            | MaskKind::Keep
            | MaskKind::Follow
            | MaskKind::Null
            | MaskKind::Constant
            | MaskKind::Pick
            | MaskKind::Redact => continue,
            _ => TypeClass::Text,
        };
        for value in VALUES {
            let result = masked(kind, class, value).to_lowercase();
            for piece in pieces(value) {
                assert!(
                    !result.contains(&piece),
                    "{kind:?} kept {piece:?} of {value:?}: {result:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_name_in_a_phone_column_does_not_arrive() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, phone TEXT);
         INSERT INTO people VALUES (1, 'Mariazel Quintovic 212-867-5309'), (2, '212-867-5310 ext. Quintovic'), (3, '212-867-5311');",
    );
    let outcome = run(&files.request(files.plan(&[]).await))
        .await
        .expect("run");
    assert!(outcome.kept);
    let phones = texts(
        &files.open("target.db"),
        "SELECT phone FROM people ORDER BY id",
    );
    for phone in &phones {
        for piece in ["Mariazel", "Quintovic", "867-53"] {
            assert!(!phone.contains(piece), "{phones:?}");
        }
    }
}

#[tokio::test]
async fn text_redact_leaves_behind_is_counted() {
    let files = Files::new(
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
         INSERT INTO notes VALUES (1, 'Mariazel Quintovic, 212-867-5309'), (2, '212-867-5309');",
    );
    let plan = files.plan(&[("notes", "body", MaskKind::Redact)]).await;
    let outcome = run(&files.request(plan)).await.expect("run");
    let said = said(&outcome);
    assert!(
        said.contains("notes.body") && said.contains(" 1 "),
        "{said}"
    );
}

#[tokio::test]
async fn phone_numbers_kept_as_numbers_are_asked_about_and_reported() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, a DECIMAL(12,0), b DOUBLE, c INTEGER, price DECIMAL(9,2), assigned_to VARCHAR(40), handler VARCHAR(40));
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO people SELECT i, 2128675000 + i, 2128676000.0 + i, 2128677000 + i, i * 1.5, 'mquintovic' || (i % 3), 'jsmith' || (i % 3) FROM n;",
    );
    let mut plan = files.plan(&[]).await;
    let columns = &plan.tables["people"].columns;
    for column in ["a", "b", "c", "assigned_to"] {
        assert_eq!(columns[column].mask, MaskKind::Undecided, "{column}");
    }
    assert_eq!(columns["price"].mask, MaskKind::Keep);
    assert_eq!(columns["handler"].mask, MaskKind::Keep);
    // Kept on a guess: the check and the result both name it.
    let schema = load_schema(&profile(&files.path("source.db")))
        .await
        .expect("schema");
    let listed = plan
        .check(&schema, None)
        .iter()
        .any(|problem| problem.message.fallback().contains("handler"));
    assert!(listed, "the check does not list a guess nobody looked at");
    for column in ["a", "b", "c", "assigned_to"] {
        plan.tables
            .get_mut("people")
            .expect("people")
            .columns
            .insert(column.into(), ColumnRule::new(MaskKind::Keep));
    }
    let outcome = run(&files.request(plan)).await.expect("run");
    let said = said(&outcome);
    for column in ["people.a", "people.b", "people.c", "handler"] {
        assert!(said.contains(column), "{column}: {said}");
    }
}

#[tokio::test]
async fn personal_field_names_in_json_are_masked_and_looked_for() {
    let files = Files::new(
        r#"CREATE TABLE prefs (id INTEGER PRIMARY KEY, data JSON);
           CREATE TABLE logs (id INTEGER PRIMARY KEY, line TEXT);
           INSERT INTO prefs VALUES (1, '{"mariazel.q@quintovic.org": {"theme": "dark"}, "Mariazel Quintovic": 1, "212-867-5309": 2}');
           INSERT INTO logs VALUES (1, 'opened by mariazel.q@quintovic.org');"#,
    );
    let plan = files
        .plan(&[
            ("prefs", "data", MaskKind::Json),
            ("logs", "line", MaskKind::Keep),
        ])
        .await;
    let mut request = files.request(plan);
    request.undo_on_leak = false;
    let outcome = run(&request).await.expect("run");
    let data = texts(&files.open("target.db"), "SELECT data FROM prefs").remove(0);
    for piece in ["quintovic", "Quintovic", "Mariazel", "867-5309"] {
        assert!(!data.contains(piece), "{data}");
    }
    assert!(data.contains("theme"), "{data}");
    assert!(said(&outcome).contains("prefs.data"), "{}", said(&outcome));
    assert!(
        outcome
            .leaks
            .findings
            .iter()
            .any(|leak| leak.table == "logs"),
        "{:?}",
        outcome.leaks
    );
}

#[tokio::test]
async fn an_escaped_name_in_kept_json_is_found() {
    let files = Files::new(
        r#"CREATE TABLE people (id INTEGER PRIMARY KEY, full_name TEXT);
           CREATE TABLE logs (id INTEGER PRIMARY KEY, data TEXT);
           INSERT INTO people VALUES (1, 'Zoë Quintovic');
           INSERT INTO logs VALUES (1, '{"by": "Zo\u00eb Quintovic"}');"#,
    );
    let plan = files.plan(&[("logs", "data", MaskKind::Keep)]).await;
    let outcome = run(&files.request(plan)).await.expect("run");
    assert!(!outcome.kept, "{:?}", outcome.leaks);
}

#[tokio::test]
async fn values_that_differ_only_by_case_stay_apart() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, code TEXT NOT NULL UNIQUE);
         INSERT INTO people VALUES (1, 'Mz@Quintovic.org', 'AbC1'), (2, 'mz@quintovic.org', 'aBc1'), (3, ' mz@quintovic.org', 'ABC1');
         CREATE TABLE seats (tenant INTEGER, login TEXT, PRIMARY KEY (tenant, login));
         INSERT INTO seats VALUES (1, 'Mz'), (2, 'mz'), (1, 'other');
         CREATE TABLE loose (name TEXT COLLATE NOCASE UNIQUE);
         INSERT INTO loose VALUES ('Mz'), ('other');",
    );
    let plan = files
        .plan(&[
            ("people", "code", MaskKind::Format),
            ("seats", "login", MaskKind::Email),
            ("loose", "name", MaskKind::Email),
        ])
        .await;
    let outcome = run(&files.request(plan)).await.expect("valid data copies");
    assert_eq!(outcome.rows, 8);
    let target = files.open("target.db");
    assert_eq!(texts(&target, "SELECT DISTINCT email FROM people").len(), 3);
}

#[tokio::test]
async fn rows_are_replaced_when_the_database_restricts_deletes() {
    const TABLES: &str = "CREATE TABLE a_parent (id INTEGER PRIMARY KEY);
         CREATE TABLE b_child (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES a_parent(id) ON DELETE RESTRICT);
         INSERT INTO a_parent VALUES (1), (2); INSERT INTO b_child VALUES (1, 1), (2, 2);";
    let files = Files::new(TABLES);
    files
        .open("target.db")
        .execute_batch(&TABLES.replace("(2, 2)", "(3, 2)"))
        .expect("target");
    let mut request = files.request(files.plan(&[]).await);
    request.create_structure = false;
    request.replace_rows = true;
    let outcome = run(&request).await.expect("replace");
    assert_eq!(outcome.rows, 4);

    // A circle has no order that works: refused before anything is touched.
    const CIRCLE: &str =
        "CREATE TABLE a (id INTEGER PRIMARY KEY, b_id INTEGER REFERENCES b(id) ON DELETE RESTRICT);
         CREATE TABLE b (id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a(id) ON DELETE RESTRICT);
         INSERT INTO a VALUES (1, NULL); INSERT INTO b VALUES (1, 1); UPDATE a SET b_id = 1;";
    let files = Files::new(CIRCLE);
    files
        .open("target.db")
        .execute_batch(CIRCLE)
        .expect("target");
    let mut request = files.request(files.plan(&[]).await);
    request.create_structure = false;
    request.replace_rows = true;
    let error = run(&request).await.expect_err("a circle").to_string();
    assert!(
        error.contains("Nothing was changed") && !error.contains("rolled back"),
        "{error}"
    );
}

#[test]
fn a_32_digit_key_keeps_its_length() {
    for value in [
        "6f9619ff8b86d011b42d00cf4fc964ff",
        "6F9619FF8B86D011B42D00CF4FC964FF",
        "{6f9619ff-8b86-d011-b42d-00cf4fc964ff}",
    ] {
        let result = masked(MaskKind::Format, TypeClass::Text, value);
        assert_eq!(result.len(), value.len(), "{result}");
        assert_ne!(result, value);
        assert_eq!(result.contains('-'), value.contains('-'));
        assert_eq!(
            result.chars().any(|c| c.is_ascii_uppercase()),
            value.starts_with("6F")
        );
    }
}

#[tokio::test]
async fn the_check_and_the_run_agree_on_an_undecided_parent() {
    let files = Files::new(
        "CREATE TABLE customers (code TEXT PRIMARY KEY);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_code TEXT REFERENCES customers(code));
         INSERT INTO customers VALUES ('north'), ('south'); INSERT INTO orders VALUES (1, 'north');",
    );
    let mut plan = files
        .plan(&[("customers", "code", MaskKind::Undecided)])
        .await;
    plan.tables.get_mut("customers").expect("customers").rows = RowMode::None;
    let schema = load_schema(&profile(&files.path("source.db")))
        .await
        .expect("schema");
    let blocked = plan
        .check(&schema, None)
        .iter()
        .any(|problem| problem.severity == Severity::Block);
    assert!(blocked, "the check passes a plan that cannot run");
    run(&files.request(plan)).await.expect_err("undecided");
    let target = files.open("target.db");
    assert!(texts(&target, "SELECT name FROM sqlite_master").is_empty());
}

#[tokio::test]
async fn a_long_text_copied_in_part_is_not_passed_over() {
    let story = "Mariazel Quintovic called about the lost parcel. ".repeat(12);
    let files = Files::new(&format!(
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
         CREATE TABLE logs (id INTEGER PRIMARY KEY, line TEXT);
         INSERT INTO notes VALUES (1, '{story}');
         INSERT INTO logs VALUES (1, 'copy: {story}');"
    ));
    let plan = files
        .plan(&[
            ("notes", "body", MaskKind::Filler),
            ("logs", "line", MaskKind::Keep),
        ])
        .await;
    let outcome = run(&files.request(plan)).await.expect("run");
    assert!(
        !outcome.leaks.findings.is_empty() || outcome.leaks.whole_only > 0,
        "a clean report about a value that was not searched for"
    );
}

#[test]
fn an_array_takes_no_text_mask() {
    for sql_type in ["array", "hstore", "inet", "int4range"] {
        let mut column = Column::new("emails", sql_type, TypeClass::Other);
        column.nullable = false;
        for kind in [
            MaskKind::Email,
            MaskKind::Filler,
            MaskKind::Phone,
            MaskKind::Format,
        ] {
            assert!(
                Masker::new(&ColumnRule::new(kind), Shape::of(&column)).is_err(),
                "{kind:?} on {sql_type}"
            );
        }
        let samples = vec![CellValue::String("{mz@quintovic.org}".into())];
        let found = sqlly_services::masked_copy::suggest::suggest(&column, &samples);
        assert_eq!(found.rule.mask, MaskKind::Undecided, "{sql_type}");
    }
}

#[tokio::test]
async fn a_script_stops_in_a_database_that_is_not_empty() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT NOT NULL);
         INSERT INTO people VALUES (1, 'mz@quintovic.org');",
    );
    let plan = files.plan(&[]).await;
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
        let source = files.open("source.db");
        source
            .execute_batch(&script)
            .expect_err("the source is not empty");
        assert_eq!(
            texts(&source, "SELECT email FROM people"),
            ["mz@quintovic.org"]
        );
        let empty = files.open(&format!("empty-{create_structure}.db"));
        if !create_structure {
            empty
                .execute_batch("CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT NOT NULL)")
                .expect("table");
        }
        empty.execute_batch(&script).expect("an empty database");
        assert_eq!(texts(&empty, "SELECT email FROM people").len(), 1);

        request.replace_rows = true;
        request.create_structure = false;
        request.target = CopyTarget::Script {
            path: files.path("replace.sql"),
            overwrite: true,
        };
        run(&request).await.expect_err("a script that deletes rows");
    }
}

#[tokio::test]
async fn personal_text_and_passwords_in_the_structure_are_reported() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, owner TEXT DEFAULT 'mz@quintovic.org');
         CREATE VIEW vip AS SELECT * FROM people WHERE owner = 'boss@quintovic.org';",
    );
    let plan = files.plan(&[("people", "owner", MaskKind::Email)]).await;
    let outcome = run(&files.request(plan)).await.expect("run");
    let said = said(&outcome);
    assert!(
        said.contains("TABLE people: its DEFAULT") && said.contains("VIEW vip: the definition"),
        "{said}"
    );
    // Both are in the copy, so both need somebody's agreement.
    assert!(outcome.unapproved());
    assert_eq!(outcome.acceptable.len(), 2);
}

/// A copy is committed, which a connection that rolls everything back must
/// never see. The missing source shows that nothing was read first.
#[tokio::test]
async fn a_target_that_rolls_everything_back_is_refused_first() {
    let files = Files::new("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);");
    let mut request = files.request(files.plan(&[]).await);
    let CopyTarget::Database { profile, .. } = &mut request.target else {
        panic!("a database");
    };
    profile.auto_wrap_rollback = true;
    files.remove("source.db");
    let error = run(&request).await.expect_err("refused").to_string();
    assert!(error.contains("rolls back everything"), "{error}");
    for name in ["source.db", "target.db"] {
        assert!(!files.path(name).exists(), "{name}");
    }
}

/// `user*` lets people see `user_id`, not whatever a table of users holds.
#[tokio::test]
async fn an_exemption_for_one_column_covers_no_other() {
    let files = Files::new(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, user_pin INTEGER, password INTEGER);
         CREATE TABLE history (id INTEGER PRIMARY KEY, \"users.password\" INTEGER);",
    );
    let mut source = profile(&files.path("source.db"));
    let rule = |pattern: &str| MaskRule {
        pattern: pattern.into(),
        scope: RuleScope::ColumnName,
    };
    source.masking.include = vec![rule("*password*"), rule("*pin")];
    source.masking.exclude = vec![rule("user*")];
    let schema = load_schema(&source).await.expect("schema");
    let mut hidden: Vec<String> = schema
        .tables
        .values()
        .flat_map(|table| table.columns.iter().map(move |column| (table, column)))
        .filter(|(_, column)| column.display_masked)
        .map(|(table, column)| format!("{}: {}", table.id, column.name))
        .collect();
    hidden.sort();
    assert_eq!(hidden, ["history: users.password", "users: password"]);
}

/// SQLite reads an integer key as `rowid` too. That name can pick rows, but
/// brings no original key into the copy, and is no column of a plan.
#[tokio::test]
async fn a_masked_key_stays_masked_under_its_second_name() {
    let files = Files::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, n INTEGER);
         CREATE VIEW keys AS SELECT rowid AS a, oid AS b, _rowid_ AS c FROM people;
         INSERT INTO people VALUES (7310001, 1), (7310002, 2), (7310003, 3);",
    );
    let mut plan = files.plan(&[("people", "id", MaskKind::Format)]).await;
    let people = plan.tables.get_mut("people").expect("people");
    people.rows = RowMode::Start;
    people.condition = Some("rowid <= 7310002".into());
    run(&files.request(plan.clone())).await.expect("copy");
    let copy = files.open("target.db");
    let count = |sql: &str| -> i64 { copy.query_row(sql, [], |row| row.get(0)).expect(sql) };
    assert_eq!(count("SELECT count(*) FROM keys"), 2);
    assert_eq!(
        count(
            "SELECT count(*) FROM keys WHERE a IN (7310001, 7310002) OR b IN (7310001, 7310002) OR c IN (7310001, 7310002)"
        ),
        0
    );

    plan.tables
        .get_mut("people")
        .expect("people")
        .columns
        .insert("rowid".into(), ColumnRule::new(MaskKind::Format));
    // Windows does not delete a file this test still has open.
    drop(copy);
    files.remove("target.db");
    let error = run(&files.request(plan)).await.expect_err("refused");
    assert!(error.to_string().contains("Problems to fix"), "{error}");
}
