#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod fixtures;

use common::snapshot;
use fixtures::{batch, commit, fixture, read_only, writable};
use sqlly_lance::history::{CleanupRequest, CleanupRetention, HistoryLossNotice};
use sqlly_lance::index_estimate::{EstimateMethod, EstimateUnavailable};
use sqlly_lance::*;

async fn append(adapter: &LanceAdapter, id: i32) {
    commit(
        adapter,
        MutationIntent::append("items", vec![batch(&[id], &["more"])]),
    )
    .await;
}

async fn retained(adapter: &LanceAdapter) -> Vec<u64> {
    let mut versions: Vec<u64> = adapter
        .versions("items", &CancellationToken::new())
        .await
        .unwrap()
        .versions
        .iter()
        .map(|version| version.version)
        .collect();
    versions.sort_unstable();
    versions
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_is_planned_first_protects_tags_and_needs_typed_confirmation() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    for id in [4, 5, 6] {
        append(&adapter, id).await;
    }
    adapter
        .create_tag("items", "keep-me", RefSelector::Version(2), &cancel)
        .await
        .unwrap();
    assert_eq!(retained(&adapter).await, vec![1, 2, 3, 4]);

    let before = snapshot(&fixture.root);
    let plan = adapter
        .plan_version_cleanup(
            CleanupRequest::new("items", CleanupRetention::KeepLatest(1)),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(snapshot(&fixture.root), before, "planning deleted files");
    assert_eq!(plan.observed_head_version, 4);
    assert_eq!(plan.policy.before_version, Some(4));
    assert_eq!(plan.versions_selected_by_policy, vec![1, 2, 3]);
    assert_eq!(plan.protected_tags.len(), 1);
    assert_eq!(plan.protected_tags[0].version, 2);
    assert_eq!(
        plan.history_loss,
        HistoryLossNotice::RemovedVersionsCannotBeCheckedOutOrRestored
    );
    assert!(plan.dry_run.versions >= 1);

    let wrong_name = adapter
        .execute_version_cleanup(CleanupConfirmation::for_plan(&plan, "ITEMS"), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(wrong_name, LanceError::InvalidApproval { .. }));
    assert_eq!(snapshot(&fixture.root), before);

    let plan = adapter
        .plan_version_cleanup(
            CleanupRequest::new("items", CleanupRetention::KeepLatest(1)),
            &cancel,
        )
        .await
        .unwrap();
    let confirmation = CleanupConfirmation::for_plan(&plan, "items");
    let receipt = adapter
        .execute_version_cleanup(confirmation.clone(), &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.head_version, 4);
    assert_eq!(receipt.removed.versions, plan.dry_run.versions);
    let remaining = retained(&adapter).await;
    assert!(
        remaining.contains(&2),
        "tagged version survives: {remaining:?}"
    );
    assert!(remaining.contains(&4), "head survives: {remaining:?}");
    assert!(!remaining.contains(&1) && !remaining.contains(&3));
    let replay = adapter
        .execute_version_cleanup(confirmation, &cancel)
        .await
        .unwrap_err();
    assert!(matches!(replay, LanceError::InvalidApproval { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_rejects_stale_plans_and_read_only_profiles() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::RawLance).await;
    let cancel = CancellationToken::new();
    append(&adapter, 4).await;
    let plan = adapter
        .plan_version_cleanup(
            CleanupRequest::new("items", CleanupRetention::BeforeVersion(2)),
            &cancel,
        )
        .await
        .unwrap();
    append(&adapter, 5).await;
    let stale = adapter
        .execute_version_cleanup(CleanupConfirmation::for_plan(&plan, "items"), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(stale, LanceError::StaleHead { .. }));
    assert_eq!(retained(&adapter).await, vec![1, 2, 3]);

    let reader = read_only(&fixture, BackendKind::RawLance).await;
    let denied = reader
        .plan_version_cleanup(
            CleanupRequest::new("items", CleanupRetention::KeepLatest(1)),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        LanceError::MutationPermissionDenied { .. }
    ));
    assert!(
        adapter
            .plan_version_cleanup(
                CleanupRequest::new("items", CleanupRetention::KeepLatest(0)),
                &cancel,
            )
            .await
            .is_err()
    );
}

async fn create_id_index(adapter: &LanceAdapter) {
    let cancel = CancellationToken::new();
    let preview = adapter
        .preview_catalog_action(
            CatalogIntent::CreateIndex {
                table: "items".to_owned(),
                column: "id".to_owned(),
                name: Some("id_btree".to_owned()),
                spec: IndexBuildSpec::BTree,
            },
            &cancel,
        )
        .await
        .unwrap();
    adapter
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn index_refresh_runs_as_a_tracked_job() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    create_id_index(&adapter).await;
    append(&adapter, 4).await;

    let intent = CatalogIntent::OptimizeIndices {
        table: "items".to_owned(),
        index_names: vec!["id_btree".to_owned()],
        retrain: false,
    };
    let unknown = adapter
        .preview_catalog_action(
            CatalogIntent::OptimizeIndices {
                table: "items".to_owned(),
                index_names: vec!["missing".to_owned()],
                retrain: false,
            },
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(unknown, LanceError::InvalidInput { .. }));
    let preview = adapter
        .preview_catalog_action(intent.clone(), &cancel)
        .await
        .unwrap();

    let jobs = MaintenanceJobs::new();
    let (target, semantics) = adapter.job_target("items");
    assert_eq!(semantics, CancelSemantics::LocalBestEffort);
    let job = jobs.enqueue(target, MaintenanceOperation::Catalog(intent), semantics);
    assert_eq!(job.status, JobStatus::Queued);
    let finished = adapter
        .run_catalog_job(
            &jobs,
            job.id,
            ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        finished.status,
        JobStatus::Succeeded,
        "{:?}",
        finished.error
    );
    assert!(finished.started_at.is_some() && finished.finished_at.is_some());
    let Some(JobReceipt::Catalog(receipt)) = finished.receipt else {
        panic!("expected a catalog receipt");
    };
    assert!(receipt.new_version > receipt.previous_version);
    let index = adapter
        .indexes("items", None, &cancel)
        .await
        .unwrap()
        .indices
        .into_iter()
        .find(|index| index.name == "id_btree")
        .unwrap();
    if let Some(unindexed) = index.unindexed_rows {
        assert_eq!(unindexed, 0);
    }
    assert!(
        jobs.run(job.id, |_| async { unreachable!() })
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_states_follow_cancel_semantics() {
    let jobs = MaintenanceJobs::new();
    let target = JobTarget {
        backend: BackendKind::RawLance,
        path: "/tmp/items.lance".into(),
        table: "items".to_owned(),
    };
    let operation = || MaintenanceOperation::VersionCleanup {
        retention: CleanupRetention::KeepLatest(1),
    };

    let queued = jobs.enqueue(
        target.clone(),
        operation(),
        CancelSemantics::LocalBestEffort,
    );
    assert_eq!(
        jobs.request_cancel(queued.id).unwrap(),
        JobStatus::CancelRequested
    );
    let job = jobs
        .run(queued.id, |_| async {
            unreachable!("cancelled jobs never start")
        })
        .await
        .unwrap();
    assert_eq!(job.status, JobStatus::Failed);
    assert!(job.started_at.is_none());

    let running = jobs.enqueue(
        target.clone(),
        operation(),
        CancelSemantics::LocalBestEffort,
    );
    let registry = jobs.clone();
    let id = running.id;
    let job = jobs
        .run(id, |cancellation| async move {
            assert_eq!(registry.get(id).unwrap().status, JobStatus::Running);
            registry.request_cancel(id).unwrap();
            assert_eq!(registry.get(id).unwrap().status, JobStatus::CancelRequested);
            cancellation.cancelled().await;
            Err(LanceError::Cancelled)
        })
        .await
        .unwrap();
    assert_eq!(
        job.status,
        JobStatus::Unknown,
        "a mid-run cancel cannot prove nothing committed"
    );
    assert_eq!(jobs.request_cancel(id).unwrap(), JobStatus::Unknown);

    let failing = jobs.enqueue(
        target.clone(),
        operation(),
        CancelSemantics::LocalBestEffort,
    );
    let job = jobs
        .run(failing.id, |_| async {
            Err(LanceError::StaleHead {
                expected: 1,
                actual: 2,
            })
        })
        .await
        .unwrap();
    assert_eq!(job.status, JobStatus::Failed);

    let pinned = jobs.enqueue(target, operation(), CancelSemantics::NotCancellable);
    assert!(jobs.request_cancel(pinned.id).is_err());
    assert_eq!(jobs.list().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_estimates_exist_only_when_measured() {
    let fixture = fixture().await;
    let adapter = read_only(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    let scratch = fixture._temp.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let before = snapshot(&fixture.root);

    let mut request =
        IndexBuildEstimateRequest::new("items", "id", IndexBuildSpec::BTree, &scratch);
    request.sample_rows = 2;
    let IndexBuildEstimate::Measured {
        sample_rows,
        total_rows,
        estimated_total,
        measured,
        method,
    } = adapter
        .estimate_index_build(request.clone(), &cancel)
        .await
        .unwrap()
    else {
        panic!("expected a measured estimate");
    };
    assert_eq!((sample_rows, total_rows), (2, 3));
    assert_eq!(method, EstimateMethod::LinearExtrapolationFromSample);
    assert!(estimated_total >= measured);

    request.sample_rows = 100;
    let whole = adapter
        .estimate_index_build(request, &cancel)
        .await
        .unwrap();
    assert!(matches!(
        whole,
        IndexBuildEstimate::Measured {
            method: EstimateMethod::MeasuredWholeTable,
            ..
        }
    ));

    let too_small = adapter
        .estimate_index_build(
            IndexBuildEstimateRequest::new(
                "items",
                "embedding",
                IndexBuildSpec::IvfFlat {
                    num_partitions: 8,
                    metric: DistanceMetric::L2,
                },
                &scratch,
            ),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        too_small,
        IndexBuildEstimate::Unavailable(EstimateUnavailable::SampleTooSmall {
            sample_rows: 3,
            required_rows: 8,
        })
    );
    assert!(
        adapter
            .estimate_index_build(
                IndexBuildEstimateRequest::new("items", "id", IndexBuildSpec::BTree, &fixture.root),
                &cancel,
            )
            .await
            .is_err(),
        "scratch inside the dataset is refused"
    );
    assert_eq!(
        std::fs::read_dir(&scratch).unwrap().count(),
        0,
        "scratch cleaned up"
    );
    assert_eq!(
        snapshot(&fixture.root),
        before,
        "estimates never write to the source"
    );
}

async fn overview(backend: BackendKind) {
    let fixture = fixture().await;
    let adapter = writable(&fixture, backend).await;
    let cancel = CancellationToken::new();
    append(&adapter, 4).await;
    let head = adapter
        .describe_table("items", None, &cancel)
        .await
        .unwrap();
    assert_eq!(head.resolved_version, 2);
    assert_eq!(head.rows, RowCount::Exact(4));
    assert!(matches!(head.data_size, DataSize::CurrentVersionDataFiles(bytes) if bytes > 0));
    assert!(head.storage_location.contains("items.lance"));
    assert!(head.last_updated.is_some());
    assert!(head.format_version.is_some());
    assert_eq!(head.fragment_count, Some(2));
    assert_eq!(head.index_count, Some(0));
    assert_eq!(head.schema.arrow_schema.fields().len(), 3);

    let first = adapter
        .describe_table("items", Some(1), &cancel)
        .await
        .unwrap();
    assert_eq!(first.resolved_version, 1);
    assert_eq!(first.rows, RowCount::Exact(3));
    assert!(first.last_updated <= head.last_updated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_overview() {
    overview(BackendKind::RawLance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_table_overview() {
    overview(BackendKind::EmbeddedLanceDb).await;
}
