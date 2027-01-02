//! End-to-end runs between real SQLite files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use sqlly_core::{
    ConnectionProfile, DatabaseType, SecretProvider, SecretRef, SqlParam, StudioError, StudioResult,
};
use tokio_util::sync::CancellationToken;

use super::plan::tests::{plan, table};
use super::plan::{Commit, Mask, Mode, SyncPlan, SyncTable};
use super::prove::check_again;
use super::receipt::{Judged, Receipt, State};
use super::run::{Action, Ends, OnStep, SyncError, apply, look, preview};
use crate::datacompare::proof::doubt::connection_key;
use crate::datacompare::proof::reader::Side;
use crate::masking::MaskingRules;
use crate::services::Services;
use crate::transfer::sink::{NativeSink, TransferSink, open_sink};

struct Pair {
    dir: tempfile::TempDir,
    ends: Ends,
}

fn profile(path: &Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "sync",
        path.to_string_lossy().as_ref(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;
    profile
}

impl Pair {
    fn new(source: &str, target: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let services = Services::new();
        let open = |name: &str, sql: &str| {
            let path = dir.path().join(name);
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(sql).unwrap();
            Side::new(
                profile(&path),
                services.queries.clone(),
                MaskingRules::default(),
            )
            .unwrap()
        };
        let ends = Ends {
            source: open("source.db", source),
            target: open("target.db", target),
        };
        Self { dir, ends }
    }

    fn target(&self) -> PathBuf {
        self.dir.path().join("target.db")
    }

    fn plan(&self, tables: Vec<SyncTable>) -> SyncPlan {
        let mut plan = plan(tables);
        plan.source_key = connection_key(&self.ends.source.profile);
        plan.target_key = connection_key(&self.ends.target.profile);
        plan
    }

    fn read(&self, sql: &str) -> Vec<String> {
        let db = rusqlite::Connection::open(self.target()).unwrap();
        let mut statement = db.prepare(sql).unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .unwrap();
        rows.map(|r| r.unwrap().unwrap_or("-".into())).collect()
    }

    async fn apply(&self, plan: &SyncPlan, removals: u64) -> Result<Receipt, SyncError> {
        let mut sink = open_sink(&self.ends.target.profile).await.unwrap();
        apply(
            plan,
            &self.ends,
            &mut sink,
            removals,
            &CancellationToken::new(),
            &quiet(),
        )
        .await
    }
}

fn quiet() -> OnStep {
    Arc::new(|_| {})
}

fn with(name: &str, mode: Mode) -> SyncTable {
    SyncTable {
        mode,
        ..table(name)
    }
}

const ORDERS: &str = "CREATE TABLE orders (id INTEGER PRIMARY KEY, note TEXT);";
const ALL_ORDERS: &str = "SELECT id || ':' || COALESCE(note, '-') FROM orders ORDER BY id";

fn orders() -> Pair {
    Pair::new(
        &format!("{ORDERS} INSERT INTO orders VALUES (1, 'a'), (2, 'new'), (3, 'c');"),
        &format!("{ORDERS} INSERT INTO orders VALUES (1, 'a'), (2, 'old'), (9, 'mine');"),
    )
}

#[tokio::test]
async fn a_dry_run_shows_every_change_and_writes_none() {
    let pair = orders();
    let plan = pair.plan(vec![with("orders", Mode::Mirror)]);
    let cancel = CancellationToken::new();
    let found = look(&pair.ends, (&[], &[]), None, &cancel).await.unwrap();
    let seen = preview(&found, &plan, &pair.ends, &cancel, &quiet())
        .await
        .unwrap();
    let counts = &seen.tables[0].counts;
    assert_eq!(
        (
            counts.added,
            counts.changed,
            counts.removed,
            counts.unchanged
        ),
        (1, 1, 1, 1)
    );
    let changed = seen.tables[0]
        .samples
        .iter()
        .find(|s| s.action == Action::Change)
        .unwrap();
    assert_eq!(changed.key, ["2"]);
    assert_eq!(changed.cells[0].before.as_deref(), Some("old"));
    assert_eq!(changed.cells[0].after.as_deref(), Some("new"));
    assert_eq!(pair.read(ALL_ORDERS), ["1:a", "2:old", "9:mine"]);
}

#[tokio::test]
async fn a_plan_says_that_rows_changed_by_others_can_be_lost() {
    let cancel = CancellationToken::new();
    let warned = async |pair: &Pair, table: SyncTable| {
        let plan = pair.plan(vec![table]);
        let found = look(&pair.ends, (&[], &[]), None, &cancel).await.unwrap();
        let resolution = found.resolve(&plan, &pair.ends, &[]);
        assert!(resolution.blockers.is_empty(), "{:?}", resolution.blockers);
        let mut warnings = resolution.warnings.iter();
        warnings.any(|w| w.key() == Some("services.sync.others_changes"))
    };
    assert!(warned(&orders(), table("orders")).await);
    // Nobody else writes to a table that the run makes itself.
    let pair = Pair::new(ORDERS, "CREATE TABLE other (id INTEGER);");
    let mut made = table("orders");
    made.create = true;
    assert!(!warned(&pair, made).await);
}

#[tokio::test]
async fn a_merge_keeps_extra_rows_and_the_receipt_says_so() {
    let pair = orders();
    let plan = pair.plan(vec![table("orders")]);
    let receipt = pair.apply(&plan, 0).await.unwrap();
    assert_eq!(receipt.state, State::Saved, "{:?}", receipt.error);
    assert_eq!(pair.read(ALL_ORDERS), ["1:a", "2:new", "3:c", "9:mine"]);
    assert_eq!(
        receipt.judge(),
        Judged::MatchesExcept {
            kept: 1,
            uncompared: vec![],
            tolerated: 0
        },
        "{}",
        receipt.text()
    );
    assert_eq!(Receipt::from_json(&receipt.to_json()).unwrap(), receipt);
}

#[tokio::test]
async fn a_mirror_removes_no_more_than_was_confirmed() {
    let pair = orders();
    let plan = pair.plan(vec![with("orders", Mode::Mirror)]);
    let refused = pair.apply(&plan, 0).await.unwrap();
    assert_eq!(refused.state, State::RolledBack);
    assert_eq!(pair.read(ALL_ORDERS), ["1:a", "2:old", "9:mine"]);
    let receipt = pair.apply(&plan, 1).await.unwrap();
    assert_eq!(receipt.judge(), Judged::Matches, "{}", receipt.text());
    assert_eq!(pair.read(ALL_ORDERS), ["1:a", "2:new", "3:c"]);

    // The same receipt, checked after someone changed the target.
    let db = rusqlite::Connection::open(pair.target()).unwrap();
    db.execute_batch("UPDATE orders SET note = 'x' WHERE id = 1")
        .unwrap();
    drop(db);
    let again = check_again(&receipt, &pair.ends, &CancellationToken::new(), &quiet())
        .await
        .unwrap();
    assert!(matches!(
        again.judge(),
        Judged::Different { changed: 1, .. }
    ));
}

#[tokio::test]
async fn circles_of_foreign_keys_are_written_and_removed() {
    let schema = "CREATE TABLE staff (id INTEGER PRIMARY KEY, boss INTEGER REFERENCES staff(id), team INTEGER REFERENCES teams(id)); CREATE TABLE teams (id INTEGER PRIMARY KEY, lead INTEGER NOT NULL REFERENCES staff(id));";
    let pair = Pair::new(
        &format!(
            "PRAGMA foreign_keys = OFF; {schema} INSERT INTO staff VALUES (1, 2, 7), (2, 1, 7); INSERT INTO teams VALUES (7, 2);"
        ),
        &format!(
            "PRAGMA foreign_keys = OFF; {schema} INSERT INTO staff VALUES (5, 6, 8), (6, 5, 8); INSERT INTO teams VALUES (8, 5);"
        ),
    );
    let plan = pair.plan(vec![
        with("teams", Mode::Mirror),
        with("staff", Mode::Mirror),
    ]);
    let receipt = pair.apply(&plan, 3).await.unwrap();
    assert_eq!(receipt.judge(), Judged::Matches, "{}", receipt.text());
    assert_eq!(
        pair.read("SELECT id || ':' || boss || ':' || team FROM staff ORDER BY id"),
        ["1:2:7", "2:1:7"]
    );
}

#[tokio::test]
async fn a_masked_column_is_never_copied_and_never_called_a_match() {
    let pair = Pair::new(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, password TEXT); INSERT INTO people VALUES (1, 'ann', 'hunter2');",
        "CREATE TABLE other (id INTEGER);",
    );
    let mut one = table("people");
    one.create = true;
    one.set_mask("name", Some(Mask::Hash));
    let receipt = pair.apply(&pair.plan(vec![one]), 0).await.unwrap();
    assert_eq!(receipt.state, State::Saved, "{}", receipt.text());
    let written = pair.read("SELECT COALESCE(name, '') || COALESCE(password, '') FROM people");
    assert!(!written[0].contains("ann") && !written[0].contains("hunter2"));
    let Judged::MatchesExcept { uncompared, .. } = receipt.judge() else {
        panic!("{}", receipt.text())
    };
    assert_eq!(uncompared.len(), 2);
    assert!(!receipt.to_json().contains("hunter2"));
}

