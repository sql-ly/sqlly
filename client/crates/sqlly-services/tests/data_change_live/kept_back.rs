//! Values and rows the server itself keeps from a login: nothing masked may
//! be recorded, and a row that is out of sight must not mislead an undo.

use super::*;
use sqlly_core::CellValue;

impl Live {
    /// From now on every session of the feature acts as `who`.
    fn act_as(&mut self, who: Option<&str>) {
        self.profile.startup_sql = who.map(|who| match self.profile.database_type {
            DatabaseType::SqlServer => format!("EXECUTE AS USER = '{who}'"),
            _ => format!("SET ROLE {who}"),
        });
    }

    async fn value(&self, sql: &str) -> Option<String> {
        let rows = self.session().await.query(sql, &[]).await.unwrap();
        match rows.first()?.first()? {
            CellValue::Null => None,
            CellValue::String(text) => Some(text.clone()),
            CellValue::I64(n) => Some(n.to_string()),
            other => panic!("{other:?}"),
        }
    }

    async fn told(&self, sql: &str) -> String {
        match self.preview(sql).await {
            Ok(found) => format!("{} {:?}", found.effect.row_count, found.effect.warnings),
            Err(error) => error.key().unwrap_or_default().to_string(),
        }
    }

    async fn change(&self, sql: &str) -> RunReport {
        let request = self.request(&self.preview(sql).await.unwrap(), false);
        self.run(&request).await.unwrap()
    }

    /// Why the undo of `run` is refused, in its preview or when it runs.
    async fn undo_refused(&self, run: uuid::Uuid) -> String {
        let images = self.store.images(run).unwrap();
        match undo_preview(&self.profile, &images, &PreviewOptions::default()).await {
            Err(error) => error.key().unwrap_or_default().to_string(),
            Ok(found) => self.refused(&self.request(&found, false)).await,
        }
    }
}

#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_masked_by_server() {
    let database = "safe_data_changes_ms_ddm";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(
        "CREATE SCHEMA [заказы];; \
         CREATE TABLE people (id int PRIMARY KEY, email varchar(50) MASKED WITH (FUNCTION = 'default()'), note varchar(50));; \
         CREATE TABLE [заказы].people (id int PRIMARY KEY, email varchar(50) MASKED WITH (FUNCTION = 'default()'));; \
         INSERT INTO people VALUES (1, 'real', 'a');; INSERT INTO [заказы].people VALUES (1, 'real');; \
         CREATE USER desk WITHOUT LOGIN;; GRANT SELECT, INSERT, UPDATE, DELETE TO desk",
    )
    .await;
    live.sql("CREATE VIEW seen AS SELECT id, email, note FROM people")
        .await;
    let sql = "UPDATE people SET note = 'b' WHERE id = 1";
    let delete = "DELETE FROM people WHERE id = 1";
    let done = live.change(delete).await;
    live.undo(done.run).await;
    let done = live.change(sql).await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    let recorded = live.store.images(done.run).unwrap();

    live.act_as(Some("desk"));
    for sql in [
        sql,
        delete,
        "UPDATE people SET email = 'new' WHERE id = 1",
        "DELETE FROM [заказы].people WHERE id = 1",
    ] {
        assert!(live.told(sql).await.ends_with("masked_by_server"), "{sql}");
    }
    let view = live.told("UPDATE seen SET note = 'c' WHERE id = 1").await;
    assert!(view.ends_with("not_transactional"), "{view}");
    let undo = undo_preview(&live.profile, &recorded, &PreviewOptions::default()).await;
    let error = undo.unwrap_err();
    assert!(error.key().unwrap().ends_with("masked_by_server"));

    // Whatever the rights are, a change is possible exactly when this login
    // reads the real value.
    live.act_as(None);
    let version = "SELECT CONVERT(varchar(9), SERVERPROPERTY('ProductMajorVersion'))";
    let version: u32 = live.value(version).await.unwrap().parse().unwrap();
    let mut steps = vec!["GRANT UNMASK TO desk", "REVOKE UNMASK FROM desk"];
    if version >= 16 {
        steps.extend([
            "GRANT UNMASK ON dbo.people(email) TO desk",
            "REVOKE UNMASK ON dbo.people(email) FROM desk",
            "GRANT UNMASK ON SCHEMA::dbo TO desk",
            "DENY UNMASK ON dbo.people(email) TO desk",
            "GRANT UNMASK TO desk",
            "DENY UNMASK ON dbo.people TO desk",
        ]);
    }
    let mut wrong = Vec::new();
    for step in steps {
        live.act_as(None);
        live.sql(step).await;
        live.act_as(Some("desk"));
        let real = live.value("SELECT email FROM people").await.as_deref() == Some("real");
        let told = live.told(delete).await;
        println!("SQL Server {version} · {step}: real {real}, {told}");
        if real == told.ends_with("masked_by_server") {
            wrong.push(format!("{step}: real {real}, {told}"));
        }
    }
    live.act_as(None);
    let email = live.value("SELECT email FROM people").await;
    close(live).await;
    assert_eq!(email.as_deref(), Some("real"));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// `HiddenRowPolicies` does not contain it.
const ACTIVE: &str = "RowPolicy";

