use sqlly_retrieval::detective::CHECK_EXACT_RANK;
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetSelector, EmbeddingSpaceId, FilterSpec, Modality,
    ModelId, RunId, RunProvenance, SearchHit, SearchOutcome, VectorNormalization,
};

use super::*;
use crate::lance::view_model::OperationPhase;

fn run() -> SearchRun {
    let dataset = DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(7),
    );
    let model = ModelRef::new(
        ModelId::from("model"),
        "test",
        "model",
        "revision",
        Modality::Text,
        2,
        VectorNormalization::None,
        EmbeddingSpaceId::from("space"),
    );
    let mut config = SearchIntent::raw_vector(
        dataset,
        model.clone(),
        "embedding",
        VectorMetric::Euclidean,
        vec![0.0, 1.0],
        5,
    );
    config.filters = vec![FilterSpec {
        expression: "tenant = 1".into(),
        stage: FilterStage::PreFilter,
    }];
    let resolved = ResolvedDataset::new(DatasetId::from("dataset"), 7)
        .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus"));
    SearchRun::new(
        RunId::from("run"),
        QueryId::from("query"),
        config,
        resolved,
        RunProvenance::FixtureDeclared {
            fixture_id: "detective-view-model".into(),
        },
        None,
        SearchOutcome::succeeded(vec![SearchHit::unranked_score("record".into())]),
        Vec::new(),
    )
    .unwrap()
}

#[test]
fn pasted_vector_is_bounded_and_uses_the_frozen_dataset_version() {
    let mut form = DetectiveForm::new(VectorQueryTemplate::from_run(&run()).unwrap());
    form.vector_json = "[0.25, -2]".into();
    form.top_k = "25".into();
    form.execution = ExecutionMode::Approximate;
    let request = form.search_request().unwrap();
    assert_eq!(request.config.top_k, 25);
    assert_eq!(request.config.execution, ExecutionMode::Approximate);
    assert_eq!(request.config.input, SearchInput::Vector(vec![0.25, -2.0]));
    assert_eq!(request.config.dataset.selector, DatasetSelector::Version(7));
    form.vector_json = "[1]".into();
    assert!(matches!(
        form.search_request(),
        Err(DetectiveValidation::Vector(
            VectorInputError::DimensionMismatch { .. }
        ))
    ));
}

#[test]
fn text_and_row_queries_resolve_through_the_shared_embedder_rules() {
    use crate::lance::query_input_model::EmbedderKind;
    let mut form = DetectiveForm::new(VectorQueryTemplate::from_run(&run()).unwrap());
    assert_eq!(form.query_source(), Ok(None));
    form.query_mode = Some(QueryInputMode::TextToVector);
    form.query_text = "  refund ".into();
    assert_eq!(
        form.query_source(),
        Err(DetectiveValidation::Embedder(EmbedderIssue::NotConfigured))
    );
    // The fixture model's provider is `test`, so no runtime can match it.
    form.embedder.kind = EmbedderKind::Ollama;
    form.embedder.model_name = "model".into();
    assert!(matches!(
        form.query_source(),
        Err(DetectiveValidation::Embedder(
            EmbedderIssue::ProviderMismatch { .. }
        ))
    ));
    form.template.model.provider = "ollama:model".into();
    match form.query_source().unwrap() {
        Some(DetectiveQuerySource::Text { text, embedder }) => {
            assert_eq!(text, "refund");
            assert_eq!(embedder.model, form.template.model);
        }
        other => panic!("unexpected source {other:?}"),
    }
    form.query_text = " ".into();
    assert_eq!(
        form.query_source(),
        Err(DetectiveValidation::QueryText {
            max: MAX_DETECTIVE_QUERY_TEXT_CHARS
        })
    );
    form.query_mode = Some(QueryInputMode::SimilarToRow);
    assert_eq!(
        form.query_source(),
        Err(DetectiveValidation::SourceRecordId)
    );
    form.query_record_id = "doc-9".into();
    assert_eq!(
        form.query_source(),
        Ok(Some(DetectiveQuerySource::Row {
            record_id: "doc-9".into(),
            id_column: "id".into(),
        }))
    );
    form.use_resolved_vector(&[0.5, -1.0]);
    let request = form.search_request().unwrap();
    assert_eq!(request.config.input, SearchInput::Vector(vec![0.5, -1.0]));
    assert_eq!(request.config.mode, SearchMode::RawVector);
}