/// Refuses with an error of PostgreSQL that quotes the whole stored row: the
/// first update, or the commit.
struct QuotesTheRow {
    sink: NativeSink,
    at_commit: bool,
}

fn quoted_row() -> StudioError {
    StudioError::QueryExecution("Failing row contains (1, bob, hunter2).".into())
}

#[async_trait]
impl TransferSink for QuotesTheRow {
    fn database_type(&self) -> DatabaseType {
        self.sink.database_type()
    }
    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        if !self.at_commit && sql.starts_with("UPDATE") {
            assert!(!sql.contains("password"), "{sql}");
            return Err(quoted_row());
        }
        self.sink.execute(sql, params).await
    }
    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<sqlly_core::CellValue>>> {
        self.sink.query(sql).await
    }
    async fn begin(&mut self) -> StudioResult<()> {
        self.sink.begin().await
    }
    async fn commit(&mut self) -> StudioResult<()> {
        if self.at_commit {
            return Err(quoted_row());
        }
        self.sink.commit().await
    }
    async fn rollback(&mut self) -> StudioResult<()> {
        self.sink.rollback().await
    }
}

#[tokio::test]
async fn an_error_does_not_quote_a_masked_column_the_statement_leaves_out() {
    const PEOPLE: &str = "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, password TEXT);";
    for at_commit in [false, true] {
        let pair = Pair::new(
            &format!("{PEOPLE} INSERT INTO people VALUES (1, 'bob', 'other');"),
            &format!("{PEOPLE} INSERT INTO people VALUES (1, 'ann', 'hunter2');"),
        );
        let mut people = with("people", Mode::Mirror);
        people.leave_out = vec!["password".into()];
        let plan = pair.plan(vec![people]);
        let mut sink = QuotesTheRow {
            sink: open_sink(&pair.ends.target.profile).await.unwrap(),
            at_commit,
        };
        let cancel = CancellationToken::new();
        let receipt = apply(&plan, &pair.ends, &mut sink, 0, &cancel, &quiet())
            .await
            .unwrap();
        for said in [receipt.text(), receipt.to_json()] {
            assert!(said.contains("Failing row contains"), "{said}");
            assert!(!said.contains("hunter2"), "{said}");
        }
    }
}