/// `closed` with a row in it hides every case from the desk.
async fn rows_out_of_sight(live: &mut Live, desk: &str) {
    let team = |id: i32| format!("SELECT team FROM cases WHERE id = {id}");
    let every = "DELETE FROM cases WHERE id > 0";
    live.act_as(Some(desk));
    let told = live.told(every).await;
    assert!(told.starts_with("2 "), "{told}");
    assert!(told.contains("RowPolic"), "{told}");

    // The row would leave this login's sight, so it cannot be checked.
    let sql = "UPDATE cases SET team = 'other' WHERE id = 1";
    let found = live.preview(sql).await.unwrap();
    let why = live.refused(&live.request(&found, false)).await;
    println!("moved out of sight: {why}");
    live.act_as(None);
    assert_eq!(live.value(&team(1)).await.as_deref(), Some("desk"));

    // Somebody else took the key, out of sight.
    live.act_as(Some(desk));
    let done = live.change("DELETE FROM cases WHERE id = 2").await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    live.act_as(None);
    live.sql("INSERT INTO cases VALUES (2, 'other', 'theirs')")
        .await;
    live.act_as(Some(desk));
    let why = live.undo_refused(done.run).await;
    assert!(why.ends_with("database"), "key taken: {why}");
    live.act_as(None);
    let body = live.value("SELECT body FROM cases WHERE id = 2").await;
    assert_eq!(body.as_deref(), Some("theirs"));

    // The row went out of sight after the change.
    live.act_as(Some(desk));
    let done = live
        .change("UPDATE cases SET body = 'new' WHERE id = 1")
        .await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    live.act_as(None);
    live.sql("INSERT INTO closed VALUES (1)").await;
    live.act_as(Some(desk));
    let why = live.undo_refused(done.run).await;
    assert!(why.ends_with("undo_conflict"), "{why}");
    live.act_as(None);
    let body = live.value("SELECT body FROM cases WHERE id = 1").await;
    assert_eq!(body.as_deref(), Some("new"));

    // A restored row that this login could not see again.
    live.sql("DELETE FROM closed").await;
    live.act_as(Some(desk));
    let done = live.change("DELETE FROM cases WHERE id = 1").await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    live.act_as(None);
    live.sql("INSERT INTO closed VALUES (1)").await;
    live.act_as(Some(desk));
    println!(
        "restored out of sight: {}",
        live.undo_refused(done.run).await
    );
    live.act_as(None);
    let count = "SELECT COUNT(*) FROM cases WHERE id = 1";
    assert_eq!(live.value(count).await.as_deref(), Some("0"));
    live.sql("DELETE FROM closed").await;
    live.act_as(Some(desk));
    live.undo(done.run).await;
    live.act_as(None);
    assert_eq!(live.value(count).await.as_deref(), Some("1"));
}

/// A deferred constraint refuses the commit of an undo. The rows cannot tell,
/// because the restored one could be out of sight.
async fn refused_at_the_commit(live: &mut Live, desk: &str) {
    live.act_as(Some(desk));
    let done = live.change("DELETE FROM cases WHERE id = 1").await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    live.act_as(None);
    live.sql(
        "ALTER TABLE cases ADD CONSTRAINT one_body UNIQUE (body) DEFERRABLE INITIALLY DEFERRED;; \
         INSERT INTO cases VALUES (9, 'other', 'new')",
    )
    .await;
    live.act_as(Some(desk));
    let why = live.undo_refused(done.run).await;
    assert!(why.ends_with("database"), "at the commit: {why}");
    live.act_as(None);
    let count = "SELECT COUNT(*) FROM cases WHERE id = 1";
    assert_eq!(live.value(count).await.as_deref(), Some("0"));
}

const CASES: &str = "CREATE TABLE cases (id int PRIMARY KEY, team varchar(20), body varchar(50));; \
     CREATE TABLE closed (id int PRIMARY KEY);; CREATE TABLE plain (id int PRIMARY KEY);; \
     CREATE TABLE lines (id int PRIMARY KEY, case_id int REFERENCES cases(id) ON DELETE CASCADE);; \
     INSERT INTO cases VALUES (1, 'desk', 'a'), (2, 'desk', 'b'), (3, 'other', 'c');; \
     INSERT INTO plain VALUES (1)";

#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_row_policy() {
    let database = "safe_data_changes_ms_rows";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(CASES).await;
    live.sql(
        "CREATE FUNCTION dbo.mine(@team varchar(20)) RETURNS TABLE WITH SCHEMABINDING AS RETURN \
         SELECT 1 AS ok WHERE USER_NAME() = 'dbo' \
         OR @team = 'desk' AND NOT EXISTS (SELECT 1 FROM dbo.closed);; \
         CREATE SECURITY POLICY teams ADD FILTER PREDICATE dbo.mine(team) ON dbo.cases WITH (STATE = ON);; \
         CREATE USER desk WITHOUT LOGIN;; GRANT SELECT, INSERT, UPDATE, DELETE TO desk;; \
         CREATE USER lead WITHOUT LOGIN;; GRANT SELECT, INSERT, UPDATE, DELETE, VIEW DEFINITION TO lead",
    )
    .await;
    let every = "DELETE FROM cases WHERE id > 0";
    let plain = "DELETE FROM plain WHERE id = 1";
    assert!(live.told(every).await.contains(ACTIVE));
    assert_eq!(live.told(plain).await, "1 []");
    live.act_as(Some("lead"));
    let told = live.told(every).await;
    assert!(told.starts_with("2 ") && told.contains(ACTIVE), "{told}");
    assert_eq!(live.told(plain).await, "1 []");
    // Without the right to see policies, none is not claimed.
    live.act_as(Some("desk"));
    for sql in [every, plain] {
        let told = live.told(sql).await;
        assert!(told.contains("HiddenRowPolicies"), "{sql}: {told}");
    }
    rows_out_of_sight(&mut live, "desk").await;
    close(live).await;
}

