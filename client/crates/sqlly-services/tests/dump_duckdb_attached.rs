//! Exports from a DuckDB connection whose startup SQL attaches a second file.

use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef, StudioResult};
use sqlly_services::query::QueryEvent;
use sqlly_services::{DumpOptions, DumpReport, Services, run_database_dump};

fn duckdb(path: &Path) -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: "k".into(),
    };
    let mut profile =
        ConnectionProfile::sql_login("t", path.to_string_lossy().into_owned(), "", secret);
    profile.database_type = DatabaseType::DuckDb;
    profile
}

async fn run(services: &Services, profile: &ConnectionProfile, sql: &str) {
    let mut handle = services.queries.execute(profile, sql, 16).await.unwrap();
    while let Some(event) = handle.events.recv().await {
        match event {
            QueryEvent::Error { message } => panic!("{sql}: {message}"),
            QueryEvent::Completed { .. } => return,
            _ => {}
        }
    }
    panic!("{sql}: no end");
}

async fn dump(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
    output: &Path,
) -> StudioResult<DumpReport> {
    run_database_dump(
        services,
        profile,
        database,
        output,
        &DumpOptions::default(),
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
}

#[tokio::test]
async fn an_export_has_the_tables_of_the_chosen_database() {
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new();
    let mut shop = duckdb(&dir.path().join("shop.duckdb"));
    run(&services, &shop, "CREATE TABLE orders AS SELECT 4711 AS id").await;
    let archive = duckdb(&dir.path().join("archive.duckdb"));
    run(
        &services,
        &archive,
        "CREATE TABLE orders AS SELECT 1234 AS id",
    )
    .await;

    let output = dir.path().join("out.sql");
    let attach = format!("ATTACH '{}' AS archive;", archive.server);
    // With and without a startup SQL that goes to the other file.
    for startup in [attach.clone(), format!("{attach} USE archive;")] {
        shop.startup_sql = Some(startup.clone());
        let path = shop.server.clone();
        for (database, own, other) in [
            ("shop", "4711", "1234"),
            ("archive", "1234", "4711"),
            // The file itself, as the CLI and a connection without a database
            // name it.
            (path.as_str(), "4711", "1234"),
            ("", "4711", "1234"),
        ] {
            let report = dump(&services, &shop, database, &output).await.unwrap();
            assert!(report.is_complete());
            assert_eq!(report.rows_written, 1);
            let script = std::fs::read_to_string(&output).unwrap();
            assert!(script.contains(own), "{startup} {database}: {script}");
            assert!(!script.contains(other), "{startup} {database}: {script}");
        }
    }

    let before = std::fs::read_to_string(&output).unwrap();
    assert!(dump(&services, &shop, "nowhere", &output).await.is_err());
    assert_eq!(std::fs::read_to_string(&output).unwrap(), before);
}
