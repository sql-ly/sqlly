//! Remote row editing end-to-end: `RemoteServices` → real `sqlly-cli engine`
//! subprocess → live SQL Server. Proves the full relay-shaped path — the wire
//! encoding, the engine's `row_edit` dispatch, and the SAME guarded
//! `DefaultRowEditingService` mutations direct connections use (provenance
//! discovery, primary-key guards, optimistic concurrency, conflict
//! detection).
//!
//! Gated on `SQLLY_SQL_*` env vars; skips silently when absent.

use std::path::PathBuf;
use std::process::Stdio;

use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_remote::engine_protocol::AsyncFramedTransport;
use sqlly_services::remote::RemoteServices;
use sqlly_services::row_editing::{
    DeleteRowOutcome, DeleteRowRequest, InsertRowRequest, RowEditOpenOutcome, RowEditOpenRequest,
    UpdateRowOutcome, UpdateRowRequest,
};
use sqlly_testkit::LiveSqlConfig;
use tokio::io::Join;
use tokio::process::{ChildStdin, ChildStdout, Command};

type EngineTransport = AsyncFramedTransport<Join<ChildStdout, ChildStdin>>;

struct Harness {
    _child: tokio::process::Child,
    remote: RemoteServices<EngineTransport>,
}

fn locate_sqlly_cli() -> PathBuf {
    if let Ok(p) = std::env::var("SQLLY_CLI_BIN")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    let mut dir = std::env::current_exe().expect("current_exe");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let candidate = dir.join(format!("sqlly-cli{}", std::env::consts::EXE_SUFFIX));
    if candidate.exists() {
        return candidate;
    }
    let cargo = option_env!("CARGO").unwrap_or("cargo");
    let status = std::process::Command::new(cargo)
        .args(["build", "-p", "sqlly-cli"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("run `cargo build -p sqlly-cli`");
    assert!(status.success(), "`cargo build -p sqlly-cli` failed");
    candidate
}

fn spawn_harness() -> Harness {
    let bin = locate_sqlly_cli();
    let mut child = Command::new(bin)
        .arg("engine")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sqlly-cli engine");
    let stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let transport = AsyncFramedTransport::new(tokio::io::join(stdout, stdin));
    Harness {
        _child: child,
        remote: RemoteServices::from_transport(transport),
    }
}

fn sql_profile() -> Option<ConnectionProfile> {
    let cfg = LiveSqlConfig::load()?;
    Some(cfg.to_profile("row-edit-live"))
}

async fn run_sql(remote: &RemoteServices<EngineTransport>, profile: &ConnectionProfile, sql: &str) {
    use sqlly_services::QueryEvent;
    let handle = remote
        .services()
        .queries
        .execute(profile, sql, 64)
        .await
        .unwrap_or_else(|e| panic!("execute {sql}: {e}"));
    let mut events = handle.events;
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Error { message } => panic!("query failed: {sql}: {message}"),
            QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_row_editing_full_lifecycle_live() {
    let Some(profile) = sql_profile() else {
        eprintln!("skipping: no live SQL config");
        return;
    };
    let harness = spawn_harness();
    let remote = &harness.remote;
    let row_editing = &remote.services().row_editing;

    run_sql(
        remote,
        &profile,
        "IF OBJECT_ID('dbo.sqlly_rowedit', 'U') IS NOT NULL DROP TABLE dbo.sqlly_rowedit",
    )
    .await;
    run_sql(
        remote,
        &profile,
        "CREATE TABLE dbo.sqlly_rowedit (id INT PRIMARY KEY, label NVARCHAR(100) NOT NULL)",
    )
    .await;
    run_sql(
        remote,
        &profile,
        "INSERT INTO dbo.sqlly_rowedit (id, label) VALUES (1, 'original')",
    )
    .await;

    // Open an edit session on the row exactly as the grid does: provenance
    // comes from the engine, keys included.
    let open = row_editing
        .open_session(
            &profile,
            RowEditOpenRequest {
                sql: "SELECT id, label FROM dbo.sqlly_rowedit".into(),
                result_set_index: 0,
                columns: vec![
                    ResultColumn {
                        name: "id".into(),
                        data_type: "int".into(),
                        nullable: false,
                    },
                    ResultColumn {
                        name: "label".into(),
                        data_type: "nvarchar".into(),
                        nullable: false,
                    },
                ],
                row: vec![CellValue::I64(1), CellValue::String("original".into())],
                chosen_keys: Vec::new(),
            },
        )
        .await
        .expect("open_session round trip");
    let session = match open {
        RowEditOpenOutcome::Editable(session) => session,
        RowEditOpenOutcome::NotEditable { reason, .. } => panic!("row not editable: {reason}"),
    };
    assert_eq!(session.key_columns, vec!["id".to_string()]);
    let target = session.target.clone();
    let key = session.key_values();

    // Guarded update with optimistic originals.
    let updated = row_editing
        .update_row(
            &profile,
            UpdateRowRequest {
                target: target.clone(),
                key: key.clone(),
                rowversion: None,
                changes: vec![("label".into(), CellValue::String("edited".into()))],
                original_values: vec![("label".into(), CellValue::String("original".into()))],
                expressions: Vec::new(),
            },
        )
        .await
        .expect("update_row round trip");
    match updated {
        UpdateRowOutcome::Updated { columns, row } => {
            let label_at = columns.iter().position(|c| c == "label").unwrap();
            assert_eq!(row[label_at], CellValue::String("edited".into()));
        }
        other => panic!("expected Updated, got {other:?}"),
    }

    // A second update with STALE originals must report a conflict, not write.
    let conflict = row_editing
        .update_row(
            &profile,
            UpdateRowRequest {
                target: target.clone(),
                key: key.clone(),
                rowversion: None,
                changes: vec![("label".into(), CellValue::String("stale write".into()))],
                original_values: vec![("label".into(), CellValue::String("original".into()))],
                expressions: Vec::new(),
            },
        )
        .await
        .expect("conflicting update round trip");
    assert!(
        matches!(conflict, UpdateRowOutcome::Conflict { .. }),
        "stale originals must conflict: {conflict:?}"
    );

    // Insert a sibling row and delete it again, both guarded.
    let inserted = row_editing
        .insert_row(
            &profile,
            InsertRowRequest {
                target: target.clone(),
                values: vec![
                    ("id".into(), CellValue::I64(2)),
                    ("label".into(), CellValue::String("second".into())),
                ],
                expressions: Vec::new(),
            },
        )
        .await
        .expect("insert_row round trip");
    let sqlly_services::row_editing::InsertRowOutcome::Inserted { columns, row } = inserted;
    let id_at = columns.iter().position(|c| c == "id").unwrap();
    assert_eq!(row[id_at], CellValue::I64(2));

    let fetched = row_editing
        .fetch_row(&profile, &target, &[("id".into(), CellValue::I64(2))])
        .await
        .expect("fetch_row round trip")
        .expect("row exists");
    assert!(fetched.1.contains(&CellValue::String("second".into())));

    let deleted = row_editing
        .delete_row(
            &profile,
            DeleteRowRequest {
                target: target.clone(),
                key: vec![("id".into(), CellValue::I64(2))],
                rowversion: None,
                original_values: vec![
                    ("id".into(), CellValue::I64(2)),
                    ("label".into(), CellValue::String("second".into())),
                ],
            },
        )
        .await
        .expect("delete_row round trip");
    assert!(matches!(deleted, DeleteRowOutcome::Deleted), "{deleted:?}");

    let gone = row_editing
        .fetch_row(&profile, &target, &[("id".into(), CellValue::I64(2))])
        .await
        .expect("fetch_row after delete");
    assert!(gone.is_none(), "deleted row must be gone");

    run_sql(remote, &profile, "DROP TABLE dbo.sqlly_rowedit").await;
}

/// The trigger writes a log with an identity of its own, reports its row
/// counts, selects something and changes the new row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_of_a_table_with_triggers_are_edited_once() {
    let Some(profile) = sql_profile() else {
        eprintln!("skipping: no live SQL config");
        return;
    };
    let harness = spawn_harness();
    let remote = &harness.remote;
    let row_editing = &remote.services().row_editing;
    let drop = "DROP TABLE IF EXISTS dbo.sqlly_trigger_log, dbo.sqlly_trigger_rows, dbo.sqlly_trigger_heap";
    run_sql(remote, &profile, drop).await;
    let log = "CREATE TABLE dbo.sqlly_trigger_log (id INT IDENTITY(500, 1), note NVARCHAR(50))";
    run_sql(remote, &profile, log).await;
    for (table, key) in [
        ("sqlly_trigger_rows", "PRIMARY KEY"),
        ("sqlly_trigger_heap", ""),
    ] {
        for sql in [
            format!(
                "CREATE TABLE dbo.{table} (id INT IDENTITY(1, 1) {key}, label NVARCHAR(100), \
                 seen INT NOT NULL DEFAULT 0, doubled AS id * 2, rv ROWVERSION)"
            ),
            format!(
                "EXEC(N'CREATE TRIGGER dbo.{table}_log ON dbo.{table} AFTER INSERT, UPDATE, DELETE AS \
                 INSERT INTO dbo.sqlly_trigger_log (note) VALUES (N''a''), (N''b''); \
                 SELECT 42 AS answer; \
                 IF TRIGGER_NESTLEVEL() = 1 UPDATE t SET seen = 7 FROM dbo.{table} t \
                 JOIN inserted i ON i.id = t.id;')"
            ),
        ] {
            run_sql(remote, &profile, &sql).await;
        }
        let target = sqlly_services::row_editing::TableTarget {
            schema: "dbo".into(),
            table: table.into(),
        };
        let request = InsertRowRequest {
            target: target.clone(),
            values: vec![("label".into(), CellValue::String("new".into()))],
            expressions: Vec::new(),
        };
        let sqlly_services::row_editing::InsertRowOutcome::Inserted { columns, row } = row_editing
            .insert_row(&profile, request.clone())
            .await
            .expect("insert into a table with a trigger");
        let cell = |name: &str| row[columns.iter().position(|c| c == name).unwrap()].clone();
        assert_eq!(cell("id"), CellValue::I64(1));
        assert_eq!(cell("doubled"), CellValue::I64(2));
        // Without a key the row is shown as it was inserted.
        let seen = if key.is_empty() { 0 } else { 7 };
        assert_eq!(cell("seen"), CellValue::I64(seen));

        let id = |id: i64| vec![("id".to_string(), CellValue::I64(id))];
        let second = row_editing.fetch_row(&profile, &target, &id(2)).await;
        assert!(second.expect("fetch").is_none(), "inserted once");

        let update = UpdateRowRequest {
            target: target.clone(),
            key: id(1),
            rowversion: None,
            changes: vec![("label".into(), CellValue::String("edited".into()))],
            original_values: Vec::new(),
            expressions: Vec::new(),
        };
        let updated = row_editing.update_row(&profile, update).await.unwrap();
        assert!(matches!(updated, UpdateRowOutcome::Updated { .. }));

        let delete = DeleteRowRequest {
            target: target.clone(),
            key: id(1),
            rowversion: None,
            original_values: Vec::new(),
        };
        let batch = sqlly_services::row_editing::StagedBatch {
            target: Some(target.clone()),
            key_columns: vec!["id".into()],
            ops: vec![
                sqlly_services::row_editing::StagedOp::Insert(request),
                sqlly_services::row_editing::StagedOp::Delete {
                    request: delete,
                    original_row: id(1),
                },
            ],
        };
        let batch = sqlly_services::row_editing::BatchRequest { batch };
        let saved = row_editing.apply_batch(&profile, batch).await.unwrap();
        assert!(matches!(
            saved,
            sqlly_services::row_editing::BatchOutcome::Committed { statements: 2 }
        ));
    }
    run_sql(remote, &profile, drop).await;
}

/// Triggers that take the place of the INSERT or change the key, an index
/// that skips duplicates, and a conflict where a trigger writes a log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_is_only_reported_as_saved_if_it_was() {
    use sqlly_services::row_editing::{InsertRowOutcome, TableTarget};
    let Some(profile) = sql_profile() else {
        eprintln!("skipping: no live SQL config");
        return;
    };
    let harness = spawn_harness();
    let remote = &harness.remote;
    let row_editing = &remote.services().row_editing;
    let drop = "DROP TABLE IF EXISTS dbo.sqlly_kept_log, dbo.sqlly_kept";
    let guid = "6F9619FF-8B86-D011-B42D-00C04FC964FF";
    let instead = |body: &str| format!("INSTEAD OF INSERT AS {body}");
    let copy = "INSERT INTO dbo.sqlly_kept (id, label) SELECT id, label FROM inserted;";
    for (key, id, trigger, saved) in [
        ("NVARCHAR(20) COLLATE Latin1_General_CS_AS", "a", "AFTER INSERT AS SELECT 1".into(), true),
        ("UNIQUEIDENTIFIER", guid, "AFTER INSERT AS SELECT 1".into(), true),
        ("NVARCHAR(20)", "a", instead(copy), true),
        ("NVARCHAR(20)", "a", instead("SELECT 1"), false),
        (
            "NVARCHAR(20)",
            "a",
            "AFTER INSERT AS UPDATE t SET id = N''z'' FROM dbo.sqlly_kept t JOIN inserted i ON i.id = t.id".into(),
            false,
        ),
    ] {
        run_sql(remote, &profile, drop).await;
        for sql in [
            "CREATE TABLE dbo.sqlly_kept_log (note NVARCHAR(20))".to_string(),
            format!(
                "CREATE TABLE dbo.sqlly_kept (id {key} NOT NULL PRIMARY KEY WITH (IGNORE_DUP_KEY = ON), \
                 label NVARCHAR(20))"
            ),
            format!("EXEC(N'CREATE TRIGGER dbo.sqlly_kept_new ON dbo.sqlly_kept {trigger}')"),
            "EXEC(N'CREATE TRIGGER dbo.sqlly_kept_change ON dbo.sqlly_kept AFTER UPDATE, DELETE AS \
             INSERT INTO dbo.sqlly_kept_log VALUES (N''one''), (N''two'')')"
                .to_string(),
        ] {
            run_sql(remote, &profile, &sql).await;
        }
        let target = TableTarget {
            schema: "dbo".into(),
            table: "sqlly_kept".into(),
        };
        let own_key = vec![("id".to_string(), CellValue::String(id.into()))];
        let mut values = own_key.clone();
        values.push(("label".into(), CellValue::String("new".into())));
        let request = InsertRowRequest {
            target: target.clone(),
            values,
            expressions: Vec::new(),
        };
        let first = row_editing.insert_row(&profile, request.clone()).await;
        assert_eq!(first.is_ok(), saved, "{key} {trigger}: {first:?}");
        let found = row_editing.fetch_row(&profile, &target, &own_key).await;
        assert_eq!(found.expect("fetch").is_some(), saved, "{key} {trigger}");
        // Staged, it is not saved either: skipped, or not added as before.
        let batch = sqlly_services::row_editing::BatchRequest {
            batch: sqlly_services::row_editing::StagedBatch {
                target: Some(target.clone()),
                key_columns: vec!["id".into()],
                ops: vec![sqlly_services::row_editing::StagedOp::Insert(request.clone())],
            },
        };
        let staged = row_editing.apply_batch(&profile, batch).await;
        assert!(staged.is_err(), "{key} {trigger}: {staged:?}");
        if !saved {
            continue;
        }
        let Ok(InsertRowOutcome::Inserted { row, .. }) = first else {
            unreachable!()
        };
        assert!(row.contains(&CellValue::String("new".into())), "{row:?}");
        // The index skips it, so it was not saved.
        let again = row_editing.insert_row(&profile, request).await;
        assert!(again.is_err(), "{key} {trigger}: {again:?}");

        let stale = UpdateRowRequest {
            target,
            key: own_key,
            rowversion: None,
            changes: vec![("label".into(), CellValue::String("mine".into()))],
            original_values: vec![("label".into(), CellValue::String("old".into()))],
            expressions: Vec::new(),
        };
        let outcome = row_editing.update_row(&profile, stale).await.unwrap();
        assert!(matches!(outcome, UpdateRowOutcome::Conflict { .. }), "{outcome:?}");
    }
    run_sql(remote, &profile, drop).await;
}

/// A view whose trigger adds nothing.
///
/// Known limit: a table without a key whose trigger deletes the new row at
/// once. Nothing tells that row from another one, so it is reported as saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_row_that_is_gone_at_once_is_not_saved() {
    use sqlly_services::row_editing::{BatchRequest, StagedBatch, StagedOp, TableTarget};
    let Some(profile) = sql_profile() else {
        eprintln!("skipping: no live SQL config");
        return;
    };
    let harness = spawn_harness();
    let remote = &harness.remote;
    let row_editing = &remote.services().row_editing;
    let drop = "DROP VIEW IF EXISTS dbo.sqlly_gone_view; DROP TABLE IF EXISTS dbo.sqlly_gone";
    run_sql(remote, &profile, drop).await;
    for sql in [
        "CREATE TABLE dbo.sqlly_gone (id INT NOT NULL, label NVARCHAR(20))",
        "EXEC(N'CREATE VIEW dbo.sqlly_gone_view AS SELECT id, label FROM dbo.sqlly_gone')",
        "EXEC(N'CREATE TRIGGER dbo.sqlly_gone_view_new ON dbo.sqlly_gone_view \
         INSTEAD OF INSERT AS SELECT 1')",
        "EXEC(N'CREATE TRIGGER dbo.sqlly_gone_new ON dbo.sqlly_gone AFTER INSERT AS \
         DELETE t FROM dbo.sqlly_gone t JOIN inserted i ON i.id = t.id')",
    ] {
        run_sql(remote, &profile, sql).await;
    }
    let mut saved = Vec::new();
    let mut limit = Vec::new();
    for table in ["sqlly_gone_view", "sqlly_gone"] {
        let target = TableTarget {
            schema: "dbo".into(),
            table: table.into(),
        };
        let request = InsertRowRequest {
            target: target.clone(),
            values: vec![
                ("id".into(), CellValue::I64(1)),
                ("label".into(), CellValue::String("new".into())),
            ],
            expressions: Vec::new(),
        };
        let told = if table == "sqlly_gone" {
            &mut limit
        } else {
            &mut saved
        };
        if row_editing
            .insert_row(&profile, request.clone())
            .await
            .is_ok()
        {
            told.push(format!("{table}: one row"));
        }
        let batch = StagedBatch {
            target: Some(target),
            key_columns: Vec::new(),
            ops: vec![StagedOp::Insert(request)],
        };
        let staged = row_editing.apply_batch(&profile, BatchRequest { batch });
        if staged.await.is_ok() {
            told.push(format!("{table}: staged"));
        }
    }
    run_sql(remote, &profile, drop).await;
    eprintln!("known limit, reported as saved: {limit:?}");
    assert!(saved.is_empty(), "reported as saved: {saved:?}");
}

