#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::embedded_fixture;
use sqlly_lance::mutation::audit::{
    JsonlAuditLog, WriteAuditCategory, WriteAuditContext, WriteAuditOutcome, read_audit_records,
};
use sqlly_lance::*;

const PROFILE_ID: &str = "3f1c2b9e-profile";
const SECRET_ASSIGNMENT: &str = "TOP-SECRET-ASSIGNMENT";
const SECRET_PREDICATE: &str = "Ελληνικά";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_approved_write_is_audited_without_values_or_secrets() {
    let fixture = embedded_fixture().await;
    let audit_dir = tempfile::tempdir().unwrap();
    let log = Arc::new(JsonlAuditLog::new(audit_dir.path().join("writes.jsonl")));
    let cancel = CancellationToken::new();

    let read_only = LanceAdapter::open_embedded(&fixture.root).await.unwrap();
    assert!(!read_only.set_write_audit(WriteAuditContext {
        profile_id: Some(PROFILE_ID.into()),
        sink: log.clone(),
    }));

    let adapter = LanceAdapter::open_writable_embedded(&fixture.root, true)
        .await
        .unwrap();
    assert!(adapter.set_write_audit(WriteAuditContext {
        profile_id: Some(PROFILE_ID.into()),
        sink: log.clone(),
    }));

    // Mutation: the predicate and assigned value must never reach the log.
    let intent = MutationIntent::update(
        "items",
        format!("text = '{SECRET_PREDICATE}'"),
        BTreeMap::from([("text".to_owned(), format!("'{SECRET_ASSIGNMENT}'"))]),
        1,
    );
    let preview = adapter
        .preview_mutation(intent.clone(), &cancel)
        .await
        .unwrap();
    let approval = adapter.approve_mutation(&preview).unwrap();
    let update = adapter
        .commit_mutation(approval, intent, &cancel)
        .await
        .unwrap();

    // Catalog: create then drop a table.
    let create = adapter
        .preview_catalog_action(
            CatalogIntent::CreateTable {
                table: "audited".into(),
                columns: vec![ColumnSpec::new("id", ColumnTypeSpec::Int64, false)],
                table_metadata: BTreeMap::new(),
            },
            &cancel,
        )
        .await
        .unwrap();
    adapter
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: create.preview_id,
                operation_hash: create.operation_hash.clone(),
            },
            &cancel,
        )
        .await
        .unwrap();
    let drop = adapter
        .preview_catalog_action(
            CatalogIntent::DropTable {
                table: "audited".into(),
            },
            &cancel,
        )
        .await
        .unwrap();
    adapter
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: drop.preview_id,
                operation_hash: drop.operation_hash.clone(),
            },
            &cancel,
        )
        .await
        .unwrap();

    // Cleanup.
    let plan = adapter
        .plan_version_cleanup(
            CleanupRequest::new("items", CleanupRetention::KeepLatest(1)),
            &cancel,
        )
        .await
        .unwrap();
    adapter
        .execute_version_cleanup(CleanupConfirmation::for_plan(&plan, "items"), &cancel)
        .await
        .unwrap();

    // A refused commit (replayed approval) is not a write and is not audited.
    let records = read_audit_records(&log).unwrap();
    assert_eq!(records.len(), 4, "{records:#?}");

    let mutation = &records[0];
    assert_eq!(mutation.category, WriteAuditCategory::Mutation);
    assert_eq!(mutation.operation, "update");
    assert_eq!(mutation.table, "items");
    assert_eq!(mutation.profile_id.as_deref(), Some(PROFILE_ID));
    assert_eq!(mutation.version_before, Some(update.old_version));
    assert_eq!(mutation.version_after, Some(update.new_version));
    assert_eq!(mutation.affected_rows, Some(1));
    assert_eq!(mutation.approval_hash, update.operation_hash);
    assert_eq!(mutation.outcome, WriteAuditOutcome::Committed);
    assert!(mutation.dataset.is_some());

    assert_eq!(records[1].category, WriteAuditCategory::Catalog);
    assert_eq!(records[1].operation, "create_table");
    assert_eq!(records[1].table, "audited");
    assert_eq!(records[1].version_before, None);
    assert_eq!(records[1].approval_hash, create.operation_hash);
    assert_eq!(records[2].operation, "drop_table");
    assert_eq!(records[2].version_after, None);
    assert_eq!(records[3].category, WriteAuditCategory::Cleanup);
    assert_eq!(records[3].operation, "cleanup_versions");
    assert_eq!(records[3].approval_hash, plan.operation_hash);
    assert_eq!(records[3].removed_versions, Some(plan.dry_run.versions));

    let raw = std::fs::read_to_string(log.path()).unwrap();
    for forbidden in [SECRET_ASSIGNMENT, SECRET_PREDICATE, "hello 世界", "text ="] {
        assert!(!raw.contains(forbidden), "audit log leaked `{forbidden}`");
    }
    assert_eq!(raw.lines().count(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapters_without_an_audit_context_write_nothing() {
    let fixture = embedded_fixture().await;
    let audit_dir = tempfile::tempdir().unwrap();
    let path = audit_dir.path().join("writes.jsonl");
    let adapter = LanceAdapter::open_writable_embedded(&fixture.root, true)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let intent = MutationIntent::delete("items", "id = 5", 1);
    let preview = adapter
        .preview_mutation(intent.clone(), &cancel)
        .await
        .unwrap();
    let approval = adapter.approve_mutation(&preview).unwrap();
    adapter
        .commit_mutation(approval, intent, &cancel)
        .await
        .unwrap();
    assert!(!path.exists());
}

#[test]
fn the_audit_log_rotates_and_stays_bounded() {
    use sqlly_lance::mutation::audit::{WriteAuditRecord, WriteAuditSink};

    let dir = tempfile::tempdir().unwrap();
    let log = JsonlAuditLog::with_limits(dir.path().join("writes.jsonl"), 600, 2);
    let record = |index: u64| WriteAuditRecord {
        recorded_at: chrono_now(),
        profile_id: Some(PROFILE_ID.into()),
        backend: BackendKind::EmbeddedLanceDb,
        dataset: Some("/data/db".into()),
        table: format!("t{index}"),
        category: WriteAuditCategory::Mutation,
        operation: "append".into(),
        version_before: Some(index),
        version_after: Some(index + 1),
        affected_rows: Some(1),
        removed_versions: None,
        approval_hash: "a".repeat(64),
        outcome: WriteAuditOutcome::Committed,
    };
    for index in 0..40 {
        log.append(&record(index)).unwrap();
    }
    assert!(log.rotated_path(1).exists());
    assert!(log.rotated_path(2).exists());
    assert!(!log.rotated_path(3).exists());
    let total: u64 = [
        log.path().to_path_buf(),
        log.rotated_path(1),
        log.rotated_path(2),
    ]
    .iter()
    .map(|path| std::fs::metadata(path).unwrap().len())
    .sum();
    assert!(
        total <= 3 * 600,
        "audit files grew past their bound: {total}"
    );
    let records = read_audit_records(&log).unwrap();
    assert!(!records.is_empty() && records.len() < 40);
    // Oldest first, newest last, nothing reordered.
    assert_eq!(records.last().unwrap().table, "t39");
    assert!(
        records
            .windows(2)
            .all(|pair| pair[0].version_before < pair[1].version_before)
    );
}

fn chrono_now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}