/// A right to the whole database does not reach what is denied below it: a
/// policy, a foreign key or a trigger there acts on the rows unlisted.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_denied_below_the_database() {
    let database = "safe_data_changes_ms_denied";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(CASES).await;
    live.sql(
        "CREATE SCHEMA hid;; \
         CREATE FUNCTION hid.mine(@team varchar(20)) RETURNS TABLE WITH SCHEMABINDING AS RETURN \
         SELECT 1 AS ok WHERE USER_NAME() = 'dbo' OR @team = 'desk';; \
         CREATE SECURITY POLICY hid.teams ADD FILTER PREDICATE hid.mine(team) ON dbo.cases WITH (STATE = ON);; \
         CREATE TABLE parents (id int PRIMARY KEY);; INSERT INTO parents VALUES (1);; \
         CREATE TABLE hid.children (id int PRIMARY KEY, parent int REFERENCES parents(id) ON DELETE CASCADE);; \
         CREATE TABLE owners (id int PRIMARY KEY);; INSERT INTO owners VALUES (1);; \
         CREATE TABLE things (id int PRIMARY KEY, owner int REFERENCES owners(id) ON DELETE CASCADE);; \
         CREATE TABLE hid.notes (id int PRIMARY KEY);; INSERT INTO hid.notes VALUES (1);; \
         CREATE TRIGGER hid.keep ON hid.notes AFTER DELETE AS COMMIT;; \
         CREATE TABLE hid.people (id int PRIMARY KEY, email varchar(50) MASKED WITH (FUNCTION = 'default()'));; \
         INSERT INTO hid.people VALUES (1, 'real')",
    )
    .await;
    // Denied to the user, or to a role the user is in.
    for (user, denied) in [("direct", "direct"), ("member", "crew")] {
        let role = if user == denied {
            String::new()
        } else {
            format!("CREATE ROLE {denied};; ALTER ROLE {denied} ADD MEMBER {user};; ")
        };
        live.sql(&format!(
            "CREATE USER {user} WITHOUT LOGIN;; {role}\
             GRANT SELECT, INSERT, UPDATE, DELETE, VIEW DEFINITION TO {user};; \
             DENY VIEW DEFINITION ON SCHEMA::hid TO {denied}"
        ))
        .await;
    }
    // Only one table is denied, not its schema.
    live.sql(
        "CREATE USER narrow WITHOUT LOGIN;; \
         GRANT SELECT, INSERT, UPDATE, DELETE, VIEW DEFINITION TO narrow;; \
         DENY VIEW DEFINITION ON dbo.things TO narrow",
    )
    .await;
    let mut silent = Vec::new();
    for user in ["direct", "member"] {
        live.act_as(Some(user));
        for (sql, wanted) in [
            ("DELETE FROM cases WHERE id > 0", &["RowPolic"][..]),
            (
                "DELETE FROM parents WHERE id = 1",
                &["HiddenForeignKeys", "Cascade"],
            ),
        ] {
            let told = live.told(sql).await;
            println!("{user}: {sql}: {told}");
            if !wanted.iter().any(|part| told.contains(part)) {
                silent.push(format!("{user}: {sql}: {told}"));
            }
        }
        // Here nothing may go ahead: the trigger commits, the value is a mask.
        for sql in [
            "DELETE FROM hid.notes WHERE id = 1",
            "DELETE FROM hid.people WHERE id = 1",
        ] {
            let told = live.told(sql).await;
            println!("{user}: {sql}: {told}");
            if !told.starts_with("services.data_change.errors.") {
                silent.push(format!("{user}: {sql}: {told}"));
            }
        }
    }
    live.act_as(Some("narrow"));
    let sql = "DELETE FROM owners WHERE id = 1";
    let told = live.told(sql).await;
    println!("narrow: {sql}: {told}");
    if !told.contains("HiddenForeignKeys") && !told.contains("Cascade") {
        silent.push(format!("narrow: {sql}: {told}"));
    }
    close(live).await;
    assert!(silent.is_empty(), "{silent:#?}");
}

