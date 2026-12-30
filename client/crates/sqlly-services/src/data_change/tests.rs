//! The whole flow against real SQLite and DuckDB files, plus failures a real
//! engine will not produce on demand, injected between it and the runner.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, MaskRule, RuleScope, SecretProvider, SecretRef,
    SqlParam, StudioError, StudioResult,
};
use tokio_util::sync::CancellationToken;

use super::preview::preview_on;
use super::request::{Decision, address};
use super::run::{probe, run_on, settle_on, settled};
use super::session::{ChangeSession, Connector, Mark, ProfileConnector};
use super::undo::undo_preview_on;
use super::*;
use crate::masking::MaskingRules;

struct World {
    _dir: tempfile::TempDir,
    profile: ConnectionProfile,
    store: ChangeStore,
    author: Identity,
    colleague: Identity,
    /// The author's list, naming the colleague.
    people: People,
}

const SCHEMA: &str = "CREATE TABLE orders (id INTEGER PRIMARY KEY, status VARCHAR, total DECIMAL(10,2), note VARCHAR);\
INSERT INTO orders VALUES (1, 'open', 10.50, 'it''s; fine'), (2, 'open', 20, NULL), (3, 'paid', 30, 'x');";

fn person(name: &str) -> Identity {
    Identity::load_or_create(&MemorySecrets::default(), name).unwrap()
}

async fn world(db: DatabaseType) -> World {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("shop.db");
    let mut profile = ConnectionProfile::sql_login(
        "shop",
        file.to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = db;
    let store = ChangeStore::new(dir.path().join("history"), Box::<MemorySecrets>::default());
    let author = person("Ada");
    let colleague = person("Grace");
    let mut people = People::default();
    people.add("Grace", &colleague.public_key()).unwrap();
    let world = World {
        _dir: dir,
        profile,
        store,
        author,
        colleague,
        people,
    };
    world.sql(SCHEMA).await;
    world
}

impl World {
    async fn session(&self) -> Box<dyn ChangeSession> {
        ProfileConnector(self.profile.clone()).open().await.unwrap()
    }

    async fn sql(&self, sql: &str) {
        self.session().await.batch(sql).await.unwrap();
    }

    async fn rows(&self) -> String {
        let rows = self
            .session()
            .await
            .query(
                "SELECT CAST(id AS VARCHAR), status, CAST(total AS VARCHAR), COALESCE(note, 'NULL') FROM orders ORDER BY id",
                &[],
            )
            .await
            .unwrap();
        rows.iter()
            .map(|row| {
                row.iter()
                    .map(|c| match c {
                        CellValue::String(s) => s.clone(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    async fn preview(&self, sql: &str) -> Preview {
        super::preview(&self.profile, sql, &PreviewOptions::default())
            .await
            .unwrap()
    }

    fn request_from(&self, preview: &Preview, second_person: bool) -> ChangeRequest {
        ChangeRequest::create(
            RequestDraft {
                reason: "Customer asked".into(),
                ticket: Some("SUP-1".into()),
                second_person,
                valid_hours: 24,
                target: preview.target.clone(),
                change: preview.change.clone(),
                effect: preview.effect.clone(),
            },
            &self.author,
        )
        .unwrap()
    }

    async fn request(&self, sql: &str, second_person: bool) -> ChangeRequest {
        let preview = self.preview(sql).await;
        self.request_from(&preview, second_person)
    }

    fn context(&self) -> RunContext<'_> {
        RunContext {
            store: &self.store,
            people: &self.people,
            me: Some(&self.author),
            require_second_person: false,
            ran_by: "Ada".into(),
            undo_copy: UndoCopy::Encrypted,
            restore_from: None,
            masks: Masks::new(MaskingRules::default(), &self.profile),
            cancel: CancellationToken::new(),
        }
    }

    async fn run(&self, request: &ChangeRequest) -> ChangeResult<RunReport> {
        run(&self.profile, request, self.context()).await
    }

    async fn undo(&self, id: uuid::Uuid) -> ChangeResult<RunReport> {
        let images = self.store.images(id)?;
        let preview = undo_preview(&self.profile, &images, &PreviewOptions::default()).await?;
        self.run(&self.request_from(&preview, false)).await
    }
}

const BEFORE: &str = "1,open,10.5,it's; fine|2,open,20,NULL|3,paid,30,x";

fn normal(rows: String) -> String {
    rows.replace("10.50", "10.5").replace(".00", "")
}

fn key<T: std::fmt::Debug>(result: ChangeResult<T>) -> String {
    short(&result.unwrap_err())
}

fn short(error: &ChangeError) -> String {
    let key = error.key().unwrap_or_default();
    key.rsplit('.').next().unwrap().to_string()
}

fn rolled_back(report: ChangeResult<RunReport>) -> String {
    match report.unwrap().outcome {
        RunOutcome::RolledBack(error) => short(&error),
        other => panic!("expected a rollback, got {other:?}"),
    }
}

#[tokio::test]
async fn an_update_and_a_delete_can_be_undone() {
    for db in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
        let w = world(db).await;
        for sql in [
            "UPDATE orders SET status = 'void', total = total * 2, note = NULL WHERE status = 'open'",
            "DELETE FROM orders WHERE id < 3",
        ] {
            let preview = w.preview(sql).await;
            assert_eq!(preview.effect.row_count, 2, "{db:?} {sql}");
            assert_eq!(normal(w.rows().await), BEFORE, "a preview writes nothing");
            let report = w.run(&w.request_from(&preview, false)).await.unwrap();
            assert_eq!(report.outcome, RunOutcome::Committed, "{db:?} {sql}");
            assert_ne!(normal(w.rows().await), BEFORE);
            let undone = w.undo(report.run).await.unwrap();
            assert_eq!(undone.outcome, RunOutcome::Committed, "{db:?} {sql}");
            assert_eq!(normal(w.rows().await), BEFORE);
            assert_eq!(
                key(w.undo(report.run).await.and_then(|r| match r.outcome {
                    RunOutcome::RolledBack(e) => Err(e),
                    _ => Ok(r),
                })),
                "undo_conflict"
            );
        }
    }
}

#[tokio::test]
async fn data_that_moved_since_the_review_stops_the_run() {
    let sql = "UPDATE orders SET status = 'void' WHERE status = 'open'";
    for (between, want) in [
        ("INSERT INTO orders VALUES (4, 'open', 1, 'n')", "rows_now"),
        ("UPDATE orders SET status = 'paid' WHERE id = 1", "rows_now"),
        // Even a column the change does not touch.
        ("UPDATE orders SET note = 'new' WHERE id = 1", "drifted"),
        (
            "ALTER TABLE orders ADD COLUMN extra VARCHAR",
            "shape_changed",
        ),
    ] {
        for db in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            let w = world(db).await;
            let request = w.request(sql, false).await;
            w.sql(between).await;
            let moved = w.rows().await;
            assert_eq!(rolled_back(w.run(&request).await), want, "{db:?} {between}");
            assert_eq!(w.rows().await, moved);
        }
    }
}

#[tokio::test]
async fn undo_is_all_or_nothing() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w
        .request(
            "UPDATE orders SET status = 'void' WHERE status = 'open'",
            false,
        )
        .await;
    let run = w.run(&request).await.unwrap().run;
    w.sql("UPDATE orders SET status = 'shipped' WHERE id = 2")
        .await;
    let after = w.rows().await;
    let error = w.undo(run).await.unwrap_err();
    assert_eq!(short(&error), "undo_conflict");
    assert!(error.to_string().contains("id = 2"), "{error}");
    assert!(!error.to_string().contains("id = 1"), "{error}");
    assert_eq!(w.rows().await, after);
    // A later change to a column the run never set is kept, not a conflict.
    w.sql("UPDATE orders SET status = 'void', note = 'later' WHERE id = 2")
        .await;
    assert_eq!(w.undo(run).await.unwrap().outcome, RunOutcome::Committed);
    assert_eq!(normal(w.rows().await), BEFORE.replace("NULL", "later"));
}

#[tokio::test]
async fn approval_needs_a_second_trusted_person() {
    let w = world(DatabaseType::Sqlite).await;
    let sql = "DELETE FROM orders WHERE id = 1";
    let mut request = w.request(sql, true).await;
    assert_eq!(key(w.run(&request).await), "not_approved");
    assert_eq!(key(request.decide(&w.author, true, "")), "own_request");

    // A stranger's signature is valid but does not count.
    let mut stranger = request.clone();
    stranger.decide(&person("Grace"), true, "").unwrap();
    assert_eq!(key(w.run(&stranger).await), "unknown_approver");

    // The author's second key, listed under the author's own name.
    let second_key = person("Ada");
    let mut own = request.clone();
    own.decide(&second_key, true, "").unwrap();
    let mut people = w.people.clone();
    people.add(" ada ", &second_key.public_key()).unwrap();
    let mut context = w.context();
    context.people = &people;
    assert_eq!(key(run(&w.profile, &own, context).await), "not_approved");

    // A trusted rejection wins over an approval, in either order.
    let mut rejected = request.clone();
    rejected.decide(&w.colleague, false, "wrong row").unwrap();
    rejected.decide(&w.colleague, true, "").unwrap();
    assert_eq!(key(w.run(&rejected).await), "rejected");

    request.decide(&w.colleague, true, "looks right").unwrap();
    // On a computer that does not know the author.
    let mut context = w.context();
    let other = person("Linus");
    context.me = Some(&other);
    assert_eq!(
        key(run(&w.profile, &request, context).await),
        "unknown_author"
    );
    assert_eq!(normal(w.rows().await), BEFORE);

    // The connection only takes approved changes, and this is one.
    let mut guarded = w.profile.clone();
    guarded.require_approved_changes = true;
    let report = run(&guarded, &request, w.context()).await.unwrap();
    assert_eq!(report.outcome, RunOutcome::Committed);
    let history = w.store.history().unwrap();
    assert_eq!(history.last().unwrap().approver.as_deref(), Some("Grace"));
    assert_eq!(key(w.run(&request).await), "already_run");

    // Another computer has no such history, but the file says so.
    request.receipts.extend(report.receipt);
    let request = ChangeRequest::parse(&request.to_json().unwrap()).unwrap();
    let elsewhere = ChangeStore::new(w._dir.path().join("other"), Box::<MemorySecrets>::default());
    let mut context = w.context();
    context.store = &elsewhere;
    assert_eq!(key(run(&w.profile, &request, context).await), "already_run");
}

#[tokio::test]
async fn the_policy_can_ask_for_approval_the_author_left_out() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let mut profile = w.profile.clone();
    profile.require_approved_changes = true;
    assert_eq!(
        key(run(&profile, &request, w.context()).await),
        "not_approved"
    );
    for (set, want) in [
        (
            (|p: &mut ConnectionProfile| p.block_all_but_select = true) as fn(&mut _),
            "read_only",
        ),
        (
            |p: &mut ConnectionProfile| p.enforce_read_only = true,
            "read_only",
        ),
        (
            |p: &mut ConnectionProfile| p.auto_wrap_rollback = true,
            "rollback_wrap",
        ),
    ] {
        let mut profile = w.profile.clone();
        set(&mut profile);
        assert_eq!(key(run(&profile, &request, w.context()).await), want);
    }
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn any_edit_to_the_file_voids_it() {
    let w = world(DatabaseType::Sqlite).await;
    let mut request = w.request("DELETE FROM orders WHERE id = 1", true).await;
    request.decide(&w.colleague, true, "ok").unwrap();
    let text = request.to_json().unwrap();
    assert_eq!(ChangeRequest::parse(&text).unwrap(), request);

    for (from, to) in [
        ("id = 1", "id = 2"),
        ("\"row_count\": 1", "\"row_count\": 2"),
        ("\"second_person\": true", "\"second_person\": false"),
        ("\"author\": \"Ada\"", "\"author\": \"Eve\""),
        ("\"name\": \"Grace\"", "\"name\": \"Linus\""),
        ("\"comment\": \"ok\"", "\"comment\": \"no\""),
        ("Customer asked", "Customer begged"),
        ("shop.db", "live.db"),
        ("it''s", "its"),
    ] {
        assert!(text.contains(from), "{from}");
        assert_eq!(
            key(ChangeRequest::parse(&text.replace(from, to))),
            "tampered",
            "{from}"
        );
    }
    let extra = text.replacen("\"body\": {", "\"body\": {\n\"note\": 1,", 1);
    assert_eq!(key(ChangeRequest::parse(&extra)), "not_a_request");

    // An approval cannot be moved to another request, nor turned around.
    let mut other = w.request("DELETE FROM orders WHERE id = 1", true).await;
    other.decisions = request.decisions.clone();
    assert_eq!(key(w.run(&other).await), "tampered");
    let mut flipped = w.request("DELETE FROM orders WHERE id = 1", true).await;
    flipped.decide(&w.colleague, false, "").unwrap();
    flipped.decisions[0].approved = true;
    assert_eq!(key(w.run(&flipped).await), "tampered");
    // Nor re-signed by the author under the colleague's name.
    let mut forged = w.request("DELETE FROM orders WHERE id = 1", true).await;
    forged.decide(&person("Grace"), true, "").unwrap();
    let Decision { signed, .. } = &mut forged.decisions[0];
    signed.key = w.colleague.public_key();
    assert_eq!(key(w.run(&forged).await), "tampered");
}

#[tokio::test]
async fn an_expired_request_does_not_run() {
    let w = world(DatabaseType::Sqlite).await;
    let mut request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    request.body.created -= chrono::Duration::hours(48);
    request.body.expires -= chrono::Duration::hours(48);
    request.signed = w.author.sign(&request.body.digest().unwrap());
    assert_eq!(key(w.run(&request).await), "expired");
    request.body.expires += chrono::Duration::days(400);
    request.signed = w.author.sign(&request.body.digest().unwrap());
    assert_eq!(key(w.run(&request).await), "clock");
}

#[tokio::test]
async fn a_request_only_runs_where_it_was_made() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let elsewhere = world(DatabaseType::Sqlite).await;
    let report = run(&elsewhere.profile, &request, w.context()).await;
    assert_eq!(rolled_back(report), "other_target");
    assert_eq!(normal(elsewhere.rows().await), BEFORE);
}

#[tokio::test]
async fn triggers_are_announced_and_caught_when_they_interfere() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TRIGGER stamp AFTER UPDATE ON orders BEGIN UPDATE orders SET note = 'stamped' WHERE id = new.id; END;",
    )
    .await;
    let sql = "UPDATE orders SET status = 'void' WHERE id = 1";
    let request = w.request(sql, false).await;
    assert_eq!(
        request.body.effect.warnings,
        [Warning::Trigger {
            name: "stamp".into()
        }]
    );
    let report = w.run(&request).await.unwrap();
    assert_eq!(report.also_changed, ["note"]);

    // One that overrides the approved value itself.
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TRIGGER fight AFTER UPDATE ON orders WHEN new.status = 'void' BEGIN UPDATE orders SET status = 'open' WHERE id = new.id; END;",
    )
    .await;
    let request = w.request(sql, false).await;
    assert_eq!(rolled_back(w.run(&request).await), "stored_differently");
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn cascades_are_counted() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TABLE lines (id INTEGER PRIMARY KEY, order_id INTEGER REFERENCES orders ON DELETE CASCADE);\
         INSERT INTO lines VALUES (1, 1), (2, 1), (3, 3);",
    )
    .await;
    let mut session = w.session().await;
    session.batch("PRAGMA foreign_keys = ON").await.unwrap();
    let preview = preview_on(
        session.as_mut(),
        &address(&w.profile),
        "DELETE FROM orders WHERE id = 1",
        &PreviewOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        preview.effect.warnings,
        [Warning::Cascade {
            table: "\"lines\"".into(),
            action: "CASCADE".into(),
            rows: Some(2),
        }]
    );
}