#[test]
fn counterfactual_changes_exactly_one_parameter() {
    let original = run();
    let top_k = isolate_counterfactual(
        &original,
        CounterfactualParameter::TopK,
        "9",
        ExecutionMode::Approximate,
        FilterStage::PostFilter,
        "",
    )
    .unwrap();
    let mut expected = original.config().clone();
    expected.top_k = 9;
    assert_eq!(top_k.config, expected);

    let execution = isolate_counterfactual(
        &original,
        CounterfactualParameter::Execution,
        "1",
        ExecutionMode::Approximate,
        FilterStage::PostFilter,
        "",
    )
    .unwrap();
    let mut expected = original.config().clone();
    expected.execution = ExecutionMode::Approximate;
    assert_eq!(execution.config, expected);

    let filter = isolate_counterfactual(
        &original,
        CounterfactualParameter::FilterStage,
        "1",
        ExecutionMode::Approximate,
        FilterStage::PostFilter,
        "",
    )
    .unwrap();
    let mut expected = original.config().clone();
    expected.filters[0].stage = FilterStage::PostFilter;
    assert_eq!(filter.config, expected);
}

#[test]
fn filter_value_counterfactual_edits_only_the_predicate_value() {
    let original = run();
    assert_eq!(editable_filter(&original), Some("tenant = 1"));
    assert_eq!(initial_filter_values(&original), "1");
    let request = isolate_counterfactual(
        &original,
        CounterfactualParameter::FilterValue,
        "1",
        ExecutionMode::Approximate,
        FilterStage::PostFilter,
        "1, 2",
    )
    .unwrap();
    let mut expected = original.config().clone();
    expected.filters[0].expression = "tenant IN (1, 2)".into();
    assert_eq!(request.config, expected);
    assert_eq!(
        request.filter_edit,
        Some(FilterValueEdit {
            original: "tenant = 1".into(),
            edited: "tenant IN (1, 2)".into(),
        })
    );
    let unchanged = isolate_counterfactual(
        &original,
        CounterfactualParameter::FilterValue,
        "1",
        ExecutionMode::Exact,
        FilterStage::PreFilter,
        "1",
    );
    assert!(matches!(
        unchanged,
        Err(DetectiveValidation::FilterValue(FilterEditError::Unchanged))
    ));
    // Other parameters never carry a filter edit.
    let top_k = isolate_counterfactual(
        &original,
        CounterfactualParameter::TopK,
        "3",
        ExecutionMode::Exact,
        FilterStage::PreFilter,
        "1, 2",
    )
    .unwrap();
    assert_eq!(top_k.filter_edit, None);
    assert_eq!(top_k.config.filters, original.config().filters);
}