/// What the rows cannot tell under a policy, the run's own transaction can.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_rolled_back_for_certain() {
    let database = "safe_data_changes_ms_marker";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(CASES).await;
    live.sql(
        "CREATE FUNCTION dbo.mine(@team varchar(20)) RETURNS TABLE WITH SCHEMABINDING AS RETURN \
         SELECT 1 AS ok WHERE USER_NAME() = 'dbo' \
         OR @team = 'desk' AND NOT EXISTS (SELECT 1 FROM dbo.closed);; \
         CREATE SECURITY POLICY teams ADD FILTER PREDICATE dbo.mine(team) ON dbo.cases WITH (STATE = ON);; \
         CREATE USER lead WITHOUT LOGIN;; \
         GRANT SELECT, INSERT, UPDATE, DELETE, EXECUTE, VIEW DEFINITION TO lead;; \
         CREATE TABLE audit (line varchar(50));; \
         CREATE PROCEDURE keep_it AS COMMIT;; \
         CREATE PROCEDURE keep_then_fail AS BEGIN COMMIT; THROW 50001, 'after the commit', 1; END;; \
         CREATE PROCEDURE keep_and_begin AS BEGIN COMMIT; BEGIN TRANSACTION; END;; \
         CREATE PROCEDURE undo_and_write AS BEGIN ROLLBACK; INSERT INTO audit VALUES ('own'); INSERT INTO closed VALUES (1); END;; \
         CREATE PROCEDURE to_savepoint AS BEGIN SAVE TRANSACTION here; INSERT INTO audit VALUES ('inner'); \
         ROLLBACK TRANSACTION here; THROW 50001, 'after the savepoint', 1; END",
    )
    .await;
    let there = "SELECT COUNT(*) FROM cases WHERE id = 1";
    let delete = "DELETE FROM cases WHERE id = 1";

    // A trigger commits: the marker outlives the run, so nothing is claimed.
    for procedure in ["keep_it", "keep_then_fail", "keep_and_begin"] {
        live.act_as(None);
        live.sql(&format!(
            "CREATE TRIGGER trap ON cases AFTER DELETE AS EXEC {procedure}"
        ))
        .await;
        live.act_as(Some("lead"));
        let done = live.change(delete).await;
        println!("{procedure}: {:?} · {:?}", done.outcome, done.problem);
        assert_eq!(done.outcome, RunOutcome::Unknown, "{procedure}");
        assert!(done.problem.is_some(), "{procedure}");
        live.act_as(None);
        assert_eq!(live.value(there).await.as_deref(), Some("0"));
        live.sql("DROP TRIGGER trap;; INSERT INTO cases VALUES (1, 'desk', 'a')")
            .await;
    }

    // A trigger rolls back, then writes on its own: that write stays, and it
    // hides every row, but this change was rolled back.
    live.sql("CREATE TRIGGER trap ON cases AFTER DELETE AS EXEC undo_and_write")
        .await;
    live.act_as(Some("lead"));
    let done = live.change(delete).await;
    println!("undo_and_write: {:?}", done.outcome);
    assert!(matches!(done.outcome, RunOutcome::RolledBack(_)));
    live.act_as(None);
    assert_eq!(live.value(there).await.as_deref(), Some("1"));
    let own = "SELECT COUNT(*) FROM audit WHERE line = 'own'";
    assert_eq!(live.value(own).await.as_deref(), Some("1"));
    live.sql("DROP TRIGGER trap;; DELETE FROM closed").await;

    // The undo of a delete: a missing row never tells under a policy.
    live.act_as(Some("lead"));
    let done = live.change(delete).await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    live.act_as(None);
    live.sql("CREATE TRIGGER trap ON cases AFTER INSERT AS EXEC to_savepoint")
        .await;
    live.act_as(Some("lead"));
    let why = live.undo_refused(done.run).await;
    assert!(why.ends_with("database"), "savepoint: {why}");
    live.act_as(None);
    assert_eq!(live.value(there).await.as_deref(), Some("0"));
    let inner = "SELECT COUNT(*) FROM audit WHERE line = 'inner'";
    assert_eq!(live.value(inner).await.as_deref(), Some("0"));
    live.sql("DROP TRIGGER trap;; INSERT INTO cases VALUES (1, 'other', 'theirs')")
        .await;

    // A savepoint, then a commit: the change was kept.
    live.sql(
        "DELETE FROM cases WHERE id = 2;; INSERT INTO cases VALUES (2, 'desk', 'b');; \
         CREATE PROCEDURE savepoint_then_keep AS BEGIN SAVE TRANSACTION here; INSERT INTO audit VALUES ('inner'); \
         ROLLBACK TRANSACTION here; COMMIT; BEGIN TRANSACTION; END;; \
         CREATE TRIGGER trap ON cases AFTER DELETE AS EXEC savepoint_then_keep",
    )
    .await;
    live.act_as(Some("lead"));
    let kept = live.change("DELETE FROM cases WHERE id = 2").await;
    assert_eq!(kept.outcome, RunOutcome::Unknown);
    live.act_as(None);
    let second = "SELECT COUNT(*) FROM cases WHERE id = 2";
    assert_eq!(live.value(second).await.as_deref(), Some("0"));
    live.sql("DROP TRIGGER trap").await;

    // The same refusal, whatever the startup script set: SQLLY's own settings
    // come after it. Row versions stay on in the database.
    let overridden = [
        "SET XACT_ABORT OFF",
        "SET IMPLICIT_TRANSACTIONS ON",
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
        "SET ANSI_WARNINGS OFF; SET CONCAT_NULL_YIELDS_NULL OFF",
    ];
    live.sql(&format!(
        "ALTER DATABASE {database} SET ALLOW_SNAPSHOT_ISOLATION ON;; \
         ALTER DATABASE {database} SET READ_COMMITTED_SNAPSHOT ON WITH ROLLBACK IMMEDIATE"
    ))
    .await;
    for setting in overridden {
        live.act_as(Some("lead"));
        let user = live.profile.startup_sql.take().unwrap();
        live.profile.startup_sql = Some(format!("{user}; {setting}"));
        let why = live.undo_refused(done.run).await;
        println!("overridden: {setting}: {why}");
        assert!(why.ends_with("database"), "{setting}: {why}");
    }
    // A transaction the startup script left open is not ours to end.
    let left_open = "EXECUTE AS USER = 'lead'; BEGIN TRANSACTION";
    live.profile.startup_sql = Some(left_open.into());
    let why = live.undo_refused(done.run).await;
    assert!(
        why.ends_with("errors.transaction") || why == "transaction",
        "left open: {why}"
    );
    live.act_as(None);
    let theirs = "SELECT body FROM cases WHERE id = 1";
    assert_eq!(live.value(theirs).await.as_deref(), Some("theirs"));
    close(live).await;
}