#[tokio::test]
async fn unusual_values_survive_a_round_trip() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TABLE odd (a TEXT, b, c REAL, PRIMARY KEY (a, b)) WITHOUT ROWID;\
         INSERT INTO odd VALUES ('k''1', X'00FF', 0.1), ('k2', 9007199254740993, 1e300), \
         ('a' || char(0) || 'b', 'é\n''x''', -1.5), ('', '5', NULL);",
    )
    .await;
    let read = "SELECT group_concat(hex(a) || typeof(b) || quote(b) || quote(c), '/') FROM (SELECT * FROM odd ORDER BY a, b)";
    let before = w.session().await.query(read, &[]).await.unwrap();
    let request = w.request("DELETE FROM odd WHERE 1 = 1", false).await;
    let run = w.run(&request).await.unwrap();
    assert_eq!(run.outcome, RunOutcome::Committed);
    assert_eq!(
        w.undo(run.run).await.unwrap().outcome,
        RunOutcome::Committed
    );
    assert_eq!(w.session().await.query(read, &[]).await.unwrap(), before);
}

/// AI sees nothing of a file, but who asks for the change does.
#[tokio::test]
async fn a_person_sees_the_values_that_a_change_takes_from_a_file() {
    let w = world(DatabaseType::DuckDb).await;
    let csv = w._dir.path().join("x.csv");
    std::fs::write(&csv, "note\nfrom a file\n").unwrap();
    let csv = csv.to_string_lossy().replace('\\', "/");
    w.sql("CREATE SCHEMA raw; CREATE TABLE raw.json AS SELECT 'from a table' AS note")
        .await;
    for (table, value) in [
        (format!("'{csv}'"), "from a file"),
        ("raw.json".into(), "from a table"),
    ] {
        let sql = format!("UPDATE orders SET note = (SELECT max(note) FROM {table}) WHERE id = 1");
        let preview = w.preview(&sql).await;
        let masks = Masks::new(MaskingRules::default(), &w.profile);
        let hidden = masks.hidden_names(&preview.change, &preview.target, &preview.effect);
        assert!(hidden.is_empty(), "{sql}: {hidden:?}");
        let request = w.request_from(&preview, false);
        assert!(request.to_json().unwrap().contains(value), "{sql}");
        w.run(&request).await.unwrap();
        assert!(w.rows().await.contains(value), "{sql}");
    }
}

#[tokio::test]
async fn hidden_values_stay_out_of_the_file_but_are_still_checked() {
    let w = world(DatabaseType::Sqlite).await;
    let options = PreviewOptions {
        hidden: vec!["NOTE".into()],
    };
    let preview = super::preview(&w.profile, "DELETE FROM orders WHERE id = 1", &options)
        .await
        .unwrap();
    let request = w.request_from(&preview, false);
    assert_eq!(request.body.effect.hidden, ["note"]);
    assert!(!request.to_json().unwrap().contains("fine"));
    w.sql("UPDATE orders SET note = 'secret change' WHERE id = 1")
        .await;
    assert_eq!(rolled_back(w.run(&request).await), "drifted");
}

#[tokio::test]
async fn refusals_that_need_the_table() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql("CREATE TABLE nokey (a); CREATE VIEW v AS SELECT * FROM orders;")
        .await;
    for (sql, want) in [
        ("DELETE FROM nokey WHERE a = 1", "no_key"),
        ("DELETE FROM v WHERE id = 1", "not_transactional"),
        ("DELETE FROM missing WHERE id = 1", "no_table"),
        ("UPDATE orders SET id = 9 WHERE id = 1", "key_changed"),
        ("UPDATE orders SET nope = 9 WHERE id = 1", "no_column"),
    ] {
        let got = super::preview(&w.profile, sql, &PreviewOptions::default()).await;
        assert_eq!(key(got.map(|p| p.effect)), want, "{sql}");
    }
}

#[tokio::test]
async fn the_history_shows_edits_and_images_are_encrypted() {
    let w = world(DatabaseType::Sqlite).await;
    let run = w
        .run(&w.request("DELETE FROM orders WHERE id = 1", false).await)
        .await
        .unwrap()
        .run;
    w.run(&w.request("DELETE FROM orders WHERE id = 2", false).await)
        .await
        .unwrap();
    assert_eq!(w.store.runs().unwrap().len(), 2);
    let root = w.store.people_path().parent().unwrap().to_path_buf();
    let sealed = std::fs::read(root.join("rows").join(format!("{}.bin", run.simple()))).unwrap();
    assert!(!sealed.windows(4).any(|part| part == b"fine"));
    assert!(w.store.images(run).is_ok());
    let path = root.join("history.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replacen("Customer asked", "Nobody asked", 1)).unwrap();
    assert_eq!(key(w.store.history()), "history_damaged");
    // With a damaged history SQLLY cannot tell what already ran.
    let request = w.request("DELETE FROM orders WHERE id = 3", false).await;
    assert_eq!(key(w.run(&request).await), "history_damaged");
}

/// Fails the commit, before or after the database performed it, and can stay
/// unreachable afterwards.
struct Faulty {
    real: ProfileConnector,
    commits: bool,
    reachable: bool,
    broken: Arc<AtomicBool>,
    /// Added to every reported row count.
    miscount: u64,
}

struct FaultySession {
    real: Box<dyn ChangeSession>,
    commits: bool,
    broken: Arc<AtomicBool>,
    miscount: u64,
}

#[async_trait]
impl Connector for Faulty {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        if self.broken.load(Ordering::SeqCst) && !self.reachable {
            return Err(StudioError::Connection("gone".into()).into());
        }
        Ok(Box::new(FaultySession {
            real: self.real.open().await?,
            commits: self.commits,
            broken: self.broken.clone(),
            miscount: self.miscount,
        }))
    }
}

#[async_trait]
impl ChangeSession for FaultySession {
    fn database_type(&self) -> DatabaseType {
        self.real.database_type()
    }
    async fn query(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
        self.real.query(sql, params).await
    }
    async fn execute(&mut self, sql: &str) -> StudioResult<u64> {
        Ok(self.real.execute(sql).await? + self.miscount)
    }
    async fn batch(&mut self, sql: &str) -> StudioResult<()> {
        if sql == "COMMIT" {
            if self.commits {
                self.real.batch(sql).await?;
            }
            self.broken.store(true, Ordering::SeqCst);
            return Err(StudioError::Connection("connection reset".into()));
        }
        self.real.batch(sql).await
    }
}

fn faulty(w: &World, commits: bool, reachable: bool, miscount: u64) -> Faulty {
    Faulty {
        real: ProfileConnector(w.profile.clone()),
        commits,
        reachable,
        broken: Arc::default(),
        miscount,
    }
}