#[test]
fn filter_value_counterfactual_needs_exactly_one_simple_filter() {
    let original = run();
    let mut config = original.config().clone();
    config.filters.clear();
    let unfiltered = SearchRun::new(
        original.run_id().clone(),
        original.query_id().clone(),
        config.clone(),
        original.resolved_dataset().clone(),
        original.provenance().clone(),
        None,
        original.outcome().clone(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(initial_filter_values(&unfiltered), "");
    assert!(matches!(
        isolate_counterfactual(
            &unfiltered,
            CounterfactualParameter::FilterValue,
            "1",
            ExecutionMode::Exact,
            FilterStage::PreFilter,
            "2",
        ),
        Err(DetectiveValidation::FilterValue(
            FilterEditError::NoSingleFilter
        ))
    ));
    config.filters = vec![FilterSpec {
        expression: "tenant > 1".into(),
        stage: FilterStage::PreFilter,
    }];
    let ranged = SearchRun::new(
        original.run_id().clone(),
        original.query_id().clone(),
        config,
        original.resolved_dataset().clone(),
        original.provenance().clone(),
        None,
        original.outcome().clone(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(initial_filter_values(&ranged), "");
    assert!(matches!(
        isolate_counterfactual(
            &ranged,
            CounterfactualParameter::FilterValue,
            "1",
            ExecutionMode::Exact,
            FilterStage::PreFilter,
            "2",
        ),
        Err(DetectiveValidation::FilterValue(
            FilterEditError::UnsupportedPredicate
        ))
    ));
}

#[test]
fn handed_off_filters_stay_in_the_detective_rerun() {
    let form = DetectiveForm::from_run(&run()).unwrap();
    let request = form.search_request().unwrap();
    assert_eq!(request.config.filters, run().config().filters);
}

#[test]
fn stale_and_cancelled_operations_cannot_accept_late_completion() {
    let mut operation = OperationState::default();
    let (stale, stale_token) = operation.begin().unwrap();
    let (current, current_token) = operation.begin().unwrap();
    assert!(stale_token.is_cancelled());
    assert!(!finish_operation(&mut operation, stale, Ok(())));
    assert!(operation.cancel());
    assert!(current_token.is_cancelled());
    assert!(finish_operation(
        &mut operation,
        current,
        Err(LanceErrorKind::Cancelled)
    ));
    assert_eq!(operation.phase(), OperationPhase::Cancelled);
    assert!(!finish_operation(&mut operation, current, Ok(())));
}

fn report() -> DetectiveReport {
    use sqlly_retrieval::detective::{
        CHECK_ANN_EXACT_VS_ANN, CHECK_RERANKER_DEMOTION, CHECK_TARGET_EXISTS, CounterfactualQuery,
        CounterfactualQueryKind,
    };
    use sqlly_retrieval::{CheckId, DiagnosticEvidence, EvidenceSource};
    let original = run();
    let run_id = original.run_id().clone();
    let mut ann_config = original.config().clone();
    ann_config.execution = ExecutionMode::Approximate;
    let case = DetectiveCase::new(original, DetectiveTarget::new("target".into(), "id")).unwrap();
    DetectiveReport::new(
        case,
        vec![
            DiagnosticEvidence::verified(
                run_id.clone(),
                CheckId::from(CHECK_TARGET_EXISTS),
                EvidenceSource::Measured,
                serde_json::json!({"exists": true}),
            ),
            DiagnosticEvidence::verified(
                run_id.clone(),
                CheckId::from(CHECK_EXACT_RANK),
                EvidenceSource::Measured,
                serde_json::json!({"rank": 3}),
            ),
            DiagnosticEvidence::suspected(
                run_id.clone(),
                CheckId::from(CHECK_ANN_EXACT_VS_ANN),
                EvidenceSource::Counterfactual,
                "exact rank 3; the re-executed ANN search did not return the target",
            ),
            DiagnosticEvidence::not_run(run_id, CheckId::from(CHECK_RERANKER_DEMOTION)),
        ],
        vec![CounterfactualQuery::search(
            CheckId::from(CHECK_ANN_EXACT_VS_ANN),
            CounterfactualQueryKind::AnnRankComparison,
            ann_config,
        )],
    )
    .unwrap()
}

#[test]
fn a_new_tree_opens_only_the_stages_that_need_attention() {
    let tree = report().tree();
    let expansion = TreeExpansion::for_tree(&tree);
    assert!(!expansion.is_expanded(DetectiveStage::Target));
    assert!(!expansion.is_expanded(DetectiveStage::Ranking));
    assert!(expansion.is_expanded(DetectiveStage::Ann));
    assert!(!expansion.is_expanded(DetectiveStage::Reranker));
    let rows = visible_rows(&tree, &expansion);
    let checks: Vec<_> = rows
        .iter()
        .filter_map(|row| match row {
            TreeRow::Check { check, .. } => Some(check.check_id.as_str()),
            TreeRow::Stage { .. } => None,
        })
        .collect();
    assert_eq!(checks, [sqlly_retrieval::detective::CHECK_ANN_EXACT_VS_ANN]);
    let stages = rows
        .iter()
        .filter(|row| matches!(row, TreeRow::Stage { .. }))
        .count();
    assert_eq!(stages, tree.stages.len());
}

#[test]
fn tree_expansion_toggles_reveals_and_folds() {
    let tree = report().tree();
    let mut expansion = TreeExpansion::for_tree(&tree);
    expansion.toggle(DetectiveStage::Ann);
    assert!(!expansion.is_expanded(DetectiveStage::Ann));
    assert!(expansion.reveal(&tree, CHECK_EXACT_RANK));
    assert!(expansion.is_expanded(DetectiveStage::Ranking));
    assert!(!expansion.reveal(&tree, "future.check"));
    expansion.expand_all(&tree);
    assert_eq!(visible_rows(&tree, &expansion).len(), tree.stages.len() + 4);
    expansion.collapse_all();
    assert_eq!(visible_rows(&tree, &expansion).len(), tree.stages.len());
    assert_eq!(
        stage_of(&tree, CHECK_EXACT_RANK),
        Some(DetectiveStage::Ranking)
    );
}

#[test]
fn blockers_link_to_their_evidence_and_counterfactual_queries() {
    let report = report();
    let tree = report.tree();
    let blockers = tree.blockers();
    assert_eq!(blockers.len(), 1);
    let blocker = blockers[0];
    assert_eq!(
        report.evidence()[blocker.evidence_index].check_id,
        blocker.check_id
    );
    assert_eq!(blocker.counterfactual_query_indices, [0]);
    assert_eq!(
        report.counterfactual_queries()[0].kind,
        sqlly_retrieval::detective::CounterfactualQueryKind::AnnRankComparison
    );
    let reranker = tree.stage(DetectiveStage::Reranker).unwrap();
    assert_eq!(reranker.status, EvidenceStatus::NotRun);
}

#[test]
fn counterfactual_outcome_reports_where_the_target_moved() {
    let original = run();
    let hits = |ids: &[&str]| {
        SearchRun::new(
            RunId::from("rerun"),
            QueryId::from("query"),
            original.config().clone(),
            original.resolved_dataset().clone(),
            RunProvenance::FixtureDeclared {
                fixture_id: "detective-view-model".into(),
            },
            None,
            SearchOutcome::succeeded(
                ids.iter()
                    .map(|id| SearchHit::unranked_score((*id).into()))
                    .collect(),
            ),
            Vec::new(),
        )
        .unwrap()
    };
    assert_eq!(target_rank(&original, "record"), Some(1));
    assert_eq!(
        outcome_change(&original, &hits(&["a", "record"]), "record"),
        OutcomeChange::Moved { from: 1, to: 2 }
    );
    assert_eq!(
        outcome_change(&original, &hits(&["a"]), "record"),
        OutcomeChange::Lost { rank: 1 }
    );
    assert_eq!(
        outcome_change(&hits(&["a"]), &original, "record"),
        OutcomeChange::Recovered { rank: 1 }
    );
    assert_eq!(
        outcome_change(&original, &original, "record"),
        OutcomeChange::Unchanged { rank: 1 }
    );
    assert_eq!(
        outcome_change(&original, &original, "other"),
        OutcomeChange::AbsentInBoth
    );
    assert_eq!(CounterfactualParameter::TopK.stable_value(), "top_k");
}

#[test]
fn form_defaults_id_column_to_the_tables_id_role() {
    let template = VectorQueryTemplate::from_run(&run()).unwrap();
    let form = DetectiveForm::new(template.clone()).with_default_id_column(Some("chunk_id".into()));
    assert_eq!(form.id_column, "chunk_id");
    let form = DetectiveForm::new(template.clone()).with_default_id_column(Some("  ".into()));
    assert_eq!(form.id_column, "id");
    let form = DetectiveForm::new(template).with_default_id_column(None);
    assert_eq!(form.id_column, "id");
}

#[test]
fn the_filter_field_follows_a_replayed_run_and_drives_the_search() {
    let mut form = DetectiveForm::from_run(&run()).unwrap();
    assert_eq!(form.filter_expression, "tenant = 1");
    form.vector_json = "[0.0, 1.0]".into();
    assert_eq!(
        form.search_request().unwrap().config.filters,
        run().config().filters
    );
    // An edit keeps the carried filter's stage.
    form.filter_expression = " tenant IN (1, 2) ".into();
    assert_eq!(
        form.request_filters(),
        vec![FilterSpec {
            expression: "tenant IN (1, 2)".into(),
            stage: FilterStage::PreFilter,
        }]
    );
    // Clearing the field searches unfiltered.
    form.filter_expression = "  ".into();
    assert!(form.search_request().unwrap().config.filters.is_empty());
    // A typed filter on a fresh form is a pre-filter.
    let mut fresh = DetectiveForm::new(VectorQueryTemplate::from_run(&run()).unwrap());
    fresh.filter_expression = "region = 'US'".into();
    assert_eq!(fresh.request_filters()[0].stage, FilterStage::PreFilter);
    // Several carried filters, which one field cannot show, survive an
    // empty field.
    let mut several = form.clone();
    several.filter_expression.clear();
    several.filters = vec![
        FilterSpec {
            expression: "a = 1".into(),
            stage: FilterStage::PreFilter,
        },
        FilterSpec {
            expression: "b = 2".into(),
            stage: FilterStage::PostFilter,
        },
    ];
    assert_eq!(several.request_filters().len(), 2);
}

#[test]
fn measured_latency_carries_its_unit() {
    let measured = super::super::text::latency_text(Some(4_166_000));
    assert_eq!(
        measured,
        crate::localization::format("lance.detective.latency_value", &[("value", "4.17")])
    );
    assert!(measured.contains("4.17") && measured.len() > "4.17".len());
    // A whole number reads as the Search tab writes it: "15 ms", not "15.000 ms".
    assert_eq!(
        super::super::text::latency_text(Some(15_000_000)),
        crate::localization::format("lance.detective.latency_value", &[("value", "15")])
    );
    assert_eq!(
        super::super::text::latency_text(None),
        crate::localization::text("lance.detective.latency_unavailable")
    );
}

#[test]
fn score_heading_names_the_metric_and_its_direction() {
    let original = run();
    assert_eq!(
        score_meaning(&original),
        ScoreMeaning::Distance(VectorMetric::Euclidean)
    );
    let mut config = original.config().clone();
    config.metric = Some(VectorMetric::DotProduct);
    let rebuild = |config: SearchConfig, diagnostics| {
        SearchRun::new(
            RunId::from("run"),
            QueryId::from("query"),
            config,
            original.resolved_dataset().clone(),
            RunProvenance::FixtureDeclared {
                fixture_id: "score".into(),
            },
            None,
            SearchOutcome::succeeded(Vec::new()),
            diagnostics,
        )
        .unwrap()
    };
    // A dot-product score could be a distance or a similarity: no guess.
    assert_eq!(
        score_meaning(&rebuild(config.clone(), Vec::new())),
        ScoreMeaning::Unknown
    );
    // Recorded engine evidence settles it.
    let semantics = sqlly_retrieval::DiagnosticEvidence::verified(
        RunId::from("run"),
        sqlly_retrieval::CheckId::from("score.semantics"),
        sqlly_retrieval::EvidenceSource::Engine,
        serde_json::json!({"role": "distance", "metric": "dot", "smaller_is_better": true}),
    );
    assert_eq!(
        score_meaning(&rebuild(config.clone(), vec![semantics])),
        ScoreMeaning::Distance(VectorMetric::DotProduct)
    );
    let mut full_text = config;
    full_text.mode = SearchMode::FullText;
    full_text.input = SearchInput::Text("e-417".into());
    full_text.model = None;
    full_text.vector_field = None;
    full_text.metric = None;
    full_text.fts_fields = vec!["text".into()];
    assert_eq!(
        score_meaning(&rebuild(full_text, Vec::new())),
        ScoreMeaning::Bm25
    );
}

#[test]
fn metric_picker_and_score_heading_use_the_metric_the_engine_used() {
    // A run whose configuration says L2 but whose engine recorded cosine
    // (the reel showed L2 in the picker and Cosine over the grid): the
    // engine's record wins in both places.
    let original = run();
    let semantics = sqlly_retrieval::DiagnosticEvidence::verified(
        RunId::from("run"),
        sqlly_retrieval::CheckId::from("score.semantics"),
        sqlly_retrieval::EvidenceSource::Engine,
        serde_json::json!({"role": "distance", "metric": "cosine", "smaller_is_better": true}),
    );
    let cosine = SearchRun::new(
        RunId::from("run"),
        QueryId::from("query"),
        original.config().clone(),
        original.resolved_dataset().clone(),
        RunProvenance::FixtureDeclared {
            fixture_id: "metric".into(),
        },
        None,
        SearchOutcome::succeeded(Vec::new()),
        vec![semantics],
    )
    .unwrap();
    assert_eq!(run_metric(&cosine), Some(VectorMetric::Cosine));
    assert_eq!(
        score_meaning(&cosine),
        ScoreMeaning::Distance(VectorMetric::Cosine)
    );
    let form = DetectiveForm::from_run(&cosine).unwrap();
    assert_eq!(form.metric, VectorMetric::Cosine);
    // Without engine evidence the configured metric is what ran.
    assert_eq!(run_metric(&original), Some(VectorMetric::Euclidean));
    assert_eq!(
        DetectiveForm::from_run(&original).unwrap().metric,
        VectorMetric::Euclidean
    );
}

#[test]
fn expected_placement_compares_the_target_with_the_ranking() {
    let placement = expected_placement(&report());
    assert_eq!(
        placement,
        ExpectedPlacement {
            original_rank: None,
            returned: 1,
            top_k: 5,
            exact_rank: Some(3),
        }
    );
    assert_eq!(
        placement.case(),
        PlacementCase::InsideCutoff { top_k: 5, rank: 3 }
    );
    let below = ExpectedPlacement {
        exact_rank: Some(8),
        ..placement
    };
    assert_eq!(
        below.case(),
        PlacementCase::BelowCutoff {
            top_k: 5,
            rank: 8,
            gap: 3
        }
    );
    let found = ExpectedPlacement {
        original_rank: Some(1),
        ..placement
    };
    assert_eq!(found.case(), PlacementCase::InResults { rank: 1, count: 1 });
}

#[test]
fn the_verdict_names_the_first_blocker_and_warns_on_a_miss() {
    let report = report();
    let tree = report.tree();
    assert_eq!(
        likely_cause(&tree).as_deref(),
        Some(sqlly_retrieval::detective::CHECK_ANN_EXACT_VS_ANN)
    );
    let found = PlacementCase::InResults { rank: 1, count: 5 };
    assert_eq!(verdict_tone(found, false), VerdictTone::Good);
    assert_eq!(verdict_tone(found, true), VerdictTone::Warning);
    assert_eq!(
        verdict_tone(PlacementCase::Unknown { top_k: 5 }, false),
        VerdictTone::Warning
    );
}

#[test]
fn a_trace_loss_after_retrieval_reconciles_only_when_retrieval_was_fine() {
    use crate::lance::traces::TraceSeedFinding;
    use sqlly_retrieval::{DropReason, TraceStage};
    let placement = ExpectedPlacement {
        original_rank: Some(2),
        returned: 3,
        top_k: 5,
        exact_rank: Some(2),
    };
    let lost = TraceSeedFinding::LostAt {
        record: "chunk-00042".into(),
        rank: Some(2),
        stage: TraceStage::Context,
        reason: Some(DropReason::TokenBudget),
    };
    assert_eq!(
        lost_after_retrieval(placement, "chunk-00042", Some(&lost)),
        Some(LostAfterRetrieval {
            rank: 2,
            top_k: 5,
            stage: TraceStage::Context,
            reason: Some(DropReason::TokenBudget),
            from_exact: true,
            traced: None,
        })
    );
    // The exact re-run ranks it higher than the traced run did: the
    // verdict names both, so it agrees with the Original results grid.
    let reranked = ExpectedPlacement {
        exact_rank: Some(1),
        ..placement
    };
    let both = lost_after_retrieval(reranked, "chunk-00042", Some(&lost)).unwrap();
    assert_eq!((both.rank, both.traced), (1, Some((2, 3))));
    // No re-run rank: the original results show it was retrieved.
    let no_rerun = ExpectedPlacement {
        exact_rank: None,
        ..placement
    };
    assert_eq!(
        lost_after_retrieval(no_rerun, "chunk-00042", Some(&lost)).map(|lost| (
            lost.rank,
            lost.from_exact,
            lost.traced
        )),
        Some((2, false, None))
    );
    // The re-run puts it below the cutoff: the tools disagree, no reconciling.
    let below = ExpectedPlacement {
        exact_rank: Some(9),
        ..placement
    };
    assert_eq!(
        lost_after_retrieval(below, "chunk-00042", Some(&lost)),
        None
    );
    // Another record, a retrieval-stage loss, or no finding at all.
    assert_eq!(
        lost_after_retrieval(placement, "chunk-00001", Some(&lost)),
        None
    );
    let at_retrieval = TraceSeedFinding::LostAt {
        record: "chunk-00042".into(),
        rank: None,
        stage: TraceStage::Retrieval,
        reason: None,
    };
    assert_eq!(
        lost_after_retrieval(placement, "chunk-00042", Some(&at_retrieval)),
        None
    );
    let not_retrieved = TraceSeedFinding::NotRetrieved {
        record: "chunk-00042".into(),
    };
    assert_eq!(
        lost_after_retrieval(placement, "chunk-00042", Some(&not_retrieved)),
        None
    );
    assert_eq!(lost_after_retrieval(placement, "chunk-00042", None), None);
}

fn tree_of(checks: &[(DetectiveStage, &str, EvidenceStatus)]) -> EvidenceTree {
    use sqlly_retrieval::detective::EvidenceTreeStage;
    let mut stages: Vec<EvidenceTreeStage> = Vec::new();
    for (index, (stage, id, status)) in checks.iter().enumerate() {
        let check = EvidenceTreeCheck {
            check_id: sqlly_retrieval::CheckId::from(*id),
            status: *status,
            source: None,
            evidence_index: index,
            counterfactual_query_indices: Vec::new(),
        };
        match stages.iter_mut().find(|existing| existing.stage == *stage) {
            Some(existing) => existing.checks.push(check),
            None => stages.push(EvidenceTreeStage {
                stage: *stage,
                status: *status,
                checks: vec![check],
            }),
        }
    }
    EvidenceTree {
        run_id: RunId::from("run"),
        stages,
    }
}

#[test]
fn the_evidence_pane_opens_on_the_check_the_verdict_cites() {
    use crate::lance::traces::TraceSeedFinding;
    use sqlly_retrieval::detective::{
        CHECK_ANN_EXACT_VS_ANN, CHECK_EXACT_RANK, CHECK_ORIGINAL_RESULTS, CHECK_TARGET_EXISTS,
    };
    use sqlly_retrieval::{DropReason, TraceStage};
    let quiet = tree_of(&[
        (
            DetectiveStage::OriginalResults,
            CHECK_ORIGINAL_RESULTS,
            EvidenceStatus::Verified,
        ),
        (
            DetectiveStage::Target,
            CHECK_TARGET_EXISTS,
            EvidenceStatus::Verified,
        ),
        (
            DetectiveStage::Ranking,
            CHECK_EXACT_RANK,
            EvidenceStatus::Verified,
        ),
    ]);
    let placement = ExpectedPlacement {
        original_rank: Some(2),
        returned: 3,
        top_k: 3,
        exact_rank: Some(1),
    };
    let lost = TraceSeedFinding::LostAt {
        record: "chunk-00042".into(),
        rank: Some(2),
        stage: TraceStage::Context,
        reason: Some(DropReason::TokenBudget),
    };
    // A reconciled trace loss rests on the exact re-run's rank.
    let reconciled = lost_after_retrieval(placement, "chunk-00042", Some(&lost));
    assert_eq!(
        cited_check(&quiet, placement, reconciled.as_ref()).as_deref(),
        Some(CHECK_EXACT_RANK)
    );
    // Without a re-run rank it rests on the original results.
    let no_rerun = ExpectedPlacement {
        exact_rank: None,
        ..placement
    };
    let reconciled = lost_after_retrieval(no_rerun, "chunk-00042", Some(&lost));
    assert_eq!(
        cited_check(&quiet, no_rerun, reconciled.as_ref()).as_deref(),
        Some(CHECK_ORIGINAL_RESULTS)
    );
    // A suspected blocker is what the verdict names.
    let blocked = tree_of(&[
        (
            DetectiveStage::OriginalResults,
            CHECK_ORIGINAL_RESULTS,
            EvidenceStatus::Verified,
        ),
        (
            DetectiveStage::Ann,
            CHECK_ANN_EXACT_VS_ANN,
            EvidenceStatus::Suspected,
        ),
    ]);
    assert_eq!(
        cited_check(&blocked, placement, None).as_deref(),
        Some(CHECK_ANN_EXACT_VS_ANN)
    );
    // No blocker: the check behind the placement line.
    let missing = ExpectedPlacement {
        original_rank: None,
        returned: 3,
        top_k: 3,
        exact_rank: Some(9),
    };
    assert_eq!(
        cited_check(&quiet, missing, None).as_deref(),
        Some(CHECK_EXACT_RANK)
    );
    assert_eq!(
        cited_check(&quiet, placement, None).as_deref(),
        Some(CHECK_ORIGINAL_RESULTS)
    );
}