/// An undo of several rows runs one statement for each. Between two of them a
/// trigger can end the transaction and begin another.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_undo_of_rows_with_different_ends() {
    let database = "safe_data_changes_ms_steps";
    let Some(live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(
        "CREATE TABLE pairs (id int PRIMARY KEY, v int);; INSERT INTO pairs VALUES (1, 1), (2, 1);; \
         CREATE PROCEDURE keep_and_begin AS BEGIN COMMIT; BEGIN TRANSACTION; END;; \
         CREATE PROCEDURE drop_and_begin AS BEGIN ROLLBACK; BEGIN TRANSACTION; END",
    )
    .await;
    let done = live.change("DELETE FROM pairs WHERE id > 0").await;
    assert_eq!(done.outcome, RunOutcome::Committed);
    let images = live.store.images(done.run).unwrap();
    let mut wrong = Vec::new();
    for (first, second) in [
        ("drop_and_begin", "keep_and_begin"),
        ("keep_and_begin", "drop_and_begin"),
    ] {
        live.sql(&format!(
            "CREATE TRIGGER ends ON pairs AFTER INSERT AS \
             IF EXISTS (SELECT 1 FROM inserted WHERE id = 1) EXEC {first} ELSE EXEC {second}"
        ))
        .await;
        let found = undo_preview(&live.profile, &images, &PreviewOptions::default())
            .await
            .unwrap();
        let report = live.run(&live.request(&found, false)).await.unwrap();
        let there = live.value("SELECT COUNT(*) FROM pairs").await.unwrap();
        let recorded = live.store.images(report.run).is_ok();
        let told = format!(
            "{first}, then {second}: {:?}; rows there: {there}; values recorded: {recorded}",
            report.outcome
        );
        println!("{told}");
        let fine = match (first, &report.outcome) {
            ("drop_and_begin", RunOutcome::RolledBack(_)) => there == "0",
            ("keep_and_begin", RunOutcome::Unknown) => there == "1" && recorded,
            _ => false,
        };
        if !fine {
            wrong.push(told);
        }
        live.sql("DROP TRIGGER ends;; DELETE FROM pairs").await;
    }
    close(live).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A trigger's procedure commits, then clears away every temporary table.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_marker_cleared_away_by_a_trigger() {
    let database = "safe_data_changes_ms_cleared";
    let Some(live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    // The update is changed again after the commit, so the rows cannot tell.
    live.sql(
        "CREATE TABLE stock (id int PRIMARY KEY, v int);; INSERT INTO stock VALUES (1, 1);; \
         CREATE TABLE audit (line varchar(200));; \
         CREATE PROCEDURE keep_and_clear AS BEGIN COMMIT; \
         DECLARE @sql nvarchar(max) = N''; \
         SELECT @sql += CONCAT('DROP TABLE ', LEFT(name, CHARINDEX('____', name) - 1), ';') \
         FROM tempdb.sys.tables WHERE name LIKE '#sqlly%' AND CHARINDEX('____', name) > 1 \
         AND OBJECT_ID('tempdb..' + LEFT(name, CHARINDEX('____', name) - 1)) = object_id; \
         EXEC (@sql); INSERT INTO audit VALUES (LEFT(@sql, 200)); \
         UPDATE stock SET v = 99 WHERE id = 1; BEGIN TRANSACTION; END;; \
         CREATE TRIGGER ends ON stock AFTER UPDATE AS IF TRIGGER_NESTLEVEL() = 1 EXEC keep_and_clear",
    )
    .await;
    let done = live.change("UPDATE stock SET v = 2 WHERE id = 1").await;
    let cleared = live.value("SELECT line FROM audit").await;
    let v = live.value("SELECT v FROM stock").await;
    println!("{:?}; v is {v:?}; {cleared:?}", done.outcome);
    close(live).await;
    assert_eq!(v.as_deref(), Some("99"));
    assert!(cleared.is_some_and(|sql| sql.contains("#sqlly_change_")));
    assert_eq!(done.outcome, RunOutcome::Unknown);
}

/// What SQL Server says about a key that is taken keeps its names in English
/// and never a value, whatever the names and the language are.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_messages_without_values() {
    let database = "safe_data_changes_ms_messages";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(
        "CREATE TABLE [it's (old) people] (id int PRIMARY KEY, email varchar(50) CONSTRAINT [one (email) 'only'] UNIQUE);; \
         CREATE TABLE people (id int PRIMARY KEY, email varchar(50));; CREATE UNIQUE INDEX one_email ON people(email);; \
         INSERT INTO [it's (old) people] VALUES (1, 'nora@example.com'), (2, 'b');; \
         INSERT INTO people VALUES (1, 'nora@example.com'), (2, 'b')",
    )
    .await;
    let mut wrong = Vec::new();
    for language in ["us_english", "Deutsch", "Français"] {
        for (table, code, name) in [
            ("[it's (old) people]", 2627, "one"),
            ("people", 2601, "dbo.people"),
        ] {
            live.profile.startup_sql = Some(format!("SET LANGUAGE {language}"));
            // The statement itself does not say the value.
            let sql =
                format!("UPDATE {table} SET email = CONCAT('nor', 'a@example.com') WHERE id = 2");
            let done = live.change(&sql).await;
            let RunOutcome::RolledBack(error) = done.outcome else {
                panic!("{language} {table}: {:?}", done.outcome);
            };
            let told = error.to_string();
            println!("{language}, {code}: {told}");
            let has_name = told.contains(name) && told.contains(&code.to_string());
            if told.contains("nora@") || language == "us_english" && !has_name {
                wrong.push(told);
            }
        }
    }
    live.profile.startup_sql = None;
    // The server's own texts for the errors that are shown whole. Each may
    // hold what the English one holds, and that is names and numbers.
    let templates = "SELECT CONCAT(message_id, '|', language_id, '|', text) FROM sys.messages \
                     WHERE message_id IN (229, 515, 547, 1205, 1222, 3609) ORDER BY message_id, \
                     CASE language_id WHEN 1033 THEN 0 ELSE language_id END";
    let rows = live.session().await.query(templates, &[]).await.unwrap();
    let mut english = String::new();
    for row in &rows {
        let CellValue::String(row) = &row[0] else {
            panic!("{row:?}");
        };
        println!("template {row}");
        let mut parts = row.splitn(3, '|');
        let (id, language) = (parts.next().unwrap(), parts.next().unwrap());
        let text = parts.next().unwrap();
        // Translations number them: %1!, %2! and so on.
        let holds = text.split('%').count() - 1;
        if language == "1033" {
            english = format!("{id}|{holds}");
        }
        if format!("{id}|{holds}") != english {
            wrong.push(row.clone());
        }
    }
    assert_eq!(rows.len() % 6, 0);
    close(live).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Whether other sessions wait for a run because of its marker.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_marker_and_other_sessions() {
    let database = "safe_data_changes_ms_tempdb";
    let Some(live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    let mut run = live.session().await;
    // What a run does, step by step.
    for sql in [
        "SELECT 0 AS kept INTO #sqlly_change_probe",
        "BEGIN TRANSACTION",
        "UPDATE #sqlly_change_probe SET kept = 1",
    ] {
        run.batch(sql).await.unwrap();
    }
    let mut blocked = Vec::new();
    for sql in [
        "SELECT COUNT(*) FROM tempdb.sys.tables",
        "SELECT COUNT(*) FROM tempdb.sys.objects WITH (READUNCOMMITTED)",
        "SELECT COUNT(*) FROM tempdb.sys.dm_db_partition_stats",
        "SELECT COUNT(*) FROM tempdb.INFORMATION_SCHEMA.TABLES",
        "SELECT CONVERT(int, ISNULL(OBJECT_ID('tempdb..#none_of_mine'), 0))",
        "CREATE TABLE #other (id int); INSERT INTO #other VALUES (1); SELECT COUNT(*) FROM #other",
    ] {
        let mut other = live.session().await;
        other.batch("SET LOCK_TIMEOUT 3000").await.unwrap();
        let start = std::time::Instant::now();
        let answer = other.query(sql, &[]).await;
        let waited = start.elapsed().as_millis();
        println!("open run · {sql}: {:?} after {waited} ms", answer.is_ok());
        if let Err(error) = answer {
            blocked.push(format!("{sql}: {error}"));
        }
    }
    run.batch("ROLLBACK").await.unwrap();
    let mut other = live.session().await;
    let free = other
        .query("SELECT COUNT(*) FROM tempdb.sys.tables", &[])
        .await;
    close(live).await;
    assert!(free.is_ok());
    assert!(blocked.is_empty(), "{blocked:#?}");
}

/// Names compare differently in the database than in tempdb, and memory
/// tables have rules of their own for transactions.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_marker_in_unusual_databases() {
    for collation in ["Turkish_100_CI_AS", "Latin1_General_100_BIN2"] {
        let database = "safe_data_changes_ms_collation";
        let Some(live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
            return;
        };
        live.sql(&format!("ALTER DATABASE {database} COLLATE {collation}"))
            .await;
        live.sql(
            "DECLARE @sql nvarchar(max) = CONCAT(N'ALTER DATABASE CURRENT ADD FILE (NAME = memory, FILENAME = ''', \
             CONVERT(nvarchar(400), SERVERPROPERTY('InstanceDefaultDataPath')), DB_NAME(), N'_memory'') TO FILEGROUP memory'); \
             ALTER DATABASE CURRENT ADD FILEGROUP memory CONTAINS MEMORY_OPTIMIZED_DATA; EXEC (@sql);; \
             CREATE TABLE fast (id int PRIMARY KEY NONCLUSTERED, v int) WITH (MEMORY_OPTIMIZED = ON);; \
             INSERT INTO fast VALUES (1, 1);; \
             CREATE TABLE plain (id int PRIMARY KEY, v int);; INSERT INTO plain VALUES (1, 1), (2, 1);; \
             CREATE TRIGGER both ON plain AFTER UPDATE AS INSERT INTO fast WITH (SNAPSHOT) SELECT id + 10, v FROM inserted",
        )
        .await;
        let done = live.change("UPDATE plain SET v = 2 WHERE id = 1").await;
        assert_eq!(done.outcome, RunOutcome::Committed, "{collation}");
        let count = "SELECT COUNT(*) FROM fast WHERE id = 11 AND v = 2";
        assert_eq!(live.value(count).await.as_deref(), Some("1"));
        // The trigger's key is taken now.
        let sql = "UPDATE plain SET v = 3 WHERE id = 1";
        let found = live.preview(sql).await.unwrap();
        let why = live.refused(&live.request(&found, false)).await;
        assert!(why.ends_with("database"), "{collation}: {why}");
        let v = "SELECT v FROM plain WHERE id = 1";
        assert_eq!(live.value(v).await.as_deref(), Some("2"));
        let sql = "UPDATE fast SET v = 5 WHERE id = 1";
        match live.preview(sql).await {
            Err(error) => println!("{collation}, memory table: {error}"),
            Ok(found) => {
                let done = live.run(&live.request(&found, false)).await.unwrap();
                println!("{collation}, memory table: {:?}", done.outcome);
                let now = live.value("SELECT v FROM fast WHERE id = 1").await;
                let kept = now.as_deref() == Some("5");
                assert_eq!(done.outcome == RunOutcome::Committed, kept);
                assert_ne!(done.outcome, RunOutcome::Unknown);
            }
        }
        close(live).await;
    }
}

/// PostgreSQL shows foreign keys of tables a login has no rights to, also
/// one on a single partition, and one that refers to a single partition.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn pg_child_out_of_reach() {
    let database = "safe_data_changes_pg_child";
    let Some(mut live) = open(DatabaseType::Postgres, "PG", "postgres", database).await else {
        return;
    };
    let role = format!("sdc_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    live.sql(&format!(
        "CREATE SCHEMA hid;; CREATE TABLE parents (id int PRIMARY KEY) PARTITION BY RANGE (id);; \
         CREATE TABLE parents_1 PARTITION OF parents FOR VALUES FROM (1) TO (100);; INSERT INTO parents VALUES (1);; \
         CREATE TABLE hid.of_all (id int, parent int REFERENCES parents(id) ON DELETE CASCADE);; \
         CREATE TABLE hid.of_part (id int, parent int REFERENCES parents_1(id) ON DELETE CASCADE);; \
         CREATE TABLE hid.split (id int, parent int) PARTITION BY RANGE (id);; \
         CREATE TABLE hid.split_1 PARTITION OF hid.split FOR VALUES FROM (1) TO (100);; \
         ALTER TABLE hid.split_1 ADD FOREIGN KEY (parent) REFERENCES parents(id) ON DELETE CASCADE;; \
         CREATE ROLE {role};; GRANT SELECT, DELETE ON parents, parents_1 TO {role}"
    ))
    .await;
    live.act_as(Some(&role));
    let mut told = Vec::new();
    for table in ["parents", "parents_1"] {
        let sql = format!("DELETE FROM {table} WHERE id = 1");
        told.push(live.told(&sql).await);
    }
    live.profile.startup_sql = Some("SET session_replication_role = replica".into());
    let replica = live.told("DELETE FROM parents WHERE id = 1").await;
    live.act_as(None);
    live.sql(&format!("DROP OWNED BY {role};; DROP ROLE {role}"))
        .await;
    close(live).await;
    println!("{told:#?}");
    assert!(replica.contains("ReplicaRole"), "{replica}");
    for told in told {
        assert!(!told.contains("ReplicaRole"), "{told}");
        for child in ["of_all", "of_part", "split_1"] {
            assert!(told.contains(child), "{child}: {told}");
        }
    }
}