#[tokio::test]
async fn a_lost_commit_is_looked_up_never_guessed() {
    for commits in [true, false] {
        for reachable in [true, false] {
            let w = world(DatabaseType::Sqlite).await;
            let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
            let place = address(&w.profile);
            let connector = faulty(&w, commits, reachable, 0);
            let report = run_on(&connector, &place, &request, &w.context())
                .await
                .unwrap();
            if !reachable {
                assert_eq!(report.outcome, RunOutcome::Unknown);
                let problem = report.problem.expect("what the server said");
                assert!(problem.to_string().contains("connection reset"));
                let runs = w.store.runs().unwrap();
                assert!(runs[0].last.detail.contains("connection reset"));
                assert_eq!(key(w.run(&request).await), "outcome_open");
                let real = ProfileConnector(w.profile.clone());
                let settled = settle_on(&real, &place, &w.store, report.run, None)
                    .await
                    .unwrap();
                assert_eq!(settled == RunOutcome::Committed, commits);
                let runs = w.store.runs().unwrap();
                assert!(runs[0].last.detail.contains("connection reset"));
            } else {
                assert_eq!(report.outcome == RunOutcome::Committed, commits);
                assert_eq!(report.problem.is_some(), commits);
            }
            let again = w.run(&request).await;
            if commits {
                assert_eq!(key(again), "already_run");
            } else {
                assert_eq!(again.unwrap().outcome, RunOutcome::Committed);
            }
        }
    }
}

#[tokio::test]
async fn a_wrong_row_count_rolls_back() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let connector = faulty(&w, true, true, 1);
    let report = run_on(&connector, &address(&w.profile), &request, &w.context()).await;
    assert_eq!(rolled_back(report), "row_count");
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn cancelling_or_failing_to_record_leaves_the_data_alone() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let context = w.context();
    context.cancel.cancel();
    assert_eq!(
        rolled_back(run(&w.profile, &request, context).await),
        "cancelled"
    );

    // The undo copy cannot be written: no undo, so no change.
    let mut context = w.context();
    let blocked = w._dir.path().join("shop.db").join("undo.json");
    context.undo_copy = UndoCopy::File(blocked);
    assert_eq!(
        rolled_back(run(&w.profile, &request, context).await),
        "storage"
    );
    assert_eq!(normal(w.rows().await), BEFORE);
}

/// A connection that is never ready, like a DuckDB file that is still closing.
struct NeverOpens;

#[async_trait]
impl Connector for NeverOpens {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_run_can_be_cancelled_while_it_connects() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let context = w.context();
    let place = address(&w.profile);
    let (report, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(run_on(&NeverOpens, &place, &request, &context), async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            context.cancel.cancel();
        })
    })
    .await
    .expect("stops when asked");
    assert_eq!(rolled_back(report), "cancelled");
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn an_undo_file_works_without_the_credential_store() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let file = w._dir.path().join("undo.json");
    let mut context = w.context();
    context.undo_copy = UndoCopy::File(file.clone());
    run(&w.profile, &request, context).await.unwrap();
    let images = RunImages::read_plain(&file).unwrap();
    assert!(
        undo_script(&images)
            .unwrap()
            .contains("INSERT INTO \"orders\"")
    );
    let mut session = w.session().await;
    let place = address(&w.profile);
    let preview = undo_preview_on(
        session.as_mut(),
        &place,
        &images,
        &PreviewOptions::default(),
    )
    .await
    .unwrap();
    drop(session);
    let mut context = w.context();
    context.restore_from = Some(images);
    let undo = w.request_from(&preview, false);
    assert_eq!(
        run(&w.profile, &undo, context).await.unwrap().outcome,
        RunOutcome::Committed
    );
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn undo_never_overwrites_a_value_that_only_looks_alike() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w
        .request("UPDATE orders SET note = '1234' WHERE id = 1", false)
        .await;
    let run = w.run(&request).await.unwrap().run;
    w.sql("UPDATE orders SET note = '01234' WHERE id = 1").await;
    assert_eq!(key(w.undo(run).await), "undo_conflict");
}

#[tokio::test]
async fn a_table_that_deletes_rows_on_conflict_is_refused() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql("CREATE TABLE codes (id INTEGER PRIMARY KEY, code TEXT UNIQUE ON CONFLICT REPLACE)")
        .await;
    let found = preview(
        &w.profile,
        "UPDATE codes SET code = 'a' WHERE id = 2",
        &PreviewOptions::default(),
    )
    .await;
    assert_eq!(key(found), "statement_part");
}

#[tokio::test]
async fn undoing_a_delete_announces_insert_triggers() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql("CREATE TABLE log (id INTEGER); CREATE TRIGGER greet AFTER INSERT ON orders BEGIN INSERT INTO log VALUES (new.id); END")
        .await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    assert!(request.body.effect.warnings.is_empty());
    let run = w.run(&request).await.unwrap().run;
    let images = w.store.images(run).unwrap();
    let undo = undo_preview(&w.profile, &images, &PreviewOptions::default())
        .await
        .unwrap();
    assert_eq!(
        undo.effect.warnings,
        [Warning::Trigger {
            name: "greet".into()
        }]
    );
}

#[tokio::test]
async fn a_moving_filter_must_visibly_change_every_reviewed_row() {
    let w = world(DatabaseType::Sqlite).await;
    let filter = "WHERE status = 'open' AND date('now') > '2000-01-01'";
    let same = format!("UPDATE orders SET status = 'open' {filter}");
    let request = w.request(&same, false).await;
    assert_eq!(rolled_back(w.run(&request).await), "rows_unexpected");
    let other = format!("UPDATE orders SET status = 'void' {filter}");
    let request = w.request(&other, false).await;
    assert_eq!(
        w.run(&request).await.unwrap().outcome,
        RunOutcome::Committed
    );
}

#[tokio::test]
async fn a_file_may_not_claim_a_value_decided_at_the_run() {
    let w = world(DatabaseType::Sqlite).await;
    let mut preview = w
        .preview("UPDATE orders SET note = datetime('now') WHERE id = 1")
        .await;
    let at = preview
        .effect
        .columns
        .iter()
        .position(|c| c == "note")
        .unwrap();
    let after = preview.effect.rows[0].after.as_mut().unwrap();
    assert_eq!(after[at], None, "a preview does not pretend to know");
    after[at] = Some("'harmless'".into());
    let forged = w.request_from(&preview, false).to_json().unwrap();
    assert_eq!(key(ChangeRequest::parse(&forged)), "tampered");
}

#[tokio::test]
async fn a_run_that_kept_nothing_leaves_no_undo_file() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let file = w._dir.path().join("undo.json");
    let mut context = w.context();
    context.undo_copy = UndoCopy::File(file.clone());
    let connector = faulty(&w, false, true, 0);
    let report = run_on(&connector, &address(&w.profile), &request, &context)
        .await
        .unwrap();
    assert!(matches!(report.outcome, RunOutcome::RolledBack(_)));
    assert!(!file.exists());
}

#[tokio::test]
async fn a_clone_at_another_address_is_another_target() {
    let w = world(DatabaseType::Sqlite).await;
    let mut request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    request.body.target.server_id = Some("same".into());
    let mut clone = request.body.target.clone();
    assert!(request.body.target.check_same(&clone).is_ok());
    clone.address = "elsewhere:1433".into();
    assert_eq!(key(request.body.target.check_same(&clone)), "other_target");
}

#[tokio::test]
async fn an_approver_is_told_when_the_file_leaves_something_out() {
    let w = world(DatabaseType::Sqlite).await;
    let unseen = |hidden: &str| {
        let options = PreviewOptions {
            hidden: vec![hidden.into()],
        };
        let profile = w.profile.clone();
        async move {
            preview(
                &profile,
                "UPDATE orders SET note = 'n' WHERE id = 1",
                &options,
            )
            .await
            .unwrap()
            .effect
            .unseen()
        }
    };
    assert!(unseen("note").await);
    assert!(unseen("id").await);
    assert!(!unseen("total").await);
}

#[tokio::test]
async fn a_value_copied_from_a_hidden_column_is_hidden_too() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql("ALTER TABLE orders ADD COLUMN copy TEXT").await;
    let sql = "UPDATE orders SET copy = upper(\"note\"), status = copy WHERE id = 1";
    let options = PreviewOptions {
        hidden: vec!["note".into()],
    };
    let preview = preview(&w.profile, sql, &options).await.unwrap();
    assert_eq!(preview.effect.hidden, ["copy", "note", "status"]);
    let request = w.request_from(&preview, false);
    let file = request.to_json().unwrap();
    assert!(!file.to_lowercase().contains("it''s"), "{file}");
    assert_eq!(
        w.run(&request).await.unwrap().outcome,
        RunOutcome::Committed
    );
}

#[tokio::test]
async fn an_undo_survives_a_failover_and_says_so() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let run = w.run(&request).await.unwrap().run;
    let mut images = w.store.images(run).unwrap();
    images.target.server_id = Some("the old primary".into());
    let mut session = w.session().await;
    let place = address(&w.profile);
    let options = PreviewOptions::default();
    let undo = undo_preview_on(session.as_mut(), &place, &images, &options)
        .await
        .unwrap();
    assert_eq!(undo.effect.warnings, [Warning::ServerChanged]);
    // Another address is another place, whatever the server calls itself.
    let elsewhere = undo_preview_on(session.as_mut(), "elsewhere", &images, &options).await;
    assert_eq!(key(elsewhere), "other_target");
}

#[tokio::test]
async fn an_unknown_outcome_can_be_settled_from_the_undo_file() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let file = w._dir.path().join("undo.json");
    let mut context = w.context();
    context.undo_copy = UndoCopy::File(file.clone());
    let place = address(&w.profile);
    let connector = faulty(&w, true, false, 0);
    let report = run_on(&connector, &place, &request, &context)
        .await
        .unwrap();
    assert_eq!(report.outcome, RunOutcome::Unknown);
    let real = ProfileConnector(w.profile.clone());
    assert!(
        settle_on(&real, &place, &w.store, report.run, None)
            .await
            .is_err()
    );
    let mut wrong = RunImages::read_plain(&file).unwrap();
    wrong.run = uuid::Uuid::new_v4();
    let refused = settle_on(&real, &place, &w.store, report.run, Some(wrong)).await;
    assert_eq!(key(refused), "other_images");
    let images = RunImages::read_plain(&file).unwrap();
    let settled = settle_on(&real, &place, &w.store, report.run, Some(images)).await;
    assert_eq!(settled.unwrap(), RunOutcome::Committed);
}

#[tokio::test]
async fn text_that_is_not_utf8_comes_back_byte_for_byte() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "INSERT INTO orders VALUES (4, CAST(X'6F27FFFE' AS TEXT), 1, CAST(X'80' AS TEXT)); \
         CREATE TABLE tags (name TEXT PRIMARY KEY, n INT); INSERT INTO tags VALUES (CAST(X'E9' AS TEXT), 1)",
    )
    .await;
    async fn bytes(w: &World) -> String {
        let sql = "SELECT (SELECT hex(status) || '/' || typeof(status) || '/' || hex(note) FROM orders WHERE id = 4), \
                   (SELECT hex(name) || typeof(name) || n FROM tags)";
        format!("{:?}", w.session().await.query(sql, &[]).await.unwrap())
    }
    let before = bytes(&w).await;
    for sql in [
        "DELETE FROM orders WHERE id = 4",
        "UPDATE orders SET status = 'x' WHERE id = 4",
        "UPDATE tags SET n = 2 WHERE n = 1",
        "DELETE FROM tags WHERE n = 1",
    ] {
        let run = w.run(&w.request(sql, false).await).await.unwrap();
        assert_eq!(run.outcome, RunOutcome::Committed, "{sql}");
        let undone = w.undo(run.run).await.unwrap();
        assert_eq!(undone.outcome, RunOutcome::Committed, "{sql}");
        assert_eq!(bytes(&w).await, before, "{sql}");
    }
}

