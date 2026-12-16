//! Ranking-side checks: exact rank, duplicate crowding, filter-stage effects,
//! ANN candidates, index coverage, reranker and full-text evidence.

use super::*;

impl<'a> RetrievalDetective<'a> {
    pub(super) fn collect_exact_rank(
        &self,
        case: &DetectiveCase,
        lookup: Option<&std::result::Result<TargetLookup, String>>,
        vector_schema: std::result::Result<&Option<usize>, &String>,
        exact: Option<&std::result::Result<NativeSearch, String>>,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_EXACT_RANK);
        let evidence = match exact {
            Some(Ok(exact)) => {
                let target = case.target().record_id.as_str();
                let rank = exact
                    .rows
                    .iter()
                    .position(|row| row.record_id.as_deref() == Some(target))
                    .map(|index| index + 1);
                let original_rank = hit_rank(
                    case.original_run().outcome().observed_hits(),
                    &case.target().record_id,
                );
                let cutoff = case.original_run().config().top_k;
                let cutoff_distance = exact
                    .rows
                    .get(cutoff.saturating_sub(1))
                    .and_then(|row| row.distance);
                let actual = json!({
                    "rank": rank,
                    "rank_is_lower_bound_when_null": rank.is_none() && exact.rows.len() == case.limits().max_exact_rows,
                    "distance": rank.and_then(|rank| exact.rows[rank - 1].distance),
                    "original_rank": original_rank,
                    "original_top_k": cutoff,
                    "counterfactual_cutoff_distance": cutoff_distance,
                    "exact_rows_examined": exact.rows.len(),
                    "row_bound": case.limits().max_exact_rows,
                    "target_lookup_succeeded": lookup.is_some_and(|lookup| lookup.is_ok()),
                    "execution": exact.provenance.execution,
                });
                if let Some(rank) = rank {
                    if original_rank.is_some() {
                        DiagnosticEvidence::verified(
                            run_id,
                            check_id,
                            EvidenceSource::Counterfactual,
                            actual,
                        )
                    } else {
                        let caveat = if rank > cutoff {
                            DetectiveCaveat::ExactRankBeyondCutoff.english()
                        } else {
                            DetectiveCaveat::UnfilteredContainsTarget.english()
                        };
                        DiagnosticEvidence::suspected(
                            run_id,
                            check_id,
                            EvidenceSource::Counterfactual,
                            caveat,
                        )
                        .with_actual(actual)
                    }
                } else if exact.rows.len() == case.limits().max_exact_rows {
                    DiagnosticEvidence::not_available(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        EvidenceUnavailable::Unknown {
                            reason: "the target was not found within the bounded exact ranking; increase the exact-row limit or inspect target vector validity"
                                .into(),
                        },
                    )
                    .with_actual(actual)
                } else {
                    DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        DetectiveCaveat::NoExactRank.english(),
                    )
                    .with_actual(actual)
                }
            }
            Some(Err(error)) => {
                builder.failed(CHECK_EXACT_RANK, EvidenceSource::Counterfactual, error)
            }
            None => {
                let reason = match vector_schema {
                    Err(error) => error.clone(),
                    Ok(None) => "exact rank requires a raw vector query and vector schema".into(),
                    Ok(Some(_))
                        if lookup.is_some_and(
                            |lookup| matches!(lookup, Ok(rows) if rows.rows.is_empty()),
                        ) =>
                    {
                        "exact target rank requires an existing target row".into()
                    }
                    Ok(Some(_)) => {
                        "exact search did not run because prerequisite evidence failed".into()
                    }
                };
                DiagnosticEvidence::not_available(
                    run_id,
                    check_id,
                    EvidenceSource::Engine,
                    EvidenceUnavailable::Unknown { reason },
                )
            }
        };
        builder.push(
            case,
            evidence,
            &query_indices_for(builder, CHECK_EXACT_RANK),
        );
    }

    pub(super) fn collect_duplicate_crowding(
        &self,
        case: &DetectiveCase,
        exact: Option<&std::result::Result<NativeSearch, String>>,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_DUPLICATE_CROWDING);
        let evidence = match exact {
            Some(Ok(exact)) => {
                let analysis = duplicate_analysis(case, &exact.rows);
                let crowding = analysis
                    .get("target_enters_cutoff_after_deduplication")
                    .and_then(Value::as_bool)
                    == Some(true);
                // Duplicates only explain a miss when the record is missing
                // and deduplication drops copies ranked ahead of it; groups
                // elsewhere in the ranking, or a record that came back, rule
                // crowding out.
                let missing = analysis
                    .get("target_present_in_original")
                    .and_then(Value::as_bool)
                    == Some(false);
                let duplicates = missing
                    && analysis
                        .get("duplicate_rows_ahead_of_target")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        > 0;
                if crowding || duplicates {
                    DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        if crowding {
                            DetectiveCaveat::DedupMovesInsideCutoff.english()
                        } else {
                            DetectiveCaveat::DedupDropsCopies.english()
                        },
                    )
                    .with_actual(analysis)
                } else {
                    DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        analysis,
                    )
                }
            }
            Some(Err(error)) => builder.failed(
                CHECK_DUPLICATE_CROWDING,
                EvidenceSource::Counterfactual,
                error,
            ),
            None => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::Unknown {
                    reason: "duplicate-crowding analysis requires the exact counterfactual ranking"
                        .into(),
                },
            ),
        };
        builder.push(
            case,
            evidence,
            &query_indices_for(builder, CHECK_DUPLICATE_CROWDING),
        );
    }

    pub(super) async fn collect_filter_stage_effects(
        &self,
        case: &DetectiveCase,
        target_exists: bool,
        cancellation: &CancellationToken,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_FILTER_STAGE_EFFECT);
        let original = case.original_run().config();
        if original.filters.is_empty() {
            builder.push(case, DiagnosticEvidence::not_run(run_id, check_id), &[]);
            return;
        }
        if !target_exists || raw_vector_parts(original).is_none() {
            builder.push(
                case,
                DiagnosticEvidence::not_available(
                    run_id,
                    check_id,
                    EvidenceSource::Engine,
                    EvidenceUnavailable::Unknown {
                        reason:
                            "pre/post-filter comparisons require a target row and raw vector input"
                                .into(),
                    },
                ),
                &[],
            );
            return;
        }
        if !original.index_params.is_empty() {
            builder.push(
                case,
                DiagnosticEvidence::not_available(
                    run_id,
                    check_id,
                    EvidenceSource::Engine,
                    EvidenceUnavailable::MissingCapability {
                        capability: "counterfactual_reconstruction_of_ann_index_parameters".into(),
                    },
                )
                .with_actual(json!({"unreproduced_index_parameters": original.index_params.keys().collect::<Vec<_>>() })),
                &[],
            );
            return;
        }

        let mut observations = Vec::new();
        let mut query_indices = Vec::new();
        let mut failure = None;
        for stage in [FilterStage::PreFilter, FilterStage::PostFilter] {
            let Some(expression) = combined_filter(&original.filters, stage) else {
                continue;
            };
            for prefilter in [true, false] {
                let mut config = original.clone();
                config.filters = vec![FilterSpec {
                    expression: expression.clone(),
                    stage: if prefilter {
                        FilterStage::PreFilter
                    } else {
                        FilterStage::PostFilter
                    },
                }];
                config.reranker = None;
                let query_index = builder.record_search(
                    CheckId::from(CHECK_FILTER_STAGE_EFFECT),
                    CounterfactualQueryKind::FilterStageEffect,
                    config.clone(),
                );
                query_indices.push(query_index);
                match self
                    .run_search(case, &config, Some(prefilter), cancellation)
                    .await
                {
                    Ok(search) => observations.push(json!({
                        "original_stage": stage,
                        "counterfactual_prefilter": prefilter,
                        "target_rank": native_hit_rank(&search.rows, &case.target().record_id),
                        "ordered_ids": native_ids(&search.rows),
                        "execution": search.provenance.execution,
                    })),
                    Err(error) => {
                        failure = Some(format!("{stage:?}, prefilter={prefilter}: {error}"));
                        break;
                    }
                }
            }
            if failure.is_some() {
                break;
            }
        }
        let changed = stage_outcomes_changed(&observations);
        let actual = json!({"runs": observations, "outcomes_changed": changed});
        let evidence = if let Some(error) = failure {
            DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Counterfactual,
                EvidenceUnavailable::CheckFailed { message: error },
            )
            .with_actual(actual)
        } else if changed {
            DiagnosticEvidence::suspected(
                run_id,
                check_id,
                EvidenceSource::Counterfactual,
                DetectiveCaveat::FilterPlacementChangesOutcome.english(),
            )
            .with_actual(actual)
        } else {
            DiagnosticEvidence::verified(run_id, check_id, EvidenceSource::Counterfactual, actual)
        };
        builder.push(case, evidence, &query_indices);
    }

    pub(super) fn collect_ann_candidates(&self, case: &DetectiveCase, builder: &mut ReportBuilder) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_ANN_CANDIDATES);
        let evidence = if case.original_run().config().execution == ExecutionMode::Approximate {
            DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::MissingCapability {
                    capability: "lance_ann_internal_candidate_ids_and_distances_before_postfilter".into(),
                },
            )
            .with_actual(json!({
                "returned_ids": case.original_run().outcome().observed_hits().iter().map(|hit| &hit.record_id).collect::<Vec<_>>(),
                "internal_candidate_trace": null,
            }))
        } else {
            DiagnosticEvidence::not_run(run_id, check_id)
        };
        builder.push(case, evidence, &[]);
    }

    pub(super) async fn collect_index_coverage(
        &self,
        case: &DetectiveCase,
        cancellation: &CancellationToken,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_ANN_INDEX_COVERAGE);
        let config = case.original_run().config();
        if config.execution != ExecutionMode::Approximate {
            builder.push(case, DiagnosticEvidence::not_run(run_id, check_id), &[]);
            return;
        }
        let Some(vector_field) = config.vector_field.as_deref() else {
            builder.push(
                case,
                DiagnosticEvidence::not_available(
                    run_id,
                    check_id,
                    EvidenceSource::Engine,
                    EvidenceUnavailable::MissingCapability {
                        capability: "ann_index_coverage_requires_a_vector_field".into(),
                    },
                ),
                &[],
            );
            return;
        };
        let evidence = match self
            .adapter
            .indexes(
                &config.dataset.table,
                Some(case.original_run().resolved_dataset().version),
                cancellation,
            )
            .await
        {
            Ok(list) => {
                let indices: Vec<_> = list
                    .indices
                    .iter()
                    .filter(|index| index.columns.iter().any(|column| column == vector_field))
                    .collect();
                let actual = json!({
                    "index_present": !indices.is_empty(),
                    "indices": indices.iter().map(|index| json!({
                        "name": index.name,
                        "index_type": index.index_type,
                        "indexed_rows": index.indexed_rows,
                        "unindexed_rows": index.unindexed_rows,
                        "dataset_versions": index.dataset_versions,
                    })).collect::<Vec<_>>(),
                });
                if indices.is_empty() {
                    DiagnosticEvidence::verified(run_id, check_id, EvidenceSource::Measured, actual)
                        .with_caveat(DetectiveCaveat::NoVectorIndex.english())
                } else if indices
                    .iter()
                    .any(|index| index.indexed_rows.is_none() || index.unindexed_rows.is_none())
                {
                    DiagnosticEvidence::not_available(
                        run_id,
                        check_id,
                        EvidenceSource::Measured,
                        EvidenceUnavailable::MissingCapability {
                            capability: "complete_indexed_and_unindexed_row_counts".into(),
                        },
                    )
                    .with_actual(actual)
                } else {
                    let indexed = indices.iter().fold(0_u64, |sum, index| {
                        sum.saturating_add(index.indexed_rows.unwrap_or(0))
                    });
                    let unindexed = indices.iter().fold(0_u64, |sum, index| {
                        sum.saturating_add(index.unindexed_rows.unwrap_or(0))
                    });
                    let stale = indices.iter().any(|index| {
                        index.dataset_versions.as_ref().is_some_and(|versions| {
                            !versions.contains(&case.original_run().resolved_dataset().version)
                        })
                    });
                    let actual = json!({
                        "index_present": true,
                        "indexed_rows": indexed,
                        "unindexed_rows": unindexed,
                        "selected_version": case.original_run().resolved_dataset().version,
                        "index_version_mismatch": stale,
                        "indices": actual["indices"],
                    });
                    if unindexed == 0 && !stale {
                        DiagnosticEvidence::verified(
                            run_id,
                            check_id,
                            EvidenceSource::Measured,
                            actual,
                        )
                    } else {
                        DiagnosticEvidence::suspected(
                            run_id,
                            check_id,
                            EvidenceSource::Measured,
                            DetectiveCaveat::IndexCoverageGap.english(),
                        )
                        .with_actual(actual)
                    }
                }
            }
            Err(error) => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::CheckFailed {
                    message: self.error_message(error),
                },
            ),
        };
        builder.push(case, evidence, &[]);
    }

    pub(super) fn collect_reranker(&self, case: &DetectiveCase, builder: &mut ReportBuilder) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_RERANKER);
        let evidence = if let Some(reranker) = &case.original_run().config().reranker {
            DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::MissingCapability {
                    capability: "reranker_execution_input_candidates_and_output_trace".into(),
                },
            )
            .with_actual(json!({
                "provider": reranker.provider,
                "model_id": reranker.model_id,
                "revision": reranker.revision,
                "execution_evidence": null,
            }))
        } else {
            DiagnosticEvidence::not_run(run_id, check_id)
        };
        builder.push(case, evidence, &[]);
    }

    pub(super) fn collect_fts(&self, case: &DetectiveCase, builder: &mut ReportBuilder) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_FTS);
        let config = case.original_run().config();
        let evidence = if matches!(config.mode, SearchMode::FullText | SearchMode::Hybrid)
            || !config.fts_fields.is_empty()
        {
            DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::MissingCapability {
                    capability: "lance_full_text_candidates_scores_and_index_trace".into(),
                },
            )
            .with_actual(json!({
                "mode": config.mode,
                "fts_fields": config.fts_fields,
                "execution_evidence": null,
            }))
        } else {
            DiagnosticEvidence::not_run(run_id, check_id)
        };
        builder.push(case, evidence, &[]);
    }
}