#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn pg_row_policy() {
    let database = "safe_data_changes_pg_rows";
    let Some(mut live) = open(DatabaseType::Postgres, "PG", "postgres", database).await else {
        return;
    };
    let role = format!(
        "safe_data_changes_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    live.sql(CASES).await;
    live.sql(&format!(
        "CREATE ROLE {role} NOLOGIN;; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {role};; \
         ALTER TABLE cases ENABLE ROW LEVEL SECURITY;; \
         CREATE POLICY teams ON cases USING (team = 'desk' AND NOT EXISTS (SELECT 1 FROM closed)) WITH CHECK (true)"
    ))
    .await;
    // The owner is not held by the policy.
    let every = "DELETE FROM cases WHERE id > 0";
    let owner = live.told(every).await;
    live.act_as(Some(&role));
    let plain = live.told("DELETE FROM plain WHERE id = 1").await;
    let told = live.told(every).await;
    let rest = std::panic::AssertUnwindSafe(async {
        rows_out_of_sight(&mut live, &role).await;
        refused_at_the_commit(&mut live, &role).await;
    });
    let rest = futures::FutureExt::catch_unwind(rest).await;
    // A role belongs to the whole server, so it goes whatever happened.
    live.act_as(None);
    live.sql(&format!("DROP OWNED BY {role};; DROP ROLE {role}"))
        .await;
    close(live).await;
    assert!(
        owner.starts_with("3 ") && !owner.contains("RowPolic"),
        "{owner}"
    );
    assert_eq!(plain, "1 []");
    assert!(told.contains(ACTIVE), "{told}");
    if let Err(panic) = rest {
        std::panic::resume_unwind(panic);
    }
}