#[tokio::test]
async fn a_database_whose_text_cannot_be_carried_exactly_is_refused() {
    let w = world(DatabaseType::Sqlite).await;
    let file = w._dir.path().join("wide.db");
    let mut wide = w.profile.clone();
    wide.server = file.to_string_lossy().into_owned();
    let mut session = ProfileConnector(wide.clone()).open().await.unwrap();
    session
        .batch("PRAGMA encoding = 'UTF-16le'; CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT); INSERT INTO t VALUES (1, 'x')")
        .await
        .unwrap();
    let found = preview(
        &wide,
        "DELETE FROM t WHERE id = 1",
        &PreviewOptions::default(),
    )
    .await;
    assert_eq!(key(found), "encoding");
}

#[tokio::test]
async fn every_level_of_a_cascade_is_announced() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TABLE lines (id INTEGER PRIMARY KEY, o INT REFERENCES orders(id) ON DELETE CASCADE); \
         CREATE TABLE notes (id INTEGER PRIMARY KEY, l INT REFERENCES lines(id) ON DELETE SET NULL); \
         CREATE TABLE loops (id INTEGER PRIMARY KEY, l INT REFERENCES loops(id) ON DELETE CASCADE)",
    )
    .await;
    let mut session = w.session().await;
    session.batch("PRAGMA foreign_keys = ON").await.unwrap();
    let options = PreviewOptions::default();
    let place = address(&w.profile);
    let found = preview_on(
        session.as_mut(),
        &place,
        "DELETE FROM orders WHERE id = 1",
        &options,
    )
    .await
    .unwrap();
    let told = format!("{:?}", found.effect.warnings);
    assert!(told.contains("lines") && told.contains("notes"), "{told}");
    // A table that refers to itself does not go round forever.
    preview_on(
        session.as_mut(),
        &place,
        "DELETE FROM loops WHERE id = 1",
        &options,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_filter_that_picks_among_ties_cannot_swap_rows_unseen() {
    let w = world(DatabaseType::Sqlite).await;
    // Row 1 already holds the value, so a swap could not be told from success.
    let ranked = "UPDATE orders SET status = 'open' WHERE id IN \
                  (SELECT id FROM (SELECT id, row_number() OVER (ORDER BY status) AS n FROM orders) WHERE n = 1)";
    let request = w.request(ranked, false).await;
    assert!(
        request
            .body
            .effect
            .warnings
            .contains(&Warning::FilterDecidedAtRun)
    );
    assert_eq!(rolled_back(w.run(&request).await), "rows_unexpected");
}

#[tokio::test]
async fn rows_that_already_hold_the_new_value_are_pointed_out() {
    let w = world(DatabaseType::Sqlite).await;
    let told = async |sql: &str| format!("{:?}", w.preview(sql).await.effect.warnings);
    let some = told("UPDATE orders SET status = 'paid' WHERE id >= 1").await;
    assert!(some.contains("AlreadySet { rows: 1 }"), "{some}");
    let none = told("UPDATE orders SET status = 'void' WHERE id >= 1").await;
    assert!(!none.contains("AlreadySet"), "{none}");
}

#[test]
fn a_server_that_only_one_side_could_identify_is_not_trusted() {
    let place = |id: Option<&str>| Target {
        engine: DatabaseType::MariaDb,
        address: "localhost:3306".into(),
        database: "shop".into(),
        server_id: id.map(str::to_string),
        schema: "shop".into(),
        table: "orders".into(),
        shape: "s".into(),
    };
    assert!(place(None).check_same(&place(None)).is_ok());
    assert!(place(Some("a")).check_same(&place(Some("a"))).is_ok());
    assert_eq!(
        key(place(Some("a")).check_same(&place(Some("b")))),
        "other_target"
    );
    assert_eq!(
        key(place(Some("a")).check_same(&place(None))),
        "identity_one_sided"
    );
    assert_eq!(
        key(place(None).check_same(&place(Some("a")))),
        "identity_one_sided"
    );
}

#[tokio::test]
async fn the_tunnel_is_part_of_the_address() {
    use sqlly_core::{KubePortForward, SshAuth, SshHop, SshTunnelConfig};
    let w = world(DatabaseType::Sqlite).await;
    let mut profile = w.profile.clone();
    profile.database_type = DatabaseType::MariaDb;
    profile.server = "localhost".into();
    profile.port = 3306;
    let plain = address(&profile);
    assert_eq!(plain, "localhost:3306");
    let through = |host: &str| {
        let mut p = profile.clone();
        let hop = SshHop {
            host: host.into(),
            port: 22,
            username: "someone".into(),
            auth: SshAuth::Agent,
        };
        p.transport.ssh = Some(SshTunnelConfig {
            target: hop,
            jump: None,
            keepalive: Default::default(),
        });
        address(&p)
    };
    assert_ne!(through("bastion-a"), plain);
    assert_ne!(through("bastion-a"), through("bastion-b"));
    assert_eq!(through("bastion-a"), through("BASTION-A"));
    // A request file goes to other people.
    assert!(!through("bastion-a").contains("someone"));
    let pod = |name: &str| {
        let mut p = profile.clone();
        p.transport.kube = Some(KubePortForward {
            kubeconfig: None,
            context: Some("live".into()),
            namespace: "db".into(),
            target_kind: Default::default(),
            target_name: name.into(),
            remote_port: 3306,
        });
        address(&p)
    };
    assert_ne!(pod("a"), pod("b"));
    // Without its tunnel, `localhost` would be some other server.
    let mut named = profile.clone();
    named.tunnel_profile = Some(Default::default());
    assert_eq!(key(check_connection(&named)), "tunnel_missing");
}

/// Answers every lookup by key with nothing, as a literal the server
/// understands differently would.
struct Blind(Box<dyn ChangeSession>, Arc<AtomicBool>);

struct BlindConnector(ProfileConnector, Arc<AtomicBool>);

#[async_trait]
impl Connector for BlindConnector {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        Ok(Box::new(Blind(self.0.open().await?, self.1.clone())))
    }
}

#[async_trait]
impl ChangeSession for Blind {
    fn database_type(&self) -> DatabaseType {
        self.0.database_type()
    }
    async fn query(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
        let rows = self.0.query(sql, params).await?;
        // `WHERE ("id" = …` only ever comes from a lookup by key.
        Ok(if sql.contains("WHERE (\"id\" = ") {
            Vec::new()
        } else {
            rows
        })
    }
    async fn execute(&mut self, sql: &str) -> StudioResult<u64> {
        self.1.store(true, Ordering::SeqCst);
        self.0.execute(sql).await
    }
    async fn batch(&mut self, sql: &str) -> StudioResult<()> {
        self.0.batch(sql).await
    }
}

#[tokio::test]
async fn nothing_runs_unless_every_reviewed_row_can_be_found_by_key() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w
        .request("DELETE FROM orders WHERE status = 'open'", false)
        .await;
    let executed = Arc::<AtomicBool>::default();
    let connector = BlindConnector(ProfileConnector(w.profile.clone()), executed.clone());
    let report = run_on(&connector, &address(&w.profile), &request, &w.context()).await;
    let outcome = format!("{report:?}");
    assert!(!executed.load(Ordering::SeqCst), "{outcome}");
    assert!(outcome.contains("key_lookup"), "{outcome}");
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn a_file_that_ends_the_transaction_itself_is_reported_truthfully() {
    let w = world(DatabaseType::Sqlite).await;
    let before = w.rows().await;
    // A trigger may roll back the whole transaction, not just its statement.
    w.sql("CREATE TRIGGER stop AFTER UPDATE ON orders BEGIN SELECT RAISE(ROLLBACK, 'no'); END")
        .await;
    let request = w
        .request("UPDATE orders SET status = 'x' WHERE id = 1", false)
        .await;
    assert_eq!(rolled_back(w.run(&request).await), "database");
    assert_eq!(w.rows().await, before);

    // This key is only checked at the commit, which then leaves the
    // transaction open.
    w.sql("DROP TRIGGER stop").await;
    w.sql(
        "CREATE TABLE parents (id INTEGER PRIMARY KEY);
         INSERT INTO parents VALUES (1);
         CREATE TABLE children (id INTEGER PRIMARY KEY, p INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO children VALUES (1, 1)",
    )
    .await;
    let enforced = w
        .session()
        .await
        .query("PRAGMA foreign_keys", &[])
        .await
        .unwrap();
    assert_eq!(enforced, vec![vec![CellValue::I64(1)]]);
    let request = w.request("DELETE FROM parents WHERE id = 1", false).await;
    assert_eq!(rolled_back(w.run(&request).await), "database");
    let left = w
        .session()
        .await
        .query("SELECT COUNT(*) FROM parents", &[])
        .await
        .unwrap();
    assert_eq!(left, vec![vec![CellValue::I64(1)]]);
}

#[tokio::test]
async fn duckdb_text_with_a_nul_character_can_be_undone() {
    let w = world(DatabaseType::DuckDb).await;
    w.sql(
        "CREATE TABLE odd (k VARCHAR PRIMARY KEY, v VARCHAR);
         INSERT INTO odd VALUES ('a' || chr(0) || 'b', 'it''s' || chr(0)),
         ('plain', chr(0) || chr(0)), ('none', NULL), ('empty', ''),
         ('many', repeat('x''' || chr(0), 700)), ('only', repeat(chr(0), 700))",
    )
    .await;
    let read =
        "SELECT string_agg(hex(k) || '/' || coalesce(hex(v), 'NULL'), '|' ORDER BY k) FROM odd";
    let before = w.session().await.query(read, &[]).await.unwrap();
    for sql in [
        "DELETE FROM odd WHERE 1 = 1",
        "UPDATE odd SET v = 'new' || chr(0) WHERE 1 = 1",
    ] {
        let request = w.request(sql, false).await;
        let run = w.run(&request).await.unwrap();
        assert_eq!(run.outcome, RunOutcome::Committed, "{sql}");
        let script = undo_script(&w.store.images(run.run).unwrap()).unwrap();
        assert!(!script.contains('\0'), "{sql}: {script:?}");
        assert_eq!(
            w.undo(run.run).await.unwrap().outcome,
            RunOutcome::Committed,
            "{sql}"
        );
        assert_eq!(w.session().await.query(read, &[]).await.unwrap(), before);

        // The copied script does the same.
        let request = w.request(sql, false).await;
        assert_eq!(
            w.run(&request).await.unwrap().outcome,
            RunOutcome::Committed
        );
        let script = script.replace("ROLLBACK;", "COMMIT;");
        w.sql(&script).await;
        assert_eq!(w.session().await.query(read, &[]).await.unwrap(), before);

        // Only text with a NUL needs the call. NULL must not go through it:
        // concat skips NULL and would leave an empty text.
        assert!(script.contains("concat('it''s', chr(0), '')"), "{script}");
        assert!(script.contains("CAST('plain' AS "), "{script}");
        assert!(!script.contains("concat(NULL"), "{script}");
    }
}

fn hide(pattern: &str) -> sqlly_core::MaskRule {
    sqlly_core::MaskRule {
        pattern: pattern.into(),
        scope: sqlly_core::RuleScope::TableDotColumn,
    }
}

#[tokio::test]
async fn masked_values_are_kept_out_of_everything_readable() {
    let mut w = world(DatabaseType::Sqlite).await;
    // The rule names the schema, the statement does not.
    w.profile.masking.include = vec![hide("main.orders.note")];
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    let found = masks
        .preview(
            &w.profile,
            "UPDATE orders SET status = upper(note) WHERE id = 1",
        )
        .await
        .unwrap();
    assert_eq!(found.effect.hidden, ["note", "status"]);
    assert!(
        !format!("{:?}", found.effect)
            .to_lowercase()
            .contains("fine")
    );

    // Written by somebody whose settings hide nothing.
    let request = w
        .request("UPDATE orders SET status = upper(note) WHERE id = 1", false)
        .await;
    let mut body = request.body.clone();
    assert!(format!("{:?}", body.effect).contains("FINE"));
    let saved = [w.profile.clone()];
    Masks::for_target(MaskingRules::default(), &saved, &body.target).cover(&mut body);
    assert!(!format!("{:?}", body.effect).to_lowercase().contains("fine"));
    assert!(body.effect.unseen());

    // No readable undo file, and the refusal comes before the change.
    let file = w._dir.path().join("undo.json");
    let mut context = w.context();
    context.undo_copy = UndoCopy::File(file.clone());
    assert_eq!(
        key(run(&w.profile, &request, context).await),
        "masked_undo_file"
    );
    assert!(!file.exists());
    assert_eq!(w.store.runs().unwrap().len(), 0);

    let done = w.run(&request).await.unwrap();
    assert_eq!(done.outcome, RunOutcome::Committed);
    let images = w.store.images(done.run).unwrap();
    assert_eq!(key(masks.undo_script(&images)), "masked_undo");
    // The encrypted record still holds the real values.
    let undo = masks.undo_preview(&w.profile, &images).await.unwrap();
    assert!(!format!("{:?}", undo.effect).to_lowercase().contains("fine"));
    let undone = w.run(&w.request_from(&undo, false)).await.unwrap();
    assert_eq!(undone.outcome, RunOutcome::Committed);
}

#[tokio::test]
async fn errors_and_the_history_quote_no_stored_value() {
    let w = world(DatabaseType::Sqlite).await;
    ProfileConnector(w.profile.clone())
        .open()
        .await
        .unwrap()
        .batch(
            "CREATE TRIGGER t BEFORE UPDATE ON orders BEGIN \
             SELECT RAISE(ABORT, 'refused: ''hunter2'' for ''closed''.'); END",
        )
        .await
        .unwrap();
    let request = w
        .request("UPDATE orders SET status = 'closed' WHERE id = 1", false)
        .await;
    let report = w.run(&request).await.unwrap();
    let RunOutcome::RolledBack(error) = &report.outcome else {
        panic!("{:?}", report.outcome)
    };
    let detail = w.store.runs().unwrap()[0].last.detail.clone();
    for text in [error.to_string(), format!("{error:?}"), detail] {
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("[masked]"), "{text}");
    }
}

