#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod fixtures;

use fixtures::{batch, commit, fixture, read_only, writable};
use sqlly_lance::history::{CleanupRequest, CleanupRetention};
use sqlly_lance::jobs::{JobReceipt, JobStatus, MaintenanceJobs, MaintenanceOperation};
use sqlly_lance::*;

async fn append_row(adapter: &LanceAdapter, id: i32, text: &str) {
    commit(
        adapter,
        MutationIntent::append("items", vec![batch(&[id], &[text])]),
    )
    .await;
}

async fn retained_versions(adapter: &LanceAdapter) -> Vec<u64> {
    let mut versions: Vec<u64> = adapter
        .versions("items", &CancellationToken::new())
        .await
        .unwrap()
        .versions
        .iter()
        .map(|v| v.version)
        .collect();
    versions.sort_unstable();
    versions
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_lance_capabilities_and_read_only_refusal() {
    let fixture = fixture().await;
    let cancel = CancellationToken::new();

    let writable_raw = writable(&fixture, BackendKind::RawLance).await;
    assert_eq!(
        writable_raw
            .capabilities()
            .get(CapabilityKind::Mutations)
            .unwrap()
            .state,
        CapabilityState::Supported
    );
    assert_eq!(
        writable_raw
            .capabilities()
            .get(CapabilityKind::IndexMaintenance)
            .unwrap()
            .state,
        CapabilityState::Supported
    );
    assert_eq!(
        writable_raw
            .capabilities()
            .get(CapabilityKind::VersionCleanup)
            .unwrap()
            .state,
        CapabilityState::Supported
    );

    let ro_raw = read_only(&fixture, BackendKind::RawLance).await;
    assert!(matches!(
        ro_raw.compact_raw_dataset("items", &cancel).await,
        Err(LanceError::MutationPermissionDenied { .. })
    ));
    assert!(matches!(
        ro_raw
            .create_raw_index(
                "items",
                "id",
                Some("id_idx"),
                &IndexBuildSpec::BTree,
                &cancel
            )
            .await,
        Err(LanceError::MutationPermissionDenied { .. })
    ));
    assert!(matches!(
        ro_raw.drop_raw_index("items", "id_idx", &cancel).await,
        Err(LanceError::MutationPermissionDenied { .. })
    ));
    assert!(matches!(
        ro_raw
            .optimize_raw_indices("items", &[], false, &cancel)
            .await,
        Err(LanceError::MutationPermissionDenied { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_lance_compaction_indexing_and_version_cleanup_end_to_end() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::RawLance).await;
    let cancel = CancellationToken::new();

    // Create multiple fragments and versions on the standalone raw .lance dataset.
    append_row(&adapter, 4, "fourth").await;
    append_row(&adapter, 5, "fifth").await;
    append_row(&adapter, 6, "sixth").await;
    assert_eq!(retained_versions(&adapter).await, vec![1, 2, 3, 4]);

    // 1. Compaction directly on Inner::Raw via tracked job.
    let jobs = MaintenanceJobs::new();
    let (target, cancel_semantics) = adapter.job_target("items");
    assert_eq!(cancel_semantics, CancelSemantics::LocalBestEffort);
    let job = jobs.enqueue(
        target,
        MaintenanceOperation::Catalog(CatalogIntent::CompactTable {
            table: "items".to_owned(),
        }),
        cancel_semantics,
    );
    let finished = adapter
        .run_raw_compaction_job(&jobs, job.id, "items")
        .await
        .unwrap();
    assert_eq!(finished.status, JobStatus::Succeeded);
    let Some(JobReceipt::Catalog(compact_receipt)) = finished.receipt else {
        panic!("expected catalog receipt for raw compaction");
    };
    assert!(
        compact_receipt.new_version.unwrap() > compact_receipt.previous_version.unwrap(),
        "compaction should advance dataset version when merging multiple fragments"
    );
    let overview = adapter
        .describe_table("items", None, &cancel)
        .await
        .unwrap();
    assert_eq!(overview.rows, RowCount::Exact(6));

    // 2. Create scalar BTree index and full-text index directly on Inner::Raw.
    let btree_receipt = adapter
        .create_raw_index(
            "items",
            "id",
            Some("raw_id_btree"),
            &IndexBuildSpec::BTree,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(btree_receipt.index_name.as_deref(), Some("raw_id_btree"));
    assert!(btree_receipt.new_version > btree_receipt.previous_version);

    let fts_receipt = adapter
        .create_raw_index(
            "items",
            "label",
            Some("raw_label_fts"),
            &IndexBuildSpec::FullText,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(fts_receipt.index_name.as_deref(), Some("raw_label_fts"));

    let listed = adapter.indexes("items", None, &cancel).await.unwrap();
    let names: Vec<&str> = listed.indices.iter().map(|i| i.name.as_str()).collect();
    assert!(names.contains(&"raw_id_btree"), "{names:?}");
    assert!(names.contains(&"raw_label_fts"), "{names:?}");

    // 3. Append a new row and optimize (refresh) indices on Inner::Raw.
    append_row(&adapter, 7, "seventh").await;
    let opt_receipt = adapter
        .optimize_raw_indices("items", &["raw_id_btree".to_owned()], false, &cancel)
        .await
        .unwrap();
    assert!(opt_receipt.new_version >= opt_receipt.previous_version);

    // 4. Drop indices directly on Inner::Raw.
    let drop_receipt = adapter
        .drop_raw_index("items", "raw_id_btree", &cancel)
        .await
        .unwrap();
    assert!(drop_receipt.new_version > drop_receipt.previous_version);
    let after_drop = adapter.indexes("items", None, &cancel).await.unwrap();
    assert!(
        !after_drop.indices.iter().any(|i| i.name == "raw_id_btree"),
        "dropped index must be removed"
    );

    // 5. Execute old-version cleanup on Inner::Raw, protecting a tagged version.
    adapter
        .create_tag("items", "keep-v2", RefSelector::Version(2), &cancel)
        .await
        .unwrap();
    let plan = adapter
        .plan_version_cleanup(
            CleanupRequest::new("items", CleanupRetention::KeepLatest(1)),
            &cancel,
        )
        .await
        .unwrap();
    assert!(plan.dry_run.versions >= 1);
    let cleanup_receipt = adapter
        .execute_version_cleanup(CleanupConfirmation::for_plan(&plan, "items"), &cancel)
        .await
        .unwrap();
    assert_eq!(cleanup_receipt.removed.versions, plan.dry_run.versions);

    let remaining = retained_versions(&adapter).await;
    assert!(
        remaining.contains(&2),
        "tagged version 2 must survive cleanup: {remaining:?}"
    );
    assert!(
        remaining.contains(&cleanup_receipt.head_version),
        "head version must survive cleanup: {remaining:?}"
    );
    assert!(
        !remaining.contains(&1),
        "untagged version 1 should be pruned: {remaining:?}"
    );
}