#[tokio::test]
async fn hostile_names_are_only_names() {
    let sql = "CREATE TABLE \"o'r\"\"d; DROP TABLE x--\" (\"a b\" INTEGER PRIMARY KEY, \"sel]ect`\" TEXT);";
    let pair = Pair::new(
        &format!("{sql} INSERT INTO \"o'r\"\"d; DROP TABLE x--\" VALUES (1, 'it''s; --');"),
        &format!("{sql} CREATE TABLE x (id INTEGER);"),
    );
    let plan = pair.plan(vec![table("o'r\"d; DROP TABLE x--")]);
    let receipt = pair.apply(&plan, 0).await.unwrap();
    assert_eq!(receipt.judge(), Judged::Matches, "{}", receipt.text());
    assert_eq!(pair.read("SELECT COUNT(*) || '' FROM x"), ["0"]);
}

#[tokio::test]
async fn a_query_result_is_copied_and_proven() {
    let pair = Pair::new(
        &format!("{ORDERS} INSERT INTO orders VALUES (1, 'a'), (2, 'b'), (3, NULL);"),
        ORDERS,
    );
    let mut one = with("orders", Mode::Mirror);
    one.source = super::run::query_name();
    let mut plan = pair.plan(vec![one]);
    plan.query = Some("SELECT id, note FROM orders WHERE id > 1 -- the rest".into());
    let receipt = pair.apply(&plan, 0).await.unwrap();
    assert_eq!(receipt.judge(), Judged::Matches, "{}", receipt.text());
    assert_eq!(pair.read(ALL_ORDERS), ["2:b", "3:-"]);
    plan.query = Some("DELETE FROM orders".into());
    assert!(matches!(
        pair.apply(&plan, 0).await,
        Err(SyncError::Refused(_))
    ));
}

