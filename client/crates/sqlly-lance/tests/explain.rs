//! First-class plan evidence and adapter-level read capability enforcement (spec §8.2).

mod common;

use common::{Fixture, audit, embedded_fixture, raw_fixture, snapshot};
use futures::TryStreamExt;
use sqlly_lance::*;

async fn adapters() -> Vec<(Fixture, LanceAdapter)> {
    let raw = raw_fixture().await;
    let raw_adapter = LanceAdapter::open_raw(&raw.dataset).await.unwrap();
    let embedded = embedded_fixture().await;
    let embedded_adapter = LanceAdapter::open_embedded(&embedded.root).await.unwrap();
    vec![(raw, raw_adapter), (embedded, embedded_adapter)]
}

fn search(mode: SearchMode) -> SearchRequest {
    let mut request = SearchRequest::new("items", "embedding", vec![0.0, 0.0]);
    request.k = 3;
    request.mode = mode;
    request.filter = Some("group_id = 1".to_owned());
    request
}

fn engine_source(adapter: &LanceAdapter) -> PlanSource {
    match adapter.backend() {
        BackendKind::RawLance => PlanSource::LanceScanner,
        BackendKind::EmbeddedLanceDb => PlanSource::LanceDbQuery,
    }
}

/// DataFusion and Lance both print runtime metrics as `metrics=[...]` in analyzed plans.
fn has_runtime_metrics(plan: &str) -> bool {
    plan.contains("metrics=[")
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_only_explain_never_executes_and_keeps_raw_engine_text() {
    for (fixture, adapter) in adapters().await {
        let before = snapshot(&fixture.root);
        let cancel = CancellationToken::new();
        let targets = [
            (
                ExplainTarget::Scan(ScanRequest::new("items")),
                ExplainTargetKind::Scan,
            ),
            (
                ExplainTarget::Search(search(SearchMode::Exact)),
                ExplainTargetKind::ExactSearch,
            ),
            (
                ExplainTarget::Search(search(SearchMode::Approximate)),
                ExplainTargetKind::ApproximateSearch,
            ),
        ];
        for (target, kind) in targets {
            let evidence = audit(&fixture.root, &before, async {
                adapter
                    .explain(ExplainRequest::plan(target.clone()), &cancel)
                    .await
                    .unwrap()
            })
            .await;
            assert_eq!(evidence.target, kind);
            assert_eq!(evidence.source, engine_source(&adapter));
            assert!(!evidence.analyze);
            assert_eq!(evidence.sections.len(), 1);
            assert_eq!(evidence.sections[0].plan_type, "physical_plan");
            assert!(!evidence.sections[0].plan.trim().is_empty());
            assert!(
                !has_runtime_metrics(&evidence.raw_plan),
                "a plan-only explain must not run the query:\n{}",
                evidence.raw_plan
            );
            assert!(evidence.raw_plan.contains(&evidence.sections[0].plan));
            assert_eq!(evidence.run.backend, adapter.backend());
            assert_eq!(evidence.run.tables[0].table, "items");
        }
        // An ANN plan for this indexed column names the vector index search; exact does not.
        let ann = adapter
            .explain(
                ExplainRequest::plan(ExplainTarget::Search(search(SearchMode::Approximate))),
                &cancel,
            )
            .await
            .unwrap();
        let exact = adapter
            .explain(
                ExplainRequest::plan(ExplainTarget::Search(search(SearchMode::Exact))),
                &cancel,
            )
            .await
            .unwrap();
        assert_ne!(ann.raw_plan, exact.raw_plan);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_explain_uses_datafusion_sections_and_analyze_is_distinct() {
    for (fixture, adapter) in adapters().await {
        let before = snapshot(&fixture.root);
        let cancel = CancellationToken::new();
        let sql = SqlRequest::new(
            "SELECT group_id, count(*) AS n FROM items GROUP BY group_id",
            vec![SqlTable::new("items")],
        );
        let plan = audit(&fixture.root, &before, async {
            adapter
                .explain(
                    ExplainRequest::plan(ExplainTarget::Sql(sql.clone())),
                    &cancel,
                )
                .await
                .unwrap()
        })
        .await;
        assert_eq!(plan.source, PlanSource::DataFusion);
        assert_eq!(plan.target, ExplainTargetKind::Sql);
        assert!(!plan.analyze);
        let types: Vec<&str> = plan
            .sections
            .iter()
            .map(|section| section.plan_type.as_str())
            .collect();
        assert!(types.contains(&"logical_plan"), "{types:?}");
        assert!(types.contains(&"physical_plan"), "{types:?}");
        assert!(!has_runtime_metrics(&plan.raw_plan), "{}", plan.raw_plan);

        let analyzed = audit(&fixture.root, &before, async {
            adapter
                .explain(
                    ExplainRequest::analyze(ExplainTarget::Sql(sql.clone())),
                    &cancel,
                )
                .await
                .unwrap()
        })
        .await;
        assert!(analyzed.analyze);
        assert_eq!(analyzed.source, PlanSource::DataFusion);
        assert!(
            has_runtime_metrics(&analyzed.raw_plan),
            "{}",
            analyzed.raw_plan
        );
        assert_eq!(analyzed.run.tables[0].version, plan.run.tables[0].version);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn engine_analyze_runs_only_when_requested_and_reports_metrics() {
    for (fixture, adapter) in adapters().await {
        let before = snapshot(&fixture.root);
        let cancel = CancellationToken::new();
        for target in [
            ExplainTarget::Scan(ScanRequest::new("items")),
            ExplainTarget::Search(search(SearchMode::Approximate)),
        ] {
            let evidence = audit(&fixture.root, &before, async {
                adapter
                    .explain(ExplainRequest::analyze(target), &cancel)
                    .await
                    .unwrap()
            })
            .await;
            assert!(evidence.analyze);
            assert!(!evidence.verbose);
            assert_eq!(evidence.sections[0].plan_type, "analyzed_physical_plan");
            assert!(
                has_runtime_metrics(&evidence.raw_plan),
                "{}",
                evidence.raw_plan
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_rejects_explain_statements_and_invalid_targets() {
    let fixture = raw_fixture().await;
    let adapter = LanceAdapter::open_raw(&fixture.dataset).await.unwrap();
    let cancel = CancellationToken::new();
    let nested = SqlRequest::new("EXPLAIN SELECT * FROM items", vec![SqlTable::new("items")]);
    assert!(matches!(
        adapter
            .explain(ExplainRequest::plan(ExplainTarget::Sql(nested)), &cancel)
            .await,
        Err(LanceError::InvalidInput { .. })
    ));
    let mut zero_k = search(SearchMode::Exact);
    zero_k.k = 0;
    assert!(
        adapter
            .explain(ExplainRequest::plan(ExplainTarget::Search(zero_k)), &cancel)
            .await
            .is_err()
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        adapter
            .explain(
                ExplainRequest::analyze(ExplainTarget::Scan(ScanRequest::new("items"))),
                &cancelled
            )
            .await,
        Err(LanceError::Cancelled)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn search_side_effect_plan_capture_still_records_ann_plans() {
    for (_fixture, adapter) in adapters().await {
        let result = adapter
            .search(search(SearchMode::Approximate), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.provenance.execution, SearchExecution::Ann);
        assert!(result.provenance.execution_plan.is_some());
        let rows: usize = result
            .stream
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert!(rows > 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_paths_enforce_capabilities_in_the_adapter() {
    let fixture = embedded_fixture().await;
    let cancel = CancellationToken::new();
    let open = || LanceAdapter::open_embedded(&fixture.root);

    // Unsupported: typed UnsupportedOperation carrying the recorded reason.
    let mut adapter = open().await.unwrap();
    adapter
        .restrict_capability(
            CapabilityKind::SqlSelect,
            CapabilityState::Unsupported,
            "SQL is off for this profile",
        )
        .unwrap();
    let error = adapter
        .execute_sql(
            SqlRequest::new("SELECT 1 AS one FROM items", vec![SqlTable::new("items")]),
            cancel.clone(),
        )
        .await
        .unwrap_err();
    let LanceError::UnsupportedOperation { reason, .. } = &error else {
        panic!("expected unsupported, got {error:?}");
    };
    assert!(reason.contains("SQL is off"), "{reason}");
    let explain_sql = adapter
        .explain(
            ExplainRequest::plan(ExplainTarget::Sql(SqlRequest::new(
                "SELECT 1 AS one FROM items",
                vec![SqlTable::new("items")],
            ))),
            &cancel,
        )
        .await;
    assert!(matches!(
        explain_sql,
        Err(LanceError::UnsupportedOperation { .. })
    ));

    // PermissionDenied: a typed read denial, never the write opt-in error.
    let mut adapter = open().await.unwrap();
    adapter
        .restrict_capability(
            CapabilityKind::BoundedScan,
            CapabilityState::PermissionDenied,
            "the profile hides row data",
        )
        .unwrap();
    for error in [
        adapter
            .scan(ScanRequest::new("items"), cancel.clone())
            .await
            .unwrap_err(),
        adapter
            .explain(
                ExplainRequest::analyze(ExplainTarget::Scan(ScanRequest::new("items"))),
                &cancel,
            )
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, LanceError::PermissionDenied { .. }),
            "{error:?}"
        );
    }

    // ServerManaged and Unknown on metadata and search paths.
    let mut adapter = open().await.unwrap();
    adapter
        .restrict_capability(
            CapabilityKind::VersionMetadata,
            CapabilityState::ServerManaged,
            "the service owns version history",
        )
        .unwrap();
    adapter
        .restrict_capability(
            CapabilityKind::IndexMetadata,
            CapabilityState::Unknown,
            "index listing is unverified (preview)",
        )
        .unwrap();
    adapter
        .restrict_capability(
            CapabilityKind::ApproximateSearch,
            CapabilityState::PermissionDenied,
            "ANN is disabled",
        )
        .unwrap();
    assert!(matches!(
        adapter.versions("items", &cancel).await,
        Err(LanceError::ServerManaged { .. })
    ));
    let error = adapter.indexes("items", None, &cancel).await.unwrap_err();
    assert!(
        matches!(&error, LanceError::UnsupportedOperation { reason, .. } if reason.contains("preview")),
        "{error:?}"
    );
    assert!(matches!(
        adapter
            .search(search(SearchMode::Approximate), cancel.clone())
            .await,
        Err(LanceError::PermissionDenied { .. })
    ));
    // Exact search is a separate capability and still works.
    adapter
        .search(search(SearchMode::Exact), cancel.clone())
        .await
        .unwrap();

    // A restriction can never widen a capability.
    assert!(
        adapter
            .restrict_capability(CapabilityKind::Mutations, CapabilityState::Supported, "")
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_capability_gates_every_target() {
    let fixture = raw_fixture().await;
    let mut adapter = LanceAdapter::open_raw(&fixture.dataset).await.unwrap();
    adapter
        .restrict_capability(
            CapabilityKind::Explain,
            CapabilityState::Unknown,
            "plans are unverified here (preview)",
        )
        .unwrap();
    let cancel = CancellationToken::new();
    for target in [
        ExplainTarget::Scan(ScanRequest::new("items")),
        ExplainTarget::Search(search(SearchMode::Exact)),
        ExplainTarget::Sql(SqlRequest::new(
            "SELECT id FROM items",
            vec![SqlTable::new("items")],
        )),
    ] {
        assert!(matches!(
            adapter.explain(ExplainRequest::plan(target), &cancel).await,
            Err(LanceError::UnsupportedOperation { .. })
        ));
    }
    // SQL `EXPLAIN` text through execute_sql is gated by the same capability.
    assert!(matches!(
        adapter
            .execute_sql(
                SqlRequest::new("EXPLAIN SELECT id FROM items", vec![SqlTable::new("items")]),
                cancel.clone(),
            )
            .await,
        Err(LanceError::UnsupportedOperation { .. })
    ));
}
