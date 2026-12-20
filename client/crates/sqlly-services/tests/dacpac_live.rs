//! The whole DACPAC cycle against a real SQL Server and the real helper.
//!
//! Self-skips without a live SQL config (`SQLLY_SQL_SERVER` +
//! `SQLLY_SQL_PASSWORD`, or `.sqlly-local-sql.json`) or without the helper:
//! the one `scripts/build-dacfx-host.sh` builds, or the program
//! `SQLLY_DACFX_HOST` names, with Microsoft's components installed (see
//! `sqlly_services::dacpac::components`). Everything happens in databases this test
//! creates and drops.

#![cfg(not(target_arch = "wasm32"))]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use sqlly_core::{CellValue, ConnectionProfile, SecretProvider, SecretRef};
use sqlly_services::Services;
use sqlly_services::dacpac::{
    CancelFlag, ComparisonTarget, DacpacErrorKind, DacpacService, DatabaseRef, DeployOptions,
    DifferenceAction, ExtractOptions, PublishRequest, RiskKind, TargetMode,
};
use sqlly_services::query::QueryEvent;
use sqlly_testkit::LiveSqlConfig;

async fn run(profile: &ConnectionProfile, database: &str, sql: &str) -> Vec<Vec<CellValue>> {
    let mut profile = profile.clone();
    profile.database = Some(database.into());
    let mut handle = Services::new()
        .queries
        .execute(&profile, sql, 100)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    let mut out = Vec::new();
    while let Some(event) = handle.events.recv().await {
        match event {
            QueryEvent::Rows { rows, .. } => out.extend(rows),
            QueryEvent::Error { message } => panic!("{sql}: {message}"),
            QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
    out
}

struct Cycle {
    profile: ConnectionProfile,
    service: DacpacService,
    source: String,
    target: String,
}

impl Cycle {
    fn at<'a>(&'a self, database: &'a str) -> DatabaseRef<'a> {
        DatabaseRef {
            profile: &self.profile,
            database,
        }
    }

    async fn extract(&self, database: &str, file: &Path) {
        self.service
            .extract(
                self.at(database),
                &ExtractOptions::to_file(file.into()),
                &CancelFlag::default(),
                &mut |_| {},
            )
            .await
            .expect("extract");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_survives_the_whole_cycle() {
    let Some(config) = LiveSqlConfig::load() else {
        eprintln!("skipping: no live SQL config");
        return;
    };
    let Ok(service) = DacpacService::bundled() else {
        eprintln!("skipping: run scripts/build-dacfx-host.sh first");
        return;
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let cycle = Arc::new(Cycle {
        service,
        source: format!("sqlly_dacpac_src_{}", &id[..8]),
        target: format!("sqlly_dacpac_dst_{}", &id[..8]),
        profile: config.to_profile("live-dacpac"),
    });
    run(
        &cycle.profile,
        "master",
        &format!("CREATE DATABASE [{}]", cycle.source),
    )
    .await;
    // In a task of its own, so the databases are dropped even if it panics.
    let outcome = tokio::spawn(check(cycle.clone())).await;
    for database in [&cycle.source, &cycle.target] {
        run(
            &cycle.profile,
            "master",
            &format!(
                "IF DB_ID('{database}') IS NOT NULL BEGIN \
                 ALTER DATABASE [{database}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
                 DROP DATABASE [{database}]; END"
            ),
        )
        .await;
    }
    if let Err(failure) = outcome {
        std::panic::resume_unwind(failure.into_panic());
    }
}

async fn check(cycle: Arc<Cycle>) {
    let folder = tempfile::tempdir().expect("tempdir");
    let go = CancelFlag::default;
    let options = DeployOptions::default();
    run(
        &cycle.profile,
        &cycle.source,
        "CREATE TABLE dbo.Customer (Id int NOT NULL PRIMARY KEY, Name nvarchar(50) NOT NULL, \
         Phone varchar(20) NULL)",
    )
    .await;
    run(
        &cycle.profile,
        &cycle.source,
        "CREATE VIEW dbo.Names AS SELECT Id, Name FROM dbo.Customer",
    )
    .await;

    // Extract, and refuse to overwrite.
    let first = folder.path().join("first.dacpac");
    cycle.extract(&cycle.source, &first).await;
    let info = cycle.service.inspect(&first, &go()).await.expect("inspect");
    assert!(info.objects.iter().any(|o| o.name == "[dbo].[Names]"));
    let again = cycle
        .service
        .extract(
            cycle.at(&cycle.source),
            &ExtractOptions::to_file(first.clone()),
            &go(),
            &mut |_| {},
        )
        .await
        .expect_err("the file exists");
    assert_eq!(again.kind, DacpacErrorKind::OutputExists);

    // Publish to a new database, once.
    let create = || PublishRequest {
        package: &first,
        target: cycle.at(&cycle.target),
        mode: TargetMode::CreateNew,
        options: &options,
        reviewed: None,
        destructive_confirmed: false,
        excluded: None,
    };
    let published = cycle
        .service
        .publish(create(), &go(), &mut |_| {})
        .await
        .expect("publish to a new database");
    assert!(published.created_database);
    let taken = cycle
        .service
        .publish(create(), &go(), &mut |_| {})
        .await
        .expect_err("the name is taken");
    assert_eq!(taken.kind, DacpacErrorKind::DatabaseExists);
    let same = cycle
        .service
        .compare(
            &first,
            ComparisonTarget::Database(cycle.at(&cycle.target)),
            &options,
            &go(),
            &mut |_| {},
        )
        .await
        .expect("compare");
    assert!(same.equal, "{:?}", same.differences);

    // A second version without the Phone column; the target has rows.
    run(
        &cycle.profile,
        &cycle.target,
        "INSERT dbo.Customer (Id, Name, Phone) VALUES (1, N'Ada', '555')",
    )
    .await;
    run(
        &cycle.profile,
        &cycle.source,
        "ALTER TABLE dbo.Customer DROP COLUMN Phone",
    )
    .await;
    let second = folder.path().join("second.dacpac");
    cycle.extract(&cycle.source, &second).await;
    let packages = cycle
        .service
        .compare(
            &second,
            ComparisonTarget::Package(&first),
            &options,
            &go(),
            &mut |_| {},
        )
        .await
        .expect("compare two packages");
    assert_eq!(packages.differences.len(), 1);
    assert_eq!(packages.differences[0].action, DifferenceAction::Change);

    let options = DeployOptions {
        block_on_possible_data_loss: false,
        ..options
    };
    let plan = cycle
        .service
        .plan(
            &second,
            cycle.at(&cycle.target),
            TargetMode::UpdateExisting,
            &options,
            None,
            &go(),
            &mut |_| {},
        )
        .await
        .expect("plan");
    assert!(plan.risks.iter().any(|r| r.kind == RiskKind::DataLoss));
    let update = |confirmed| PublishRequest {
        package: &second,
        target: cycle.at(&cycle.target),
        mode: TargetMode::UpdateExisting,
        options: &options,
        reviewed: Some(&plan),
        destructive_confirmed: confirmed,
        excluded: None,
    };
    let refused = cycle
        .service
        .publish(update(false), &go(), &mut |_| {})
        .await
        .expect_err("not confirmed");
    assert_eq!(refused.kind, DacpacErrorKind::DestructiveNotConfirmed);

    // The target moves on after the review.
    run(
        &cycle.profile,
        &cycle.target,
        "ALTER TABLE dbo.Customer ADD Email varchar(50) NULL",
    )
    .await;
    let stale = cycle
        .service
        .publish(update(true), &go(), &mut |_| {})
        .await
        .expect_err("the plan is stale");
    assert_eq!(stale.kind, DacpacErrorKind::PlanChanged);
    assert!(!stale.changes_started);
    run(
        &cycle.profile,
        &cycle.target,
        "ALTER TABLE dbo.Customer DROP COLUMN Email",
    )
    .await;
    cycle
        .service
        .publish(update(true), &go(), &mut |_| {})
        .await
        .expect("a reviewed and confirmed update");
    let rows = run(
        &cycle.profile,
        &cycle.target,
        "SELECT COL_LENGTH('dbo.Customer', 'Phone'), Name FROM dbo.Customer",
    )
    .await;
    assert_eq!(rows, [[CellValue::Null, CellValue::String("Ada".into())]]);

    // Cancelled before it starts: nothing is left behind.
    let cancelled = go();
    cancelled.store(true, Ordering::Relaxed);
    let third = folder.path().join("third.dacpac");
    let error = cycle
        .service
        .extract(
            cycle.at(&cycle.source),
            &ExtractOptions::to_file(third.clone()),
            &cancelled,
            &mut |_| {},
        )
        .await
        .expect_err("cancelled");
    assert!(error.is_cancelled());
    let mut left: Vec<_> = std::fs::read_dir(folder.path())
        .expect("folder")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["first.dacpac", "second.dacpac"]);

    let wrong = ConnectionProfile {
        authentication: ConnectionProfile::sql_login(
            "",
            "",
            "nobody_here",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "wrong".into(),
            },
        )
        .authentication,
        ..cycle.profile.clone()
    };
    let login = cycle
        .service
        .extract(
            DatabaseRef {
                profile: &wrong,
                database: &cycle.source,
            },
            &ExtractOptions::to_file(third),
            &go(),
            &mut |_| {},
        )
        .await
        .expect_err("login");
    assert_eq!(login.kind, DacpacErrorKind::Login);
}
