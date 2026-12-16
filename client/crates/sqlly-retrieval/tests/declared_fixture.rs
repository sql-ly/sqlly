use std::collections::BTreeMap;

use sqlly_retrieval::{
    AssertionStatus, DatasetId, DatasetRef, DatasetSelector, EvaluationSuite, ForbiddenDocument,
    JudgedQuery, Judgment, LATENCY_P95_NANOS, LatencyMeasurement, PRECISION_AT_K, QueryId,
    RECALL_AT_K, RecordId, RegressionAssertion, ReplayBundle, RequiredDocument, ResolvedDataset,
    RunId, RunProvenance, SearchHit, SearchInput, SearchIntent, SearchOutcome, SearchRun, SuiteId,
};

fn fixture_run(run_id: &str, hits: Vec<SearchHit>, nanos: u64) -> SearchRun {
    let dataset = DatasetRef::new(
        DatasetId::from("synthetic-fixture-dataset"),
        "fixture-connection".into(),
        "declared_chunks",
        DatasetSelector::Version(1),
    );
    SearchRun::new(
        RunId::from(run_id),
        QueryId::from("fixture-query"),
        SearchIntent::full_text(dataset, "synthetic declared query", 2),
        ResolvedDataset::new(DatasetId::from("synthetic-fixture-dataset"), 1),
        RunProvenance::FixtureDeclared {
            fixture_id: "inline-synthetic-v1".into(),
        },
        Some(LatencyMeasurement::fixture_declared(nanos)),
        SearchOutcome::succeeded(hits),
        Vec::new(),
    )
    .unwrap()
}

fn fixture_suite() -> EvaluationSuite {
    let mut query = JudgedQuery::new(
        QueryId::from("fixture-query"),
        DatasetId::from("synthetic-fixture-dataset"),
        SearchInput::Text("synthetic declared query".into()),
        2,
    );
    for (record_id, grade) in [("A", 1), ("B", 0), ("C", 1)] {
        query
            .judgments
            .insert(RecordId::from(record_id), Judgment::fixture_declared(grade));
    }
    query.required.push(RequiredDocument {
        record_id: RecordId::from("A"),
        top_k: 2,
    });
    query.forbidden.push(ForbiddenDocument {
        record_id: RecordId::from("D"),
        top_k: 2,
    });
    let mut suite = EvaluationSuite::new(
        SuiteId::from("synthetic-suite"),
        "Synthetic declared results; not benchmark evidence",
        vec![query],
    );
    suite.assertions.push(RegressionAssertion::MinimumQuality {
        metric: PRECISION_AT_K.into(),
        minimum: 1.0,
    });
    suite
        .assertions
        .push(RegressionAssertion::MaximumRegression {
            metric: RECALL_AT_K.into(),
            maximum_drop: 0.0,
        });
    suite.assertions.push(RegressionAssertion::NoErrors);
    suite
}

fn fixture_bundle() -> ReplayBundle {
    let mut candidate_runs = BTreeMap::new();
    candidate_runs.insert(
        QueryId::from("fixture-query"),
        fixture_run(
            "fixture-candidate",
            vec![
                SearchHit::unranked_score(RecordId::from("A")),
                SearchHit::unranked_score(RecordId::from("C")),
            ],
            10,
        ),
    );
    let mut baseline_runs = BTreeMap::new();
    baseline_runs.insert(
        QueryId::from("fixture-query"),
        fixture_run(
            "fixture-baseline",
            vec![
                SearchHit::unranked_score(RecordId::from("A")),
                SearchHit::unranked_score(RecordId::from("B")),
            ],
            20,
        ),
    );
    ReplayBundle::new(fixture_suite(), candidate_runs, baseline_runs).unwrap()
}

#[test]
fn declared_fixture_replays_portably_without_becoming_benchmark_evidence() {
    let bundle = fixture_bundle();
    let expected = bundle.replay().unwrap();
    assert!(expected.gate_passed());
    assert_eq!(
        expected.aggregate.metrics.get(PRECISION_AT_K).value,
        Some(1.0)
    );
    assert!(
        expected
            .assertions
            .iter()
            .all(|assertion| assertion.status == AssertionStatus::Passed)
    );
    assert_eq!(expected.aggregate.measured_latency_sample_count, 0);
    let latency = expected.aggregate.metrics.get(LATENCY_P95_NANOS);
    assert!(latency.is_not_applicable());
    assert!(latency.reason.unwrap().contains("not benchmark evidence"));

    let json = bundle.to_json_pretty().unwrap();
    assert!(json.contains("fixture_declared"));
    assert!(json.contains("inline-synthetic-v1"));
    let decoded = ReplayBundle::from_json(&json).unwrap();
    assert_eq!(decoded, bundle);
    assert!(decoded.verify(&expected).unwrap());
    assert_eq!(decoded.replay().unwrap(), expected);
    let serialized_again = decoded.to_json_pretty().unwrap();
    assert_eq!(
        json.replace("\r\n", "\n"),
        serialized_again.replace("\r\n", "\n")
    );

    let future_json = json.replacen("\"schema_version\": 1", "\"schema_version\": 99", 1);
    assert!(ReplayBundle::from_json(&future_json).is_err());
}

#[test]
fn an_unknown_assertion_metric_is_na_and_cannot_pass_the_gate() {
    let bundle = fixture_bundle();
    let mut suite = fixture_suite();
    suite.assertions.push(RegressionAssertion::MinimumQuality {
        metric: "future_quality_metric".into(),
        minimum: 0.0,
    });
    let evaluation =
        sqlly_retrieval::evaluate_suite(&suite, &bundle.candidate_runs, &bundle.baseline_runs)
            .unwrap();
    let unknown = evaluation
        .assertions
        .iter()
        .find(|assertion| {
            matches!(
                &assertion.assertion,
                RegressionAssertion::MinimumQuality { metric, .. }
                    if metric == "future_quality_metric"
            )
        })
        .unwrap();
    assert_eq!(unknown.status, AssertionStatus::NotApplicable);
    assert!(unknown.observed.is_not_applicable());
    assert!(!evaluation.gate_passed());
}