/// Two databases with a table of the same name. Rows of the other one, read by
/// its full name or through a view or synonym, are not opened here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a disposable SQL Server where databases can be created"]
async fn rows_of_another_database_are_not_opened_live() {
    let mut profile = sql_profile().expect("a live SQL config");
    let harness = spawn_harness();
    let remote = &harness.remote;
    let drop_all = "USE master; \
         DROP DATABASE IF EXISTS sqlly_rows_here; DROP DATABASE IF EXISTS sqlly_rows_there";
    run_sql(remote, &profile, drop_all).await;
    run_sql(remote, &profile, "CREATE DATABASE sqlly_rows_here").await;
    run_sql(remote, &profile, "CREATE DATABASE sqlly_rows_there").await;
    let home = profile.clone();
    for (database, name) in [("sqlly_rows_there", "there"), ("sqlly_rows_here", "here")] {
        profile.database = Some(database.into());
        let table = format!(
            "CREATE TABLE dbo.T (id int PRIMARY KEY, name nvarchar(20)); \
             INSERT INTO dbo.T VALUES (1, N'{name}')"
        );
        run_sql(remote, &profile, &table).await;
    }
    for sql in [
        "CREATE VIEW dbo.view_there AS SELECT id, name FROM sqlly_rows_there.dbo.T",
        "CREATE SYNONYM dbo.synonym_there FOR sqlly_rows_there.dbo.T",
        "CREATE VIEW dbo.view_here AS SELECT id, name FROM dbo.T",
        "CREATE SYNONYM dbo.synonym_here FOR dbo.T",
    ] {
        run_sql(remote, &profile, sql).await;
    }

    let editing = &remote.services().row_editing;
    let request = |sql: &str| RowEditOpenRequest {
        sql: sql.to_string(),
        result_set_index: 0,
        columns: ["id", "name"]
            .map(|name| ResultColumn {
                name: name.into(),
                data_type: "int".into(),
                nullable: true,
            })
            .to_vec(),
        row: vec![CellValue::I64(1), CellValue::Null],
        chosen_keys: Vec::new(),
    };
    let mut wrong = Vec::new();
    for sql in [
        "SELECT id, name FROM sqlly_rows_there.dbo.T",
        "SELECT id, name FROM SQLLY_ROWS_THERE..T",
        "SELECT id, name FROM dbo.view_there",
        "SELECT id, name FROM dbo.synonym_there",
        "SELECT a.id, b.name FROM dbo.T a JOIN sqlly_rows_there.dbo.T b ON a.id = b.id",
        "USE sqlly_rows_there; SELECT id, name FROM dbo.T",
    ] {
        let row = editing.open_session(&profile, request(sql)).await;
        let new = editing.open_insert_session(&profile, request(sql)).await;
        for opened in [row, new] {
            match opened {
                Ok(RowEditOpenOutcome::NotEditable { reason, .. })
                    if reason.contains("another database, sqlly_rows_there;") => {}
                other => wrong.push(format!("{sql}: {other:?}")),
            }
        }
    }
    for sql in [
        "SELECT id, name FROM dbo.T",
        "SELECT id, name FROM sqlly_rows_here.dbo.T",
        "SELECT id, name FROM Sqlly_Rows_Here..T",
        "SELECT id, name FROM dbo.view_here",
        "SELECT id, name FROM dbo.synonym_here",
        "SELECT id, name FROM dbo.T WHERE id IN (SELECT id FROM sqlly_rows_there.dbo.T)",
    ] {
        match editing.open_session(&profile, request(sql)).await {
            Ok(RowEditOpenOutcome::Editable(session))
                if session
                    .original_row
                    .contains(&CellValue::String("here".into())) => {}
            other => wrong.push(format!("{sql}: {other:?}")),
        }
    }
    let drop_all = drop_all.replace(
        "USE master;",
        "USE master; \
         ALTER DATABASE sqlly_rows_here SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
         ALTER DATABASE sqlly_rows_there SET SINGLE_USER WITH ROLLBACK IMMEDIATE;",
    );
    run_sql(remote, &home, &drop_all).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}