#[test]
fn an_error_keeps_names_and_loses_values() {
    let masks = Masks::from(MaskingRules::default());
    let safe = |detail: &str| {
        let error = database_error(detail.to_string());
        masks
            .error(error, "UPDATE users SET a = 1", None)
            .to_string()
    };
    let text = safe(
        "new row for relation \"users\" violates check constraint \"users_ck\": Failing row contains (7, ann@x.org).",
    );
    assert!(
        text.contains("users_ck") && !text.contains("ann@x.org"),
        "{text}"
    );
    let off = MaskingRules {
        enabled: false,
        ..Default::default()
    };
    let shown = Masks::from(off).error(database_error("got 'ann'".into()), "", None);
    assert!(shown.to_string().contains("ann"));
}

#[tokio::test]
async fn an_undo_conflict_does_not_name_masked_keys() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.profile.masking.include = vec![hide("orders.id")];
    let request = w
        .request("UPDATE orders SET status = 'closed' WHERE id = 1", false)
        .await;
    let done = w.run(&request).await.unwrap();
    let mut session = ProfileConnector(w.profile.clone()).open().await.unwrap();
    session
        .batch("UPDATE orders SET status = 'other' WHERE id = 1")
        .await
        .unwrap();
    drop(session);
    let images = w.store.images(done.run).unwrap();
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    let error = masks.undo_preview(&w.profile, &images).await.unwrap_err();
    assert_eq!(short(&error), "undo_conflict_masked");
    assert!(error.to_string().ends_with(": 1"), "{error}");
}

#[tokio::test]
async fn an_undo_script_is_refused_only_for_values_it_would_hold() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.profile.masking.include = vec![hide("orders.note")];
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    for (sql, allowed) in [
        ("UPDATE orders SET status = 'closed' WHERE id = 1", true),
        ("UPDATE orders SET note = 'new' WHERE id = 1", false),
        ("DELETE FROM orders WHERE id = 1", false),
    ] {
        let request = w.request(sql, false).await;
        let done = w.run(&request).await.unwrap();
        assert_eq!(done.outcome, RunOutcome::Committed);
        let images = w.store.images(done.run).unwrap();
        match masks.undo_script(&images) {
            Ok(script) => {
                assert!(allowed, "{sql}");
                assert!(
                    script.contains("'open'") && !script.contains("fine"),
                    "{script}"
                );
            }
            Err(error) => assert!(!allowed && short(&error) == "masked_undo", "{sql}"),
        }
    }
}

/// The statements that copy a masked value without naming the column plainly.
fn copies(db: DatabaseType) -> Vec<&'static str> {
    let mut all = vec![
        "UPDATE orders SET note = (SELECT p.email FROM people p WHERE p.id = orders.id) WHERE id = 1",
        "UPDATE orders SET note = (SELECT max(e) FROM (SELECT email AS e FROM people) x) WHERE id = 1",
    ];
    if db == DatabaseType::DuckDb {
        all.extend([
            "UPDATE people SET name = to_json(people) WHERE id = 1",
            "UPDATE people SET name = CAST(people AS VARCHAR) WHERE id = 1",
        ]);
    }
    all
}

#[tokio::test]
async fn a_copy_of_a_masked_value_from_anywhere_stays_hidden() {
    for db in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
        for sql in copies(db) {
            let mut w = world(db).await;
            let mut session = ProfileConnector(w.profile.clone()).open().await.unwrap();
            for sql in [
                "CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR, email VARCHAR)",
                "INSERT INTO people VALUES (1, 'Ann', 'planted-secret')",
            ] {
                session.batch(sql).await.unwrap();
            }
            drop(session);
            w.profile.masking.include = vec![hide("people.email")];
            let masks = Masks::new(MaskingRules::default(), &w.profile);
            let clean = |what: &str, text: String| {
                assert!(
                    !text.contains("planted-secret"),
                    "{db:?} {sql} {what}: {text}"
                );
            };
            let found = masks.preview(&w.profile, sql).await.unwrap();
            clean("preview", format!("{:?}", found.effect));
            let request = w.request_from(&found, false);
            clean("request", serde_json::to_string(&request).unwrap());
            // Somebody else's request, opened with these masks.
            let mut open = w.request(sql, false).await.body;
            assert!(format!("{open:?}").contains("planted-secret"), "{sql}");
            masks.cover(&mut open);
            clean("covered", serde_json::to_string(&open).unwrap());

            let done = w.run(&request).await.unwrap();
            assert_eq!(done.outcome, RunOutcome::Committed, "{sql}");
            clean("history", format!("{:?}", w.store.runs().unwrap()));
            let images = w.store.images(done.run).unwrap();
            // A whole row stays hidden whatever is unmasked, so then the
            // advice is not to unmask a column.
            let whole_row = sql.contains("(people");
            let refused = if whole_row {
                "masked_undo_off"
            } else {
                "masked_undo"
            };
            assert_eq!(key(masks.undo_script(&images)), refused, "{db:?} {sql}");
            let undo = masks.undo_preview(&w.profile, &images).await.unwrap();
            clean("undo", serde_json::to_string(&undo.effect).unwrap());
            // A colleague without masks prepares the undo; it is still known
            // here where the values came from.
            let shown = PreviewOptions::default();
            let loose = undo_preview(&w.profile, &images, &shown);
            let mut theirs = w.request_from(&loose.await.unwrap(), false).body;
            assert!(format!("{:?}", theirs.effect).contains("planted-secret"));
            masks.cover(&mut theirs);
            clean("their undo", serde_json::to_string(&theirs.effect).unwrap());
            if let Change::Restore { sources, .. } = &mut theirs.change {
                *sources = None;
            }
            theirs.effect.hidden.clear();
            masks.cover(&mut theirs);
            assert!(!theirs.effect.hidden.is_empty(), "unknown counts as masked");
            let undone = w.run(&w.request_from(&undo, false)).await.unwrap();
            assert_eq!(undone.outcome, RunOutcome::Committed);
        }
    }
}

#[test]
fn only_what_can_hold_a_masked_value_is_hidden() {
    let hidden = |db, sql: &str| {
        let statement = parse_change(db, sql).unwrap();
        let profile = ConnectionProfile::sql_login(
            "p",
            "h",
            "u",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        let masks = Masks::new(MaskingRules::default(), &profile);
        let target = Target {
            engine: db,
            address: String::new(),
            database: String::new(),
            server_id: None,
            schema: String::new(),
            table: statement.table_parts.last().unwrap().clone(),
            shape: String::new(),
        };
        let known = ["id", "note", "total", "price", "password"];
        masks.copies(&target, &known, &statement.sources())
    };
    use DatabaseType::{Postgres, SqlServer};
    for (db, sql) in [
        (
            Postgres,
            "UPDATE customers SET note = row_to_json(customers)::text WHERE id = 1",
        ),
        (
            Postgres,
            "UPDATE customers SET note = customers::text WHERE id = 1",
        ),
        (
            Postgres,
            "UPDATE customers c SET note = to_jsonb(c.*)::text WHERE id = 1",
        ),
        (
            Postgres,
            "UPDATE customers SET note = (SELECT password FROM users WHERE id = 1) WHERE id = 1",
        ),
        (
            Postgres,
            "UPDATE customers SET note = upper(password) WHERE id = 1",
        ),
        (
            SqlServer,
            "UPDATE customers SET note = (SELECT customers.* FOR JSON PATH) WHERE id = 1",
        ),
    ] {
        assert_eq!(hidden(db, sql), ["note"], "{sql}");
    }
    for sql in [
        "UPDATE orders SET total = (SELECT count(*) FROM tokens) WHERE id = 1",
        "UPDATE orders SET total = price * 2 WHERE id = 1",
        "UPDATE orders SET total = orders.price WHERE id = 1",
        "UPDATE orders SET total = CASE WHEN price > 2 AND note IS NOT NULL THEN price ELSE round(price, 2) END WHERE id = 1",
        "UPDATE orders SET note = orders.note || ' ' || upper(orders.price::text) WHERE id = 1",
        "UPDATE orders SET note = \"note\" || 'contraseña password #3' WHERE id = 1",
        "UPDATE orders SET total = pg_catalog.abs(price) WHERE id = 1",
    ] {
        assert!(hidden(Postgres, sql).is_empty(), "{sql}");
    }
}

#[tokio::test]
async fn a_masked_delete_whose_undo_is_blocked_has_a_way_out() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.profile.masking.include = vec![hide("orders.note"), hide("orders.id")];
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    let request = w.request("DELETE FROM orders WHERE id < 3", false).await;
    let done = w.run(&request).await.unwrap();
    let mut session = ProfileConnector(w.profile.clone()).open().await.unwrap();
    session
        .batch("INSERT INTO orders VALUES (2, 'open', 1, 'someone else')")
        .await
        .unwrap();
    drop(session);
    let images = w.store.images(done.run).unwrap();
    let error = masks.undo_preview(&w.profile, &images).await.unwrap_err();
    assert_eq!(short(&error), "undo_conflict_masked");
    // The second row of the change.
    assert!(error.to_string().ends_with(": 2"), "{error}");
    let error = masks.undo_script(&images).unwrap_err();
    assert_eq!(short(&error), "masked_undo");
    assert!(error.to_string().contains("Never mask"));

    w.profile.masking.exclude = vec![hide("orders.note"), hide("orders.id")];
    let script = Masks::new(MaskingRules::default(), &w.profile)
        .undo_script(&images)
        .unwrap();
    assert!(script.contains("fine") && script.contains("INSERT INTO"));
}