#[tokio::test]
async fn what_cannot_be_done_is_refused_before_anything_is_sent() {
    let pair = Pair::new(
        "CREATE TABLE log (line TEXT); CREATE TABLE gone (id INTEGER PRIMARY KEY);",
        "CREATE TABLE log (line TEXT);",
    );
    let mut moved = pair.plan(vec![with("log", Mode::Replace)]);
    moved.target_key = "another".into();
    for plan in [
        pair.plan(vec![table("log")]),
        pair.plan(vec![table("gone")]),
        pair.plan(vec![table("never")]),
        moved,
    ] {
        assert!(matches!(
            pair.apply(&plan, 0).await,
            Err(SyncError::Refused(_))
        ));
    }
}

/// Fails at the first statement that holds a word.
struct Breaks(NativeSink, &'static str);

#[async_trait]
impl TransferSink for Breaks {
    fn database_type(&self) -> DatabaseType {
        self.0.database_type()
    }
    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        if sql.contains(self.1) {
            return Err(StudioError::QueryExecution("connection reset".into()));
        }
        self.0.execute(sql, params).await
    }
    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<sqlly_core::CellValue>>> {
        self.0.query(sql).await
    }
    async fn begin(&mut self) -> StudioResult<()> {
        self.0.begin().await
    }
    async fn commit(&mut self) -> StudioResult<()> {
        self.0.commit().await
    }
    async fn rollback(&mut self) -> StudioResult<()> {
        self.0.rollback().await
    }
}

#[tokio::test]
async fn a_run_that_breaks_leaves_the_rows_as_they_were_and_proves_nothing() {
    let pair = orders();
    let plan = pair.plan(vec![with("orders", Mode::Mirror)]);
    let mut sink = Breaks(
        open_sink(&pair.ends.target.profile).await.unwrap(),
        "DELETE",
    );
    let receipt = apply(
        &plan,
        &pair.ends,
        &mut sink,
        1,
        &CancellationToken::new(),
        &quiet(),
    )
    .await
    .unwrap();
    drop(sink);
    assert_eq!(receipt.state, State::RolledBack);
    assert_eq!(receipt.judge(), Judged::NotProven);
    assert!(receipt.tables.iter().all(|t| !t.saved));
    assert_eq!(pair.read(ALL_ORDERS), ["1:a", "2:old", "9:mine"]);
}

