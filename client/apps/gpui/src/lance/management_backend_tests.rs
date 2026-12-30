use sqlly_lance::BackendKind;
use sqlly_lance::history::{
    HistoryCompareMode, HistoryComparisonStatus, HistoryDiffCounts, HistorySchemaDiff,
};
use sqlly_lance::mutation::{MutationKind, MutationOutcome, MutationTarget};

use super::*;

#[test]
fn read_denials_and_server_managed_operations_keep_their_meaning() {
    let denied = LanceError::PermissionDenied {
        operation: "explain query plan",
        reason: "no read grant".into(),
    };
    assert!(matches!(
        ManagementError::from_lance(denied),
        ManagementError::PermissionDenied(message) if message.contains("no read grant")
    ));
    let managed = LanceError::ServerManaged {
        operation: "compact",
        reason: "LanceDB Cloud compacts tables itself".into(),
    };
    assert!(matches!(
        ManagementError::from_lance(managed),
        ManagementError::Unsupported(message) if message.contains("compacts tables itself")
    ));
}

#[test]
fn local_decoder_failures_keep_their_underlying_reason() {
    let source = serde_json::from_str::<serde_json::Value>("[1,").unwrap_err();
    let detail = source.to_string();
    let error = LanceError::Json {
        operation: "decode export metadata",
        source,
    };
    let ManagementError::Failed(message) = ManagementError::from_lance(error) else {
        panic!("a JSON failure is a plain failure");
    };
    assert!(message.contains("decode export metadata"), "{message}");
    assert!(message.contains(&detail), "{message}");
}

fn receipt() -> CommitReceipt {
    CommitReceipt {
        operation: MutationKind::Restore,
        operation_hash: "restore-hash".into(),
        target: MutationTarget {
            backend: BackendKind::RawLance,
            path: PathBuf::from("/tmp/items.lance"),
            table: "items".into(),
        },
        old_version: 3,
        new_version: 4,
        affected_rows: 2,
        outcome: MutationOutcome::Restored,
        restored_version: Some(1),
        committed_at: chrono::Utc::now(),
    }
}

fn verification() -> history::HistoryComparison {
    history::HistoryComparison {
        table: "items".into(),
        before_version: 1,
        after_version: 4,
        key_columns: vec!["id".into()],
        mode: HistoryCompareMode::Full,
        row_budget: 100,
        filter: None,
        status: HistoryComparisonStatus::Complete,
        before_budget_exceeded: false,
        after_budget_exceeded: false,
        before_rows: 2,
        after_rows: 2,
        counts: HistoryDiffCounts {
            unchanged: 2,
            ..HistoryDiffCounts::default()
        },
        schema: HistorySchemaDiff {
            fields: Vec::new(),
            metadata: Vec::new(),
        },
        records: Vec::new(),
        records_truncated: false,
    }
}

fn execution() -> history::RestoreExecution {
    history::RestoreExecution {
        receipt: receipt(),
        resulting_head_version: 4,
        verification: verification(),
    }
}

#[test]
fn only_an_exactly_verified_restore_returns_a_success_receipt() {
    assert_eq!(
        verified_restore_receipt(execution())
            .unwrap()
            .restored_version,
        Some(1)
    );

    let mut unverified = execution();
    unverified.verification.counts.changed = 1;
    assert!(matches!(
        verified_restore_receipt(unverified),
        Err(ManagementError::OutcomeUnknown {
            old_version: 3,
            new_version: Some(4),
            ..
        })
    ));
}

#[test]
fn stale_restore_and_post_commit_verification_failure_stay_distinct() {
    let stale = history_error(HistoryError::RestoreGuard(
        history::RestoreGuardError::StaleHead {
            expected: 3,
            actual: 4,
        },
    ));
    assert!(matches!(
        stale,
        ManagementError::StaleHead {
            expected: 3,
            actual: 4
        }
    ));

    let ambiguous = history_error(HistoryError::CommittedRestoreVerificationFailed {
        new_version: 4,
        reason: "content mismatch".into(),
        receipt: Box::new(receipt()),
    });
    assert!(matches!(
        ambiguous,
        ManagementError::OutcomeUnknown {
            old_version: 3,
            new_version: Some(4),
            ..
        }
    ));
}

#[test]
fn panels_open_local_profiles_read_only_or_with_the_write_opt_in() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_str().unwrap();
    let mut profile =
        ConnectionProfile::lance_local("db", path, sqlly_core::DatabaseType::LanceDb).unwrap();
    let open = |profile: &ConnectionProfile, token: &CancellationToken| {
        crate::tokio_handle().block_on(open_read_adapter(profile, token))
    };
    assert!(open(&profile, &CancellationToken::new()).is_ok());
    profile.block_all_but_select = false;
    profile.enforce_read_only = false;
    assert!(open(&profile, &CancellationToken::new()).is_ok());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        open(&profile, &cancelled),
        Err(ManagementError::Cancelled)
    ));
}