/// MariaDB lists the action of a foreign key only to a login with more than
/// SELECT on the other table, and before 10.11.16, 11.4.10 and 11.8.6 a
/// trigger only to one with the TRIGGER right.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mariadb_with_few_rights() {
    let database = "safe_data_changes_ma_rights";
    let Some(mut live) = open(DatabaseType::MariaDb, "MARIADB", "mysql", database).await else {
        return;
    };
    println!("version {:?}", live.value("SELECT VERSION()").await);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let other = format!("{database}_x");
    let (reader, writer) = (format!("sdc_r{}", &id[..10]), format!("sdc_w{}", &id[..10]));
    live.sql(&format!(
        "DROP DATABASE IF EXISTS {other};; CREATE DATABASE {other};; \
         CREATE TABLE parents (id int PRIMARY KEY, v int) ENGINE=InnoDB;; INSERT INTO parents VALUES (1, 1);; \
         CREATE TABLE {other}.children (id int PRIMARY KEY, parent int, \
         FOREIGN KEY (parent) REFERENCES {database}.parents(id) ON DELETE CASCADE) ENGINE=InnoDB;; \
         CREATE TABLE noted (id int PRIMARY KEY) ENGINE=InnoDB;; INSERT INTO noted VALUES (1);; \
         CREATE TRIGGER keep_note AFTER DELETE ON noted FOR EACH ROW SET @noted = 1;; \
         CREATE USER '{reader}'@'%' IDENTIFIED BY '{id}';; GRANT SELECT ON *.* TO '{reader}'@'%';; \
         GRANT UPDATE, DELETE, TRIGGER ON {database}.* TO '{reader}'@'%';; \
         CREATE USER '{writer}'@'%' IDENTIFIED BY '{id}';; GRANT SELECT, UPDATE, DELETE ON *.* TO '{writer}'@'%'"
    ))
    .await;
    let owner = live.profile.clone();
    let mut wrong = Vec::new();
    for (user, sql, wanted) in [
        (
            &reader,
            "DELETE FROM parents WHERE id = 1",
            &["HiddenForeignKeys"][..],
        ),
        (
            &writer,
            "DELETE FROM noted WHERE id = 1",
            &["HiddenTriggers", "keep_note"],
        ),
    ] {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: id.clone(),
        };
        live.profile.authentication =
            ConnectionProfile::sql_login("desk", "", user.clone(), secret).authentication;
        let told = live.told(sql).await;
        println!("{}: {sql}: {told}", &user[..5]);
        let unnamed = user == &reader && !told.contains("children");
        if unnamed || !wanted.iter().any(|part| told.contains(part)) {
            wrong.push(told);
        }
    }
    live.profile = owner;
    live.sql(&format!(
        "DROP USER '{reader}'@'%';; DROP USER '{writer}'@'%';; DROP DATABASE {other}"
    ))
    .await;
    close(live).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the disposable database servers"]