#[test]
fn a_receipt_that_was_changed_is_refused() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let receipt = runtime.block_on(async {
        let pair = orders();
        let plan = pair.plan(vec![table("orders")]);
        pair.apply(&plan, 0).await.unwrap()
    });
    let written = receipt.to_json();
    for (was, now) in [
        ("\"different\"", "\"matched\""),
        ("\"state\": \"saved\"", "\"state\": \"rolled_back\""),
        ("\"added\": 1", "\"added\": 7"),
        ("\"mode\": \"merge\"", "\"mode\": \"mirror\""),
    ] {
        let forged = written.replace(was, now);
        assert_ne!(forged, written, "{was}");
        assert!(Receipt::from_json(&forged).is_err(), "{was}");
    }
    // Sealed again by someone who knows how: the verdict must still follow.
    let mut forged = receipt.clone();
    for report in forged.proof.iter_mut().flat_map(|p| &mut p.tables) {
        report.verdict = crate::datacompare::proof::report::Verdict::Matched;
    }
    assert_ne!(forged, receipt);
    assert!(Receipt::from_json(&forged.to_json()).is_err());
}

const FAMILY: &str = "CREATE TABLE parent (id INTEGER PRIMARY KEY); CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent(id) ON DELETE CASCADE);";

#[tokio::test]
async fn a_cascade_never_takes_rows_that_nobody_was_asked_about() {
    let pair = Pair::new(
        &format!("{FAMILY} INSERT INTO parent VALUES (1); INSERT INTO child VALUES (5, 1);"),
        &format!("{FAMILY} INSERT INTO parent VALUES (1), (9); INSERT INTO child VALUES (5, 9);"),
    );
    // Emptying the parent would empty the child, whose rows count as unchanged.
    let plan = pair.plan(vec![
        with("parent", Mode::Replace),
        with("child", Mode::Mirror),
    ]);
    assert!(matches!(
        pair.apply(&plan, 9).await,
        Err(SyncError::Refused(_))
    ));
    // The child keeps pointing at 9, because that column is left out.
    let mut child = with("child", Mode::Mirror);
    child.leave_out = vec!["parent".into()];
    let plan = pair.plan(vec![with("parent", Mode::Mirror), child]);
    let receipt = pair.apply(&plan, 9).await.unwrap();
    assert_eq!(receipt.state, State::RolledBack, "{}", receipt.text());
    assert_eq!(pair.read("SELECT id || '' FROM child"), ["5"]);
    // With the column, the child moves to 1 first and 9 can go.
    let plan = pair.plan(vec![
        with("parent", Mode::Mirror),
        with("child", Mode::Mirror),
    ]);
    let receipt = pair.apply(&plan, 1).await.unwrap();
    assert_eq!(receipt.judge(), Judged::Matches, "{}", receipt.text());
}

#[tokio::test]
async fn a_trigger_that_drops_a_row_stops_the_run() {
    let pair = Pair::new(
        &format!("{ORDERS} INSERT INTO orders VALUES (1, 'a'), (2, 'b');"),
        &format!(
            "{ORDERS} CREATE TRIGGER no_b BEFORE INSERT ON orders WHEN NEW.id = 2 BEGIN SELECT RAISE(IGNORE); END;"
        ),
    );
    let receipt = pair
        .apply(&pair.plan(vec![table("orders")]), 0)
        .await
        .unwrap();
    assert_eq!(receipt.state, State::RolledBack, "{}", receipt.text());
    assert!(pair.read(ALL_ORDERS).is_empty());
}