#[test]
fn writable_panels_audit_approved_writes_under_the_profile_id() {
    use sqlly_lance::mutation::audit::read_audit_records;
    use sqlly_lance::{ApprovedCatalogAction, CatalogIntent, ColumnSpec, ColumnTypeSpec};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_str().unwrap();
    let mut profile =
        ConnectionProfile::lance_local("db", path, sqlly_core::DatabaseType::LanceDb).unwrap();
    profile.block_all_but_select = false;
    profile.enforce_read_only = false;
    let token = CancellationToken::new();
    let adapter = crate::tokio_handle()
        .block_on(open_writable_adapter(&profile, &token))
        .unwrap();
    let table = format!("audited_{}", profile.id.0.simple());
    let receipt = crate::tokio_handle().block_on(async {
        let preview = adapter
            .preview_catalog_action(
                CatalogIntent::CreateTable {
                    table: table.clone(),
                    columns: vec![ColumnSpec::new("id", ColumnTypeSpec::Int64, false)],
                    table_metadata: BTreeMap::new(),
                },
                &token,
            )
            .await
            .unwrap();
        adapter
            .commit_catalog_action(
                ApprovedCatalogAction {
                    preview_id: preview.preview_id,
                    operation_hash: preview.operation_hash,
                },
                &token,
            )
            .await
            .unwrap()
    });
    let profile_id = profile.id.0.to_string();
    let records = read_audit_records(&JsonlAuditLog::new(write_audit_path())).unwrap();
    let ours = records
        .iter()
        .filter(|record| record.profile_id.as_deref() == Some(profile_id.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(ours.len(), 1);
    assert_eq!(ours[0].table, table);
    assert_eq!(ours[0].operation, "create_table");
    assert_eq!(ours[0].approval_hash, receipt.operation_hash);
    if let Some(data_dir) = dirs::data_dir() {
        assert!(!write_audit_path().starts_with(data_dir));
    }
}

#[test]
fn engine_connection_failures_keep_their_class() {
    use sqlly_core::StudioError;
    assert!(matches!(
        ManagementError::from_studio(StudioError::QueryCancelled),
        ManagementError::Cancelled
    ));
    assert!(matches!(
        ManagementError::from_studio(StudioError::PermissionDenied("no".into())),
        ManagementError::PermissionDenied(_)
    ));
    assert!(matches!(
        ManagementError::from_studio(StudioError::InvalidProfile("bad".into())),
        ManagementError::InvalidInput(_)
    ));
    assert!(matches!(
        ManagementError::from_studio(StudioError::Connection("down".into())),
        ManagementError::Failed(_)
    ));
}

#[test]
fn tables_of_a_select_only_connection_are_not_opened_for_writing() {
    let db = sqlly_core::DatabaseType::LanceDb;
    let (dir, _store, cases) = crate::mutation_review::select_only_cases(db);
    let token = CancellationToken::new();
    let path = dir.path().to_str().unwrap();
    for (from, case, select_only) in cases {
        if from == "switched on since" {
            continue; // Has a test of its own below.
        }
        let mut profile = ConnectionProfile::lance_local("db", path, db).unwrap();
        profile.enforce_read_only = false;
        profile.block_all_but_select = case.block_all_but_select;
        profile.client = case.client;
        profile.project = case.project;
        profile.environment = case.environment;
        let opened = crate::tokio_handle().block_on(open_writable_adapter(&profile, &token));
        let refused = matches!(opened, Err(ManagementError::PermissionDenied(_)));
        assert_eq!(refused, select_only, "{from}: {:?}", opened.as_ref().err());
        assert_eq!(opened.is_ok(), !select_only, "{from}");
        let shown = crate::schema_tree::lance_menu::profile_writable(&profile);
        assert_eq!(shown, !select_only, "{from}");
        let form = crate::lance::management_model::WritePermission::from_profile(&profile, None);
        assert_eq!(form.profile_write_opt_in, !select_only, "{from}");
    }
}

#[test]
fn an_open_table_is_not_written_once_its_connection_allows_select_only() {
    let db = sqlly_core::DatabaseType::LanceDb;
    let (dir, _store, _) = crate::mutation_review::select_only_cases(db);
    let path = dir.path().to_str().unwrap();
    let mut profile = ConnectionProfile::lance_local("db", path, db).unwrap();
    profile.enforce_read_only = false;
    profile.block_all_but_select = false;
    let store = crate::connection::ConnectionStore::global();
    store.add(profile.clone());
    let slot = tokio::sync::Mutex::new(None);
    let token = CancellationToken::new();
    let open = || crate::tokio_handle().block_on(cached_writable_adapter(&slot, &profile, &token));
    assert!(open().is_ok() && open().is_ok());
    let mut saved = profile.clone();
    saved.block_all_but_select = true;
    store.update(saved.id.0, saved);
    assert!(matches!(open(), Err(ManagementError::PermissionDenied(_))));
}