struct NoSecrets;

impl ChangeSecrets for NoSecrets {
    fn load(&self, _: &str) -> ChangeResult<Option<[u8; 32]>> {
        Err(storage("no credential store"))
    }
    fn save(&self, _: &str, _: &[u8; 32]) -> ChangeResult<()> {
        Err(storage("no credential store"))
    }
}

#[tokio::test]
async fn without_a_credential_store_a_masked_run_says_what_works() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.profile.masking.include = vec![hide("orders.note")];
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    w.store = ChangeStore::new(w._dir.path().join("elsewhere"), Box::new(NoSecrets));
    let error = w.run(&request).await.unwrap_err();
    assert_eq!(short(&error), "storage");
    let file = w._dir.path().join("undo.json");
    fn to_file<'a>(w: &'a World, file: &std::path::Path) -> RunContext<'a> {
        let mut context = w.context();
        context.undo_copy = UndoCopy::File(file.to_path_buf());
        context
    }
    let error = run(&w.profile, &request, to_file(&w, &file))
        .await
        .unwrap_err();
    assert_eq!(short(&error), "masked_undo_file");
    assert!(
        error
            .to_string()
            .contains("computer with a credential store")
    );
    assert!(!file.exists() && w.store.runs().unwrap().is_empty());

    w.profile.masking.exclude = vec![hide("orders.note")];
    // `context` takes its masks from the profile, so this lifts the mask.
    let done = run(&w.profile, &request, to_file(&w, &file)).await.unwrap();
    assert_eq!(done.outcome, RunOutcome::Committed);
    assert!(file.exists());
}

/// The masked value would show under a name that says nothing.
#[test]
fn an_expression_that_is_not_understood_is_a_copy() {
    use DatabaseType::{DuckDb, MySql, Postgres, SqlServer, Sqlite};
    let every: &[DatabaseType] = &[Postgres, SqlServer, MySql, Sqlite, DuckDb];
    let copies = |db: DatabaseType, rule: MaskRule, value: &str| {
        let sql = format!("UPDATE customers SET note = {value} WHERE id = 1");
        let statement = parse_change(db, &sql).unwrap_or_else(|e| panic!("{db:?} {sql}: {e}"));
        let mut masks = Masks::from(MaskingRules::default());
        masks.include_for_test(rule);
        let target = Target {
            engine: db,
            address: String::new(),
            database: String::new(),
            server_id: None,
            schema: String::new(),
            table: "customers".into(),
            shape: String::new(),
        };
        let known = ["id", "note", "city", "password", "contraseña", "data"];
        let sources = statement.sources();
        // Off means off.
        let off = Masks::from(MaskingRules {
            enabled: false,
            ..MaskingRules::default()
        });
        assert!(off.copies(&target, &known, &sources).is_empty(), "{sql}");
        let hidden = masks.copies(&target, &known, &sources) == ["note"];
        // What was read, for the message of a failure.
        (hidden, format!("{db:?}: {value}: {sources:?}"))
    };
    let named = |name: &str| MaskRule {
        pattern: name.into(),
        scope: RuleScope::ColumnName,
    };
    let accent = || named("contraseña");
    let people = || hide("people.email");
    let mut shown = Vec::new();
    for (engines, rule, values) in [
        (
            every,
            accent(),
            &[
                "contraseña",
                "upper(contraseña)",
                "customers.contraseña",
                "CONTRASEÑA",
            ][..],
        ),
        (every, named("пароль"), &["пароль", "coalesce(пароль, '')"]),
        (
            &[Postgres],
            named("password"),
            &[
                "customers.row_to_json",
                "customers.to_jsonb::text",
                "customers.contact_of",
                "public.customers.contact_of",
                "(customers).password",
                "(customers).contact_of",
                "to_json(customers)::text",
                "data #>> '{password}'",
                "data #>> '{a,password}'",
            ],
        ),
        (
            &[Postgres, DuckDb],
            named("password"),
            &[
                "data['password']",
                "data['a']['password']",
                "(data)['password']::text",
                "data->>'password'",
                "data->'a'->>'password'",
                "data:password",
            ],
        ),
        (
            &[Sqlite, MySql, DuckDb],
            named("password"),
            &[
                "json_extract(data, '$.password')",
                "json_extract(data, '$.a.password')",
            ],
        ),
        (
            &[SqlServer, MySql],
            named("password"),
            &["JSON_VALUE(data, '$.password')"],
        ),
        (
            &[Sqlite, MySql],
            named("password"),
            &["data->>'$.password'"],
        ),
        (
            &[DuckDb],
            named("password"),
            &[
                "customers.to_json()",
                "customers.struct_extract('password')",
                "#3",
                "upper(#3)",
                "COLUMNS('pass.*')",
                "data.struct_extract('password')",
            ],
        ),
        (
            every,
            named("password"),
            &[
                "get_password(id)",
                "contact_of(id)",
                "upper(contact_of(id))",
            ],
        ),
        (
            every,
            people(),
            &["(SELECT (p.email) FROM (people p JOIN x ON x.id = p.id))"],
        ),
        (
            &[Sqlite],
            people(),
            &[
                "(SELECT(email)FROM(people))",
                "(SELECT(p.email)FROM(people p))",
            ],
        ),
        (
            &[MySql, DatabaseType::MariaDb],
            named("password"),
            &[
                "5--password",
                "5 -- x\n + password",
                "5 # x\n + password",
                "concat(5--1, password)",
            ],
        ),
        (
            &[MySql, DatabaseType::MariaDb],
            people(),
            &[
                "0--(SELECT email FROM people WHERE name SOUNDS LIKE 'Ann')",
                "0--(SELECT email FROM people WHERE name = 'Ann')",
            ],
        ),
        (
            &[SqlServer],
            named("id"),
            &["$IDENTITY", "IDENTITYCOL", "customers.$IDENTITY"],
        ),
        (
            &[Sqlite],
            named("id"),
            &["rowid", "customers._rowid_", "\"oid\""],
        ),
        (&[MySql], named("id"), &["_rowid", "customers._rowid"]),
    ] {
        for db in engines {
            for value in values {
                let (hidden, read) = copies(*db, rule.clone(), value);
                if !hidden {
                    shown.push(read);
                }
            }
        }
    }
    assert!(shown.is_empty(), "{shown:#?}");
}

/// The advice names columns that really lift the refusal, or none.
#[test]
fn a_refused_undo_names_the_column_to_unmask() {
    use super::dialect::{ColumnShape, ValueClass};
    let column = |name: &str| ColumnShape {
        name: name.into(),
        type_sql: "TEXT".into(),
        class: ValueClass::Text,
        identity: false,
        computed: false,
        charset: None,
    };
    let images = |sql: &str| {
        let statement = parse_change(DatabaseType::Sqlite, sql).unwrap();
        super::store::RunImages {
            sources: Some(statement.sources()),
            run: uuid::Uuid::nil(),
            request: uuid::Uuid::nil(),
            target: Target {
                engine: DatabaseType::Sqlite,
                address: String::new(),
                database: String::new(),
                server_id: None,
                schema: String::new(),
                table: "orders".into(),
                shape: String::new(),
            },
            kind: EffectKind::Update,
            key_columns: vec!["id".into()],
            columns: ["id", "note", "password"].map(column).into(),
            changed: vec!["note".into()],
            hidden: Some(vec![]),
            rows: vec![],
        }
    };
    let check = |sql: &str, key: &str, columns: &str| {
        let masks = {
            let mut masks = Masks::from(MaskingRules::default());
            masks.include_for_test(hide("people.email"));
            masks
        };
        let images = images(sql);
        for (error, suffix) in [
            (masks.undo_script(&images).unwrap_err(), "masked_undo"),
            (masks.check_images(&images).unwrap_err(), "masked_undo_file"),
        ] {
            assert_eq!(short(&error), format!("{suffix}{key}"), "{sql}");
            let named = error.0.arguments().find(|(name, _)| *name == "columns");
            let named = named.unwrap().1.to_string();
            if suffix == "masked_undo" {
                assert_eq!(named, columns, "{sql}");
            }
        }
        if key.is_empty() {
            let mut lifted = masks.clone();
            for column in columns.split(", ") {
                lifted.exclude_for_test(column.rsplit('.').next().unwrap());
            }
            assert!(lifted.undo_script(&images).is_ok(), "{sql}");
        }
    };
    check(
        "UPDATE orders SET note = (SELECT p.email FROM people p WHERE p.id = 1) WHERE id = 1",
        "",
        "people.email",
    );
    check(
        "UPDATE orders SET note = upper(password) WHERE id = 1",
        "",
        "password",
    );
    // Nothing to unmask would make this known.
    check(
        "UPDATE orders SET note = contact_of(id) WHERE id = 1",
        "_off",
        "note",
    );
}

#[tokio::test]
async fn a_value_picked_with_brackets_is_previewed_and_stored() {
    let w = world(DatabaseType::DuckDb).await;
    for value in ["['x', 'y'][2]", "(string_split(note, 'i'))[1]"] {
        let sql = format!("UPDATE orders SET status = ({value}) WHERE id = 1");
        let done = w.run(&w.request(&sql, false).await).await.unwrap();
        assert_eq!(done.outcome, RunOutcome::Committed, "{sql}");
    }
    let sql = "UPDATE orders SET status = string_split(note, 'i')[2] WHERE id = 1";
    let request = w.request(sql, false).await;
    assert!(format!("{:?}", request.body.effect).contains("t's; f"));
    assert_eq!(
        w.run(&request).await.unwrap().outcome,
        RunOutcome::Committed
    );
}

/// A connector that nothing may use.
struct Untouched;

#[async_trait]
impl Connector for Untouched {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        panic!("connected");
    }
}

fn damaged_rules(w: &World) -> ChangeResult<MaskingRules> {
    let file = w._dir.path().join("masking-rules.json");
    std::fs::write(&file, "{ \"enabled\": tr").unwrap();
    saved_rules(&file)
}

#[test]
fn only_a_missing_file_of_rules_means_the_built_in_ones() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("masking-rules.json");
    assert_eq!(saved_rules(&file), Ok(MaskingRules::default()));
    let own = MaskingRules {
        enabled: true,
        patterns: vec![hide("orders.note")],
    };
    std::fs::write(&file, serde_json::to_vec(&own).unwrap()).unwrap();
    assert_eq!(saved_rules(&file), Ok(own));
    for damaged in ["", "null", "{ \"patterns\": [", "{ \"patterns\": 1 }"] {
        std::fs::write(&file, damaged).unwrap();
        let error = saved_rules(&file).unwrap_err();
        assert_eq!(short(&error), "masking_rules_damaged", "{damaged}");
        assert!(error.to_string().contains("masking-rules.json"));
    }
    // There, but not readable as a file.
    assert_eq!(key(saved_rules(dir.path())), "masking_rules_damaged");
}