#[tokio::test]
async fn a_key_the_target_may_repeat_is_not_used() {
    let pair = Pair::new(
        &format!("{ORDERS} INSERT INTO orders VALUES (1, 'a');"),
        "CREATE TABLE orders (id INTEGER, note TEXT); INSERT INTO orders VALUES (1, 'old');",
    );
    assert!(matches!(
        pair.apply(&pair.plan(vec![table("orders")]), 0).await,
        Err(SyncError::Refused(_))
    ));
    let plan = pair.plan(vec![with("orders", Mode::Replace)]);
    let receipt = pair.apply(&plan, 1).await.unwrap();
    assert_eq!(receipt.judge(), Judged::Matches, "{}", receipt.text());
}

#[tokio::test]
async fn a_tolerated_difference_is_named_and_never_called_a_match() {
    let pair = Pair::new(
        "CREATE TABLE prices (id INTEGER PRIMARY KEY, price NUMERIC); INSERT INTO prices VALUES (1, 1.4);",
        "CREATE TABLE prices (id INTEGER PRIMARY KEY, price NUMERIC); INSERT INTO prices VALUES (1, 1);",
    );
    let mut plan = pair.plan(vec![table("prices")]);
    plan.tolerances = serde_json::from_str(r#"{"number_scale": {"digits": 0}}"#).unwrap();
    let receipt = pair.apply(&plan, 0).await.unwrap();
    assert!(
        matches!(
            receipt.judge(),
            Judged::MatchesExcept { tolerated: 1.., .. }
        ),
        "{}",
        receipt.text()
    );
}

#[tokio::test]
async fn sqlite_values_keep_the_type_they_are_stored_with() {
    let schema = "CREATE TABLE loose (id INTEGER PRIMARY KEY, any_value, note TEXT);";
    let pair = Pair::new(
        &format!(
            "{schema} INSERT INTO loose VALUES (1, 'abc', x'FF00'), (2, 5, 'x'), (3, x'01', NULL);"
        ),
        schema,
    );
    let receipt = pair
        .apply(&pair.plan(vec![table("loose")]), 0)
        .await
        .unwrap();
    assert_eq!(receipt.state, State::Saved, "{}", receipt.text());
    assert_eq!(
        pair.read("SELECT typeof(any_value) || ' ' || typeof(note) FROM loose ORDER BY id"),
        ["text blob", "integer text", "blob null"]
    );
}

/// Someone else at the target: writes just before the transaction begins, and
/// tries to write right after.
struct Meddles {
    sink: NativeSink,
    target: PathBuf,
    /// Whether the second write went through.
    got_in: Option<bool>,
}

impl Meddles {
    async fn at(pair: &Pair) -> Self {
        Self {
            sink: open_sink(&pair.ends.target.profile).await.unwrap(),
            target: pair.target(),
            got_in: None,
        }
    }

    fn write(&self, sql: &str) -> bool {
        let db = rusqlite::Connection::open(&self.target).unwrap();
        db.busy_timeout(std::time::Duration::from_millis(200))
            .unwrap();
        db.execute_batch(sql).is_ok()
    }
}

#[async_trait]
impl TransferSink for Meddles {
    fn database_type(&self) -> DatabaseType {
        self.sink.database_type()
    }
    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        self.sink.execute(sql, params).await
    }
    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<sqlly_core::CellValue>>> {
        self.sink.query(sql).await
    }
    async fn begin(&mut self) -> StudioResult<()> {
        assert!(self.write("INSERT INTO orders VALUES (10, 'theirs')"));
        self.sink.begin().await?;
        self.got_in = Some(self.write("INSERT INTO orders VALUES (11, 'theirs')"));
        Ok(())
    }
    async fn commit(&mut self) -> StudioResult<()> {
        self.sink.commit().await
    }
    async fn rollback(&mut self) -> StudioResult<()> {
        self.sink.rollback().await
    }
}

