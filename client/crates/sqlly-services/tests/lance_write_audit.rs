//! Service writes (an ingestion run here) open their own writable adapters;
//! with the process-wide audit sink installed, their approved catalog and
//! mutation commits land in the same trail as the Management panel's.
//! Its own test binary, so the process-wide sink sees no other test's writes.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use sqlly_lance::CancellationToken;
use sqlly_lance::mutation::audit::{
    JsonlAuditLog, WriteAuditCategory, WriteAuditOutcome, clear_default_write_audit,
    read_audit_records, set_default_write_audit,
};
use sqlly_services::ingestion::demo_data;
use sqlly_services::ingestion::*;
use sqlly_services::query::DefaultQueryExecutor;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingestion_writes_reach_the_default_audit_sink() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let connection = rusqlite::Connection::open(dir.join("support.sqlite")).unwrap();
    connection
        .execute_batch(&demo_data::seed_sql(&demo_data::generate(6)))
        .unwrap();
    drop(connection);
    let log = Arc::new(JsonlAuditLog::new(dir.join("audit").join("writes.jsonl")));
    set_default_write_audit(log.clone());

    let config =
        PipelineConfig::from_json(&demo_data::pipeline_config_json("support.sqlite", "lance"))
            .unwrap();
    let pipeline = IngestionPipeline::new(config, dir)
        .unwrap()
        .with_source_environment(SourceEnvironment {
            queries: Some(Arc::new(DefaultQueryExecutor::new())),
            saved_profile: None,
        });
    let cancel = CancellationToken::new();
    let dry = pipeline.plan(&cancel).await.unwrap();
    assert_eq!(dry.status, RunStatus::Planned);
    assert!(
        !log.path().exists(),
        "a dry run writes nothing, so it audits nothing"
    );

    let options = RunOptions {
        allow_target_write: true,
        ..RunOptions::default()
    };
    let run = pipeline.run(options, &cancel).await.unwrap();
    clear_default_write_audit();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);

    let records = read_audit_records(&log).unwrap();
    assert!(
        records
            .iter()
            .any(|record| record.category == WriteAuditCategory::Catalog
                && record.operation == "create_table"),
        "{records:?}"
    );
    assert!(
        records
            .iter()
            .any(|record| record.category == WriteAuditCategory::Mutation),
        "{records:?}"
    );
    assert!(records.iter().all(|record| {
        record.profile_id.is_none()
            && record.dataset.is_some()
            && matches!(
                record.outcome,
                WriteAuditOutcome::Committed | WriteAuditOutcome::OutcomeUnknown
            )
    }));
}