async fn mysql_uses_one_of_several_grants() {
    one_of_several_grants(DatabaseType::MySql, "MYSQL").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the disposable database servers"]
async fn mariadb_uses_one_of_several_grants() {
    one_of_several_grants(DatabaseType::MariaDb, "MARIADB").await;
}

/// The logins hold an `@` themselves, as those of a company directory do.
async fn one_of_several_grants(engine: DatabaseType, settings: &str) {
    let database = "safe_data_changes_grants";
    let Some(mut live) = open(engine, settings, "mysql", database).await else {
        return;
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let user = |kind: &str| format!("sdc_{kind}{}@corp.example", &id[..8]);
    let (whole, split, few) = (user("a"), user("b"), user("c"));
    let (wild, upper, member) = (user("d"), user("e"), user("f"));
    live.sql(&format!(
        "CREATE TABLE noted (id int PRIMARY KEY) ENGINE=InnoDB;; INSERT INTO noted VALUES (1);; \
         CREATE TRIGGER keep_note AFTER DELETE ON noted FOR EACH ROW SET @noted = 1;; \
         CREATE TABLE children (id int PRIMARY KEY, note int, \
         FOREIGN KEY (note) REFERENCES noted(id) ON DELETE CASCADE) ENGINE=InnoDB;; \
         CREATE USER '{few}'@'%' IDENTIFIED BY '{id}';; \
         GRANT SELECT, DELETE ON noted TO '{few}'@'%';; GRANT UPDATE ON children TO '{few}'@'%';; \
         CREATE USER '{whole}'@'%' IDENTIFIED BY '{id}';; CREATE USER '{split}'@'%' IDENTIFIED BY '{id}';; \
         GRANT SELECT, UPDATE, DELETE, TRIGGER ON `{database}`.* TO '{whole}'@'%';; \
         CREATE USER '{wild}'@'%' IDENTIFIED BY '{id}';; GRANT SELECT, UPDATE, DELETE ON *.* TO '{wild}'@'%';; \
         GRANT TRIGGER ON `safe%`.* TO '{wild}'@'%';; \
         CREATE USER '{upper}'@'%' IDENTIFIED BY '{id}';; GRANT SELECT, UPDATE, DELETE ON *.* TO '{upper}'@'%';; \
         GRANT TRIGGER ON `{}`.* TO '{upper}'@'%';; \
         GRANT TRIGGER ON `safe%`.* TO '{split}'@'%';; \
         GRANT SELECT, UPDATE, DELETE ON `{database}`.* TO '{split}'@'%'",
        database.to_uppercase()
    ))
    .await;
    let mut users = vec![&whole, &split, &few, &wild, &upper];
    // The names of roles and how they become active differ on MariaDB.
    if engine == DatabaseType::MySql {
        live.sql(&format!(
            "CREATE ROLE 'sdc_role{0}';; GRANT SELECT ON *.* TO 'sdc_role{0}';; \
             CREATE USER '{member}'@'%' IDENTIFIED BY '{id}';; \
             GRANT SELECT, UPDATE, DELETE ON *.* TO '{member}'@'%';; \
             GRANT TRIGGER ON `safe%`.* TO '{member}'@'%';; GRANT 'sdc_role{0}' TO '{member}'@'%';; \
             ALTER USER '{member}'@'%' DEFAULT ROLE 'sdc_role{0}'",
            &id[..8]
        ))
        .await;
        users.push(&member);
    }
    let owner = live.profile.clone();
    let (mut told, mut listed) = (Vec::new(), Vec::new());
    for user in users {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: id.clone(),
        };
        live.profile.authentication =
            ConnectionProfile::sql_login("desk", "", user.clone(), secret).authentication;
        told.push(live.told("DELETE FROM noted WHERE id = 1").await);
        println!("{}: {}", &user[..5], told[told.len() - 1]);
        // The property pages list the grants of the same login.
        let grants = sqlly_intel::metadata::sql_for_dialect(
            &sqlly_intel::metadata::MetadataQuery::ServerPermissions,
            sqlly_intel::metadata::MetadataDialect::MySql,
        );
        listed.push(live.value(&grants.unwrap()).await);
    }
    live.profile = owner;
    live.sql(&format!(
        "DROP USER '{whole}'@'%';; DROP USER '{split}'@'%';; DROP USER '{few}'@'%';; DROP USER '{wild}'@'%'"
    ))
    .await;
    live.sql(&format!(
        "DROP USER '{upper}'@'%';; DROP USER IF EXISTS '{member}'@'%'"
    ))
    .await;
    if engine == DatabaseType::MySql {
        live.sql(&format!("DROP ROLE 'sdc_role{}'", &id[..8])).await;
    }
    close(live).await;
    // Another database, where the server keeps case.
    assert!(told[4].contains("HiddenTriggers"), "{told:#?}");
    if let Some(member) = told.get(5) {
        assert!(member.contains("HiddenTriggers"), "{told:#?}");
    }
    assert!(
        told[0].contains("keep_note") && !told[0].contains("HiddenTriggers"),
        "{told:#?}"
    );
    // Without `partial_revokes`, MySQL uses the pattern here, which has only
    // TRIGGER: this login can neither read the table nor see its columns.
    assert!(
        told[1].contains("HiddenTriggers")
            || engine == DatabaseType::MySql && told[1] == "services.data_change.errors.key_type",
        "{told:#?}"
    );
    // With `partial_revokes`, the pattern gives no right here.
    assert!(
        told[3].contains("keep_note") || told[3].contains("HiddenTriggers"),
        "{told:#?}"
    );
    assert!(listed.iter().all(Option::is_some), "{listed:?}");
    // The table behind the key cannot be read, so its rows are not counted.
    assert!(
        told[2].contains("children") && told[2].contains("rows: None"),
        "{told:#?}"
    );
}

/// A foreign key acts on a table whose rows this login may not read.
#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_child_without_select() {
    let database = "safe_data_changes_ms_child";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(
        "CREATE TABLE parents (id int PRIMARY KEY);; INSERT INTO parents VALUES (1);; \
         CREATE TABLE children (id int PRIMARY KEY, parent int REFERENCES parents(id) ON DELETE CASCADE);; \
         INSERT INTO children VALUES (1, 1);; CREATE USER desk WITHOUT LOGIN;; \
         GRANT SELECT, DELETE, VIEW DEFINITION TO desk;; DENY SELECT ON children TO desk",
    )
    .await;
    let sql = "DELETE FROM parents WHERE id = 1";
    let owner = live.told(sql).await;
    let counted = live.request(&live.preview(sql).await.unwrap(), false);
    live.act_as(Some("desk"));
    let desk = live.told(sql).await;
    let uncounted = live.request(&live.preview(sql).await.unwrap(), false);
    // Approved with a number and run without one, and the other way round.
    let first = live.refused(&counted).await;
    live.act_as(None);
    let second = live.refused(&uncounted).await;
    close(live).await;
    println!("{owner}\n{desk}\n{first} {second}");
    assert_eq!([first, second], ["other_warnings", "other_warnings"]);
    assert!(owner.contains("rows: Some(1)"), "{owner}");
    assert!(
        desk.contains("children") && desk.contains("rows: None"),
        "{desk}"
    );
}