#[tokio::test]
async fn a_locked_run_reads_the_target_after_the_lock_and_keeps_others_out() {
    for (lock, allowed, state) in [
        // Row 10 came before the lock, so the run knows it and asks.
        (true, 1, State::RolledBack),
        (true, 2, State::Saved),
        // Without the lock the target was read before it came.
        (false, 1, State::Saved),
    ] {
        let pair = orders();
        let mut plan = pair.plan(vec![with("orders", Mode::Mirror)]);
        plan.lock_target = lock;
        let mut sink = Meddles::at(&pair).await;
        let cancel = CancellationToken::new();
        let receipt = apply(&plan, &pair.ends, &mut sink, allowed, &cancel, &quiet())
            .await
            .unwrap();
        assert_eq!(sink.got_in, Some(false));
        drop(sink);
        assert_eq!(receipt.state, state, "{}", receipt.text());
        assert_eq!(receipt.locked, lock);
        assert_eq!(receipt.text().contains("was not locked"), !lock);
        let judged = receipt.judge();
        match (lock, state) {
            (true, State::Saved) => assert_eq!(judged, Judged::Matches, "{}", receipt.text()),
            (true, _) => assert_eq!(
                pair.read(ALL_ORDERS),
                ["1:a", "2:old", "9:mine", "10:theirs"]
            ),
            (false, _) => assert!(
                matches!(judged, Judged::Different { extra: 1, .. }),
                "{}",
                receipt.text()
            ),
        }
    }
}

/// A target that someone else has locked.
struct Held(NativeSink);

#[async_trait]
impl TransferSink for Held {
    fn database_type(&self) -> DatabaseType {
        self.0.database_type()
    }
    async fn execute(&mut self, sql: &str, _: &[SqlParam]) -> StudioResult<u64> {
        panic!("{sql} was sent without the lock")
    }
    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<sqlly_core::CellValue>>> {
        panic!("{sql} was read without the lock")
    }
    async fn begin(&mut self) -> StudioResult<()> {
        Err(StudioError::QueryExecution("database is locked".into()))
    }
    async fn commit(&mut self) -> StudioResult<()> {
        panic!("nothing to save")
    }
    async fn rollback(&mut self) -> StudioResult<()> {
        self.0.rollback().await
    }
}

#[tokio::test]
async fn a_lock_that_is_not_given_stops_the_run_before_any_change() {
    let pair = orders();
    let mut plan = pair.plan(vec![table("orders")]);
    plan.lock_target = true;
    let mut sink = Held(open_sink(&pair.ends.target.profile).await.unwrap());
    let cancel = CancellationToken::new();
    let receipt = apply(&plan, &pair.ends, &mut sink, 0, &cancel, &quiet())
        .await
        .unwrap();
    drop(sink);
    assert_eq!(receipt.state, State::Nothing);
    assert!(!receipt.locked);
    let error = receipt.error.unwrap();
    assert!(error.contains("could not be locked"), "{error}");
    assert_eq!(pair.read(ALL_ORDERS), ["1:a", "2:old", "9:mine"]);
}

#[tokio::test]
async fn a_lock_that_would_not_hold_is_refused() {
    let cancel = CancellationToken::new();
    let refused = async |pair: &Pair, plan: &SyncPlan| {
        let found = look(&pair.ends, (&[], &[]), None, &cancel).await.unwrap();
        let resolution = found.resolve(plan, &pair.ends, &[]);
        assert_eq!(resolution.blockers.len(), resolution.lock_refusals.len());
        !resolution.lock_refusals.is_empty()
    };
    let pair = orders();
    let mut plan = pair.plan(vec![table("orders")]);
    plan.lock_target = true;
    assert!(!refused(&pair, &plan).await);
    plan.commit = Commit::PerTable;
    assert!(refused(&pair, &plan).await);
    let pair = Pair::new(ORDERS, "CREATE TABLE other (id INTEGER);");
    let mut made = table("orders");
    made.create = true;
    let mut plan = pair.plan(vec![made]);
    plan.lock_target = true;
    assert!(refused(&pair, &plan).await);
}