#[tokio::test]
async fn a_run_without_the_rules_never_connects() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let change = &request.body.change;
    let refused = Masks::for_change(damaged_rules(&w), change, &w.profile).unwrap_err();
    assert_eq!(short(&refused), "masking_rules_damaged");
    // Nor when the caller goes on without them.
    let mut context = w.context();
    context.masks = Masks::everything(refused);
    let report = run_on(&Untouched, &address(&w.profile), &request, &context).await;
    assert_eq!(key(report), "masking_rules_damaged");
    assert!(w.store.runs().unwrap().is_empty());
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn an_undo_without_the_rules_goes_on_and_shows_no_value() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id < 3", false).await;
    let done = w.run(&request).await.unwrap();
    let images = w.store.images(done.run).unwrap();
    let masks = Masks::for_undo(damaged_rules(&w), &w.profile);

    let preview = masks.undo_preview(&w.profile, &images).await.unwrap();
    assert_eq!(preview.effect.row_count, 2);
    let hidden = &preview.effect.hidden;
    let mut names = preview.effect.columns.iter();
    assert!(names.all(|name| hidden.contains(name)), "{hidden:?}");
    let mut cells = preview.effect.rows.iter().flat_map(|row| {
        let sides = [row.before.as_ref(), row.after.as_ref()];
        row.key.iter().chain(sides.into_iter().flatten().flatten())
    });
    assert!(cells.all(Option::is_none));
    // The script spells the values out.
    let error = masks.undo_script(&images).unwrap_err();
    assert_eq!(short(&error), "masking_rules_damaged");

    let undo = w.request_from(&preview, false);
    assert!(!undo.to_json().unwrap().contains("fine"));
    let mut context = w.context();
    context.masks = Masks::for_change(damaged_rules(&w), &undo.body.change, &w.profile).unwrap();
    let report = run(&w.profile, &undo, context).await.unwrap();
    assert_eq!(report.outcome, RunOutcome::Committed);
    assert_eq!(normal(w.rows().await), BEFORE);
}

#[tokio::test]
async fn a_preview_from_before_a_new_mask_is_not_saved() {
    let mut w = world(DatabaseType::Sqlite).await;
    let sql = "UPDATE orders SET status = note WHERE id = 1";
    let old = w.preview(sql).await;
    let check = |masks: &Masks, found: &Preview| {
        masks.check_shown(&found.change, &found.target, &found.effect)
    };
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    assert_eq!(check(&masks, &old), Ok(()));

    w.profile.masking.include = vec![hide("orders.note")];
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    let error = check(&masks, &old).unwrap_err();
    assert_eq!(short(&error), "masks_changed");
    // The new status is a copy of the masked note.
    assert!(error.to_string().contains("status"), "{error}");
    let new = masks.preview(&w.profile, sql).await.unwrap();
    assert_eq!(check(&masks, &new), Ok(()));

    // Nothing was masked when it is the rules that cannot be read.
    let masks = Masks::everything(damaged_rules(&w).unwrap_err());
    assert_eq!(key(check(&masks, &old)), "masking_rules_damaged");
    // The preview of an undo shows nothing then, and can be saved.
    let mut hidden = old.clone();
    hidden.effect.hidden = hidden.effect.columns.clone();
    let keys = hidden.effect.key_columns.clone();
    hidden.effect.hidden.extend(keys);
    assert_eq!(check(&masks, &hidden), Ok(()));
}

/// Deleting a connection deletes its masks.
#[tokio::test]
async fn a_run_remembers_the_masks_of_a_deleted_connection() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.profile.masking.include = vec![hide("orders.note")];
    let request = w
        .request("UPDATE orders SET status = note WHERE id = 1", false)
        .await;
    let mut context = w.context();
    context.masks = Masks::new(MaskingRules::default(), &w.profile);
    let done = run(&w.profile, &request, context).await.unwrap();
    let mut images = w.store.images(done.run).unwrap();
    let script = |rules: MaskingRules, saved: &[ConnectionProfile], images: &RunImages| {
        Masks::for_run(rules, saved, images)?.undo_script(images)
    };
    let rules = MaskingRules::default;
    let error = script(rules(), &[], &images).unwrap_err();
    assert_eq!(short(&error), "masked_undo");
    assert!(error.to_string().contains("note"), "{error}");

    // Saved again, without the mask.
    w.profile.masking = Default::default();
    let again = [w.profile.clone()];
    assert_eq!(key(script(rules(), &again, &images)), "masked_undo");
    let masks = Masks::new(rules(), &w.profile);
    let undo = masks.undo_preview(&w.profile, &images).await.unwrap();
    assert_eq!(undo.effect.row_count, 1);
    assert!(!format!("{:?}", undo.effect.rows).contains("fine"));

    // The ways out that the message names.
    let mut lifted = w.profile.clone();
    lifted.masking.exclude = vec![hide("orders.note")];
    let shown = script(rules(), &[lifted], &images).unwrap();
    assert!(shown.contains("'open'"), "{shown}");
    let off = MaskingRules {
        enabled: false,
        ..rules()
    };
    assert!(script(off.clone(), &[], &images).is_ok());

    // A record that does not say what was masked.
    images.hidden = None;
    assert_eq!(key(script(rules(), &[], &images)), "run_masks_unknown");
    assert!(script(rules(), &again, &images).is_ok());
    assert!(script(off, &[], &images).is_ok());
    let undo = masks.undo_preview(&w.profile, &images).await.unwrap();
    assert!(!format!("{:?}", undo.effect.rows).contains("fine"));
}

/// Each is a copy of the other, so neither can be left to the other's mask.
#[tokio::test]
async fn a_run_remembers_the_masks_of_two_columns_that_were_swapped() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.profile.masking.include = vec![hide("orders.note"), hide("orders.status")];
    let sql = "UPDATE orders SET status = note, note = status WHERE id = 1";
    let request = w.request(sql, false).await;
    let mut context = w.context();
    context.masks = Masks::new(MaskingRules::default(), &w.profile);
    let done = run(&w.profile, &request, context).await.unwrap();
    let images = w.store.images(done.run).unwrap();
    let masks = Masks::for_run(MaskingRules::default(), &[], &images).unwrap();
    let error = masks.undo_script(&images).unwrap_err();
    assert_eq!(short(&error), "masked_undo");
}

#[tokio::test]
async fn a_mask_from_the_formats_hides_whatever_the_rules_say() {
    let mut w = world(DatabaseType::Sqlite).await;
    // A dot can be part of the name.
    w.profile.masking.exclude = vec![hide("orders.Customer No.")];
    let masks = Masks::new(MaskingRules::default(), &w.profile);
    let target = w.preview("DELETE FROM orders WHERE id = 1").await.target;
    assert!(!masks.hides(&target, "Customer No."));
    let masks = masks.also_hiding(&["Customer No.".to_string()]);
    assert!(masks.hides(&target, "Customer No."));

    let off = MaskingRules {
        enabled: false,
        ..MaskingRules::default()
    };
    for (rules, shown) in [
        (MaskingRules::default(), "orders.note"),
        (MaskingRules::default(), "ord*"),
        (MaskingRules::default(), "orders?note"),
        (off, "orders.note"),
    ] {
        w.profile.masking.exclude = vec![hide(shown)];
        let masks = Masks::new(rules, &w.profile);
        let sql = "UPDATE orders SET status = note WHERE id = 1";
        let found = masks.preview(&w.profile, sql).await.unwrap();
        assert!(found.effect.hidden.is_empty());
        let masks = masks.also_hiding(&["note".to_string()]);
        let found = masks.preview(&w.profile, sql).await.unwrap();
        assert!(!format!("{:?}", found.effect.rows).contains("fine"));
    }
}

/// SQL Server and MySQL take `CONTRASEÑA` and `contraseña` for one column, so
/// what a statement or a file calls hidden must be found in either case.
#[tokio::test]
async fn a_hidden_column_is_found_by_an_accented_name_in_another_case() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql("ALTER TABLE orders ADD COLUMN \"contraseña\" VARCHAR DEFAULT 'ábrete'")
        .await;
    let options = PreviewOptions {
        hidden: vec!["CONTRASEÑA".into()],
    };
    let sql = "DELETE FROM orders WHERE id = 1";
    let found = super::preview(&w.profile, sql, &options).await.unwrap();
    assert_eq!(found.effect.hidden, ["contraseña"]);
    assert!(!format!("{:?}", found.effect.rows).contains("ábrete"));
}

#[test]
fn a_copy_is_found_by_an_accented_name_in_another_case() {
    let source = Source {
        column: "note".into(),
        reads: vec!["CONTRASEÑA".into()],
        of_row: Vec::new(),
        query: None,
    };
    let mut hidden = vec!["contraseña".to_string()];
    super::preview::spread(&mut hidden, &[source]);
    assert_eq!(hidden, ["contraseña", "note"]);
}

#[tokio::test]
async fn an_opened_request_is_blanked_by_an_accented_name_in_another_case() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql("ALTER TABLE orders ADD COLUMN \"contraseña\" VARCHAR DEFAULT 'ábrete'")
        .await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let mut body = request.body.clone();
    assert!(format!("{:?}", body.effect.rows).contains("ábrete"));
    body.effect.hidden = vec!["CONTRASEÑA".into()];
    Masks::from(MaskingRules::default()).cover(&mut body);
    assert!(!format!("{:?}", body.effect.rows).contains("ábrete"));
}

fn masks_for(db: DatabaseType) -> Masks {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: String::new(),
    };
    let mut profile = ConnectionProfile::sql_login("desk", "box", "", secret);
    profile.database_type = db;
    Masks::new(MaskingRules::default(), &profile)
}

/// The driver puts SQL Server's whole message in quotes.
#[test]
fn an_error_of_sql_server_keeps_its_names_and_loses_its_values() {
    let mut masks = masks_for(DatabaseType::SqlServer);
    masks.include_for_test(hide("people.email"));
    let told = |message: &str, code: u32| {
        let detail = format!(
            "Query execution error: Token error: '{message}' on server box executing add on line 1 (code: {code}, state: 1, class: 14)"
        );
        masks.error(database_error(detail), "", None).to_string()
    };
    let taken = told(
        "Violation of PRIMARY KEY constraint 'PK_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (nora@example.com).",
        2627,
    );
    assert!(taken.contains("PK_people") && taken.contains("dbo.people"));
    let index = told(
        "Cannot insert duplicate key row in object 'dbo.it's (old) people' with unique index 'one'. The duplicate key value is (nora@example.com' on server box).",
        2601,
    );
    assert!(index.contains("dbo.it's"), "{index}");
    for told in [taken, index] {
        assert!(!told.contains("nora"), "{told}");
    }
    for (message, code) in [
        // Another language may put the value anywhere.
        (
            "Eine Zeile mit doppeltem Schlüssel kann in das Objekt 'dbo.people' mit dem eindeutigen Index 'one' nicht eingefügt werden. Der doppelte Schlüsselwert ist (nora@example.com).",
            2601,
        ),
        (
            "Violation de la contrainte UNIQUE KEY 'one'. Impossible d'insérer une clé en double dans l'objet 'dbo.people'. Valeur de clé dupliquée : (nora@example.com).",
            2627,
        ),
        // No parenthesis to cut at.
        (
            "Violation of UNIQUE KEY constraint 'one'. The duplicate key value is nora",
            2627,
        ),
    ] {
        let told = told(message, code);
        assert!(!told.contains("nora"), "{told}");
        assert!(
            !told.contains("people") && !told.contains("UNIQUE"),
            "{told}"
        );
    }
    let ended = told(
        "The transaction ended in the trigger. The batch has been aborted.",
        3609,
    );
    assert!(ended.contains("ended in the trigger"), "{ended}");
    for (message, code) in [
        ("Nora may not be changed", 50001),
        (
            "Arithmetic overflow error for data type tinyint, value = 300.",
            220,
        ),
        (
            "Conversion failed when converting the varchar value 'nora' to data type int.",
            245,
        ),
    ] {
        let told = told(message, code).to_lowercase();
        assert!(!told.contains("nora") && !told.contains("300"), "{told}");
    }
}

/// A trigger elsewhere may write exactly what SQL Server's driver would.
#[test]
fn a_message_that_looks_like_sql_servers_keeps_its_value_hidden() {
    let copied = "Token error: 'nora@example.com is not allowed' on server box executing add on line 1 (code: 547, state: 1, class: 16)";
    let start = format!("Query execution error: {copied}");
    let later = format!("Query execution error: ERROR: {copied}");
    for (db, detail) in [
        (Some(DatabaseType::Postgres), &start),
        (Some(DatabaseType::MySql), &start),
        (None, &start),
        (Some(DatabaseType::SqlServer), &later),
    ] {
        let mut masks = Masks::from(MaskingRules::default());
        if let Some(db) = db {
            masks = masks_for(db);
        }
        masks.include_for_test(hide("people.email"));
        let told = masks.error(database_error(detail.clone()), "", None);
        assert!(!told.to_string().contains("nora"), "{db:?}: {told}");
    }
}

/// A file database whose server says how a transaction ended.
struct Recorded(ConnectionProfile, Option<&'static str>);

#[async_trait]
impl Connector for Recorded {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        let real = ProfileConnector(self.0.clone()).open().await?;
        Ok(Box::new(RecordedSession(real, self.1)))
    }
}

struct RecordedSession(Box<dyn ChangeSession>, Option<&'static str>);

#[async_trait]
impl ChangeSession for RecordedSession {
    fn database_type(&self) -> DatabaseType {
        self.0.database_type()
    }
    async fn query(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
        if sql.contains("txid_status") {
            let state = self
                .1
                .map_or(CellValue::Null, |s| CellValue::String(s.into()));
            return Ok(vec![vec![state]]);
        }
        self.0.query(sql, params).await
    }
    async fn execute(&mut self, sql: &str) -> StudioResult<u64> {
        self.0.execute(sql).await
    }
    async fn batch(&mut self, sql: &str) -> StudioResult<()> {
        self.0.batch(sql).await
    }
}

/// The rows show the change, but the server says that the run's transaction
/// was rolled back: somebody else made the same change.
#[tokio::test]
async fn a_record_that_contradicts_the_rows_is_not_a_rollback() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let run = w.run(&request).await.unwrap().run;
    let images = w.store.images(run).unwrap();
    let mark = Some(Mark::Number("7".into()));
    let rolled_back = Some(false);
    for (state, record, kept) in [
        (Some("aborted"), Some(false), None),
        (Some("committed"), Some(true), None),
        (None, None, None),
    ] {
        let found = probe(&Recorded(w.profile.clone(), state), &images, &mark).await;
        assert_eq!((found.rows, found.record), (Some(true), record));
        assert_eq!(settled(found.rows, rolled_back, found.record), kept);
    }
    // With the session gone, the record alone is enough to doubt the rows.
    let found = probe(
        &Recorded(w.profile.clone(), Some("aborted")),
        &images,
        &mark,
    )
    .await;
    assert_eq!(settled(found.rows, None, found.record), None);
}

/// Fails the commit after making the history unwritable, as a full disk does.
struct FullDisk(Faulty, std::path::PathBuf);

#[async_trait]
impl Connector for FullDisk {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        Ok(Box::new(FullDiskSession(
            self.0.open().await?,
            self.1.clone(),
        )))
    }
}

struct FullDiskSession(Box<dyn ChangeSession>, std::path::PathBuf);

fn writable(path: &std::path::Path, yes: bool) {
    let mut rights = std::fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    rights.set_readonly(!yes);
    std::fs::set_permissions(path, rights).unwrap();
}

#[async_trait]
impl ChangeSession for FullDiskSession {
    fn database_type(&self) -> DatabaseType {
        self.0.database_type()
    }
    async fn query(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
        self.0.query(sql, params).await
    }
    async fn execute(&mut self, sql: &str) -> StudioResult<u64> {
        self.0.execute(sql).await
    }
    async fn batch(&mut self, sql: &str) -> StudioResult<()> {
        if sql == "COMMIT" {
            writable(&self.1, false);
        }
        self.0.batch(sql).await
    }
}

#[tokio::test]
async fn recorded_values_stay_until_the_rollback_is_in_the_history() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let place = address(&w.profile);
    let history = w._dir.path().join("history").join("history.jsonl");
    let connector = FullDisk(faulty(&w, false, true, 0), history.clone());
    let report = run_on(&connector, &place, &request, &w.context())
        .await
        .unwrap();
    assert!(matches!(report.outcome, RunOutcome::RolledBack(_)));
    writable(&history, true);
    let last = w.store.runs().unwrap().remove(0).last;
    assert_eq!(last.event, HistoryEvent::Started);
    // So the run can still be checked, and then the request runs again.
    assert_eq!(key(w.run(&request).await), "outcome_open");
    let real = ProfileConnector(w.profile.clone());
    let found = settle_on(&real, &place, &w.store, report.run, None).await;
    assert!(matches!(found.unwrap(), RunOutcome::RolledBack(_)));
    let again = w.run(&request).await.unwrap();
    assert_eq!(again.outcome, RunOutcome::Committed);
}

#[tokio::test]
async fn sqlite_checks_foreign_keys_whatever_the_startup_sql_says() {
    let mut w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TABLE lines (id INTEGER PRIMARY KEY, o INT REFERENCES orders(id) ON DELETE CASCADE); \
         INSERT INTO lines VALUES (1, 1)",
    )
    .await;
    let delete = "DELETE FROM orders WHERE id = 1";
    let told = format!("{:?}", w.preview(delete).await.effect.warnings);
    assert!(!told.contains("KeyChecksWereOff"), "{told}");
    w.profile.startup_sql = Some("PRAGMA foreign_keys = OFF".into());
    let told = format!("{:?}", w.preview(delete).await.effect.warnings);
    assert!(
        told.contains("KeyChecksWereOff") && told.contains("lines"),
        "{told}"
    );
    let request = w.request(delete, false).await;
    assert_eq!(
        w.run(&request).await.unwrap().outcome,
        RunOutcome::Committed
    );
    let mut session = w.session().await;
    let left = session.query("SELECT id FROM lines", &[]).await.unwrap();
    assert!(left.is_empty(), "the cascade ran");
}

/// Another connection with other settings gets other warnings for the same rows.
#[tokio::test]
async fn rows_not_counted_are_neither_none_nor_the_approved_number() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TABLE lines (id INTEGER PRIMARY KEY, order_id INTEGER REFERENCES orders ON DELETE CASCADE);\
         INSERT INTO lines VALUES (1, 1), (2, 1);",
    )
    .await;
    // Orders 1 and 3 reach two rows and none.
    for (id, counted) in [(1, Some(2)), (3, Some(0))] {
        let sql = format!("DELETE FROM orders WHERE id = {id}");
        let mut preview = w.preview(&sql).await;
        let Some(Warning::Cascade { rows, .. }) = preview
            .effect
            .warnings
            .iter_mut()
            .find(|w| matches!(w, Warning::Cascade { .. }))
        else {
            panic!("no cascade");
        };
        assert_eq!(*rows, counted);
        *rows = None;
        let request = w.request_from(&preview, false);
        assert_eq!(rolled_back(w.run(&request).await), "other_warnings");
    }
}

#[tokio::test]
async fn other_warnings_are_not_called_changed_data() {
    let mut w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    w.profile.startup_sql = Some("PRAGMA foreign_keys = OFF".into());
    assert_eq!(rolled_back(w.run(&request).await), "other_warnings");
}

#[tokio::test]
async fn a_generated_column_changes_with_its_source() {
    let w = world(DatabaseType::Sqlite).await;
    w.sql(
        "CREATE TABLE codes (id INTEGER PRIMARY KEY, a INT, b INT, twice INT GENERATED ALWAYS AS (a * 2) STORED UNIQUE); \
         CREATE TABLE uses (id INTEGER PRIMARY KEY, c INT REFERENCES codes(twice) ON UPDATE CASCADE); \
         INSERT INTO codes (id, a, b) VALUES (1, 1, 1); INSERT INTO uses VALUES (1, 2)",
    )
    .await;
    let request = w
        .request("UPDATE codes SET a = 5 WHERE id = 1", false)
        .await;
    let told = format!("{:?}", request.body.effect.warnings);
    assert!(told.contains("uses"), "{told}");
    let run = w.run(&request).await.unwrap().run;
    let images = w.store.images(run).unwrap();
    let undo = undo_preview(&w.profile, &images, &PreviewOptions::default()).await;
    let told = format!("{:?}", undo.unwrap().effect.warnings);
    assert!(told.contains("uses"), "{told}");
}

#[tokio::test]
async fn a_warning_from_a_newer_version_leaves_the_history_readable() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    w.run(&request).await.unwrap();
    let mut last = w.store.runs().unwrap().remove(0).last;
    let mut json = serde_json::to_value(&last).unwrap();
    json["warnings"] = serde_json::json!([
        {"kind": "from_the_future", "depth": 3},
        {"kind": "hidden_triggers"},
        {"kind": "trigger", "name": "t", "more": 1},
    ]);
    last = serde_json::from_value(json).unwrap();
    let wanted = [
        Warning::Unrecognized,
        Warning::HiddenTriggers,
        Warning::Unrecognized,
    ];
    assert_eq!(last.warnings, wanted);
    w.store.append(last).unwrap();
    assert_eq!(w.store.runs().unwrap()[0].last.warnings, wanted);
    // Nobody can approve a warning that this version cannot show.
    for kind in ["from_the_future", "unrecognized"] {
        let line = serde_json::json!({ "kind": kind });
        assert!(serde_json::from_value::<Warning>(line).is_err(), "{kind}");
    }
}

#[tokio::test]
async fn a_contradiction_stays_one() {
    let w = world(DatabaseType::Sqlite).await;
    let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
    let place = address(&w.profile);
    let connector = faulty(&w, true, false, 0);
    let report = run_on(&connector, &place, &request, &w.context()).await;
    let run = report.unwrap().run;
    let mut last = w.store.runs().unwrap().remove(0).last;
    last.ended = Some(true);
    last.contradicted = true;
    w.store.append(last).unwrap();
    let real = ProfileConnector(w.profile.clone());
    let found = settle_on(&real, &place, &w.store, run, None).await;
    assert_eq!(found.unwrap(), RunOutcome::Unknown);
    assert_eq!(key(w.run(&request).await), "outcome_contradicted");
}

#[tokio::test]
async fn a_later_check_does_not_overturn_what_the_database_said() {
    for (commits, ended, outcome) in [
        (true, Some(false), HistoryEvent::Unknown),
        (false, Some(true), HistoryEvent::Unknown),
        (true, Some(true), HistoryEvent::Committed),
        (false, None, HistoryEvent::RolledBack),
    ] {
        let w = world(DatabaseType::Sqlite).await;
        let request = w.request("DELETE FROM orders WHERE id = 1", false).await;
        let place = address(&w.profile);
        let connector = faulty(&w, commits, false, 0);
        let report = run_on(&connector, &place, &request, &w.context())
            .await
            .unwrap();
        assert_eq!(report.outcome, RunOutcome::Unknown);
        let mut last = w.store.runs().unwrap().remove(0).last;
        // Entries written before this was recorded have no such field.
        let line = serde_json::to_string(&last).unwrap();
        for field in ["ended", "contradicted", "warnings"] {
            assert!(!line.contains(field), "{line}");
        }
        last.ended = ended;
        w.store.append(last).unwrap();
        let real = ProfileConnector(w.profile.clone());
        let found = settle_on(&real, &place, &w.store, report.run, None)
            .await
            .unwrap();
        let last = w.store.runs().unwrap().remove(0).last;
        assert_eq!((last.event, last.ended), (outcome, ended), "{found:?}");
    }
}
