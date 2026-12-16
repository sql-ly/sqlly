//! Target-side checks: original membership, existence, stable ID, text, vector
//! and filter acceptance of the expected record.

use super::*;

impl<'a> RetrievalDetective<'a> {
    pub(super) fn collect_original_membership(
        &self,
        case: &DetectiveCase,
        builder: &mut ReportBuilder,
    ) {
        let run = case.original_run();
        let hits = run.outcome().observed_hits();
        let rank = hit_rank(hits, &case.target().record_id);
        let actual = json!({
            "outcome": outcome_name(run),
            "target_present": rank.is_some(),
            "target_rank": rank,
            "observed_hit_count": hits.len(),
            "top_k": run.config().top_k,
        });
        let source = run.provenance().source();
        let evidence = if run.outcome().successful_hits().is_some() {
            DiagnosticEvidence::verified(
                run.run_id().clone(),
                CheckId::from(CHECK_ORIGINAL_RESULTS),
                source,
                actual,
            )
        } else {
            DiagnosticEvidence::not_available(
                run.run_id().clone(),
                CheckId::from(CHECK_ORIGINAL_RESULTS),
                source,
                EvidenceUnavailable::Unknown {
                    reason: "the original run did not complete successfully; observed hits are not a complete absence check"
                        .into(),
                },
            )
            .with_actual(actual)
        };
        builder.push(case, evidence, &[]);
    }

    pub(super) fn collect_target_existence(
        &self,
        case: &DetectiveCase,
        lookup: Option<&std::result::Result<TargetLookup, String>>,
        builder: &mut ReportBuilder,
    ) {
        let evidence = match lookup {
            Some(Ok(lookup)) if lookup.rows.is_empty() => DiagnosticEvidence::suspected(
                case.original_run().run_id().clone(),
                CheckId::from(CHECK_TARGET_EXISTS),
                EvidenceSource::Counterfactual,
                DetectiveCaveat::TargetMissingAtVersion.english(),
            )
            .with_expected(json!({"exists": true}))
            .with_actual(json!({
                "exists": false,
                "match_count": 0,
                "dataset_version": case.original_run().resolved_dataset().version,
            })),
            Some(Ok(lookup)) => DiagnosticEvidence::verified(
                case.original_run().run_id().clone(),
                CheckId::from(CHECK_TARGET_EXISTS),
                EvidenceSource::Counterfactual,
                json!({
                    "exists": true,
                    "match_count_at_least": lookup.rows.len(),
                    "match_count_complete": !lookup.truncated,
                    "dataset_version": case.original_run().resolved_dataset().version,
                }),
            ),
            Some(Err(error)) => {
                builder.failed(CHECK_TARGET_EXISTS, EvidenceSource::Counterfactual, error)
            }
            None => DiagnosticEvidence::not_available(
                case.original_run().run_id().clone(),
                CheckId::from(CHECK_TARGET_EXISTS),
                EvidenceSource::Engine,
                EvidenceUnavailable::Unknown {
                    reason:
                        "target lookup requires a readable schema and a supported stable-ID column"
                            .into(),
                },
            ),
        };
        builder.push(
            case,
            evidence,
            &target_query_indices(builder, CHECK_TARGET_EXISTS),
        );
    }

    pub(super) fn collect_stable_id(
        &self,
        case: &DetectiveCase,
        id_mapping: &std::result::Result<bool, String>,
        lookup: Option<&std::result::Result<TargetLookup, String>>,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_STABLE_ID);
        let evidence = match (id_mapping, lookup) {
            (Err(error), _) => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::CheckFailed {
                    message: error.clone(),
                },
            ),
            (Ok(false), _) => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Measured,
                EvidenceUnavailable::MissingCapability {
                    capability: "stable_id_mapping_requires_an_integer_or_string_column".into(),
                },
            ),
            (Ok(true), Some(Ok(lookup))) => {
                let actual = json!({
                    "record_id": case.target().record_id,
                    "match_count_at_least": lookup.rows.len(),
                    "match_count_complete": !lookup.truncated,
                    "mapping_unique": lookup.rows.len() == 1 && !lookup.truncated,
                });
                if lookup.rows.len() == 1 && !lookup.truncated {
                    DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                } else if lookup.rows.is_empty() {
                    DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        DetectiveCaveat::StableIdUnmapped.english(),
                    )
                    .with_actual(actual)
                } else {
                    DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        DetectiveCaveat::StableIdAmbiguous.english(),
                    )
                    .with_actual(actual)
                }
            }
            (Ok(true), Some(Err(error))) => {
                builder.failed(CHECK_STABLE_ID, EvidenceSource::Counterfactual, error)
            }
            (Ok(true), None) => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::Unknown {
                    reason: "stable-ID lookup did not run".into(),
                },
            ),
        };
        builder.push(
            case,
            evidence,
            &target_query_indices(builder, CHECK_STABLE_ID),
        );
    }

    pub(super) fn collect_text(
        &self,
        case: &DetectiveCase,
        lookup: Option<&std::result::Result<TargetLookup, String>>,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_TARGET_TEXT);
        if case.target().text_column.is_none() {
            builder.push(case, DiagnosticEvidence::not_run(run_id, check_id), &[]);
            return;
        }
        let evidence = match lookup {
            Some(Ok(lookup)) if !lookup.rows.is_empty() => {
                let populations: Vec<_> = lookup
                    .rows
                    .iter()
                    .map(|row| match row.text {
                        Some(TextPopulation::Null) => json!(null),
                        Some(TextPopulation::Empty) => json!(false),
                        Some(TextPopulation::Populated) => json!(true),
                        None => json!({"collection_error": true}),
                    })
                    .collect();
                let populated = lookup
                    .rows
                    .iter()
                    .all(|row| matches!(row.text, Some(TextPopulation::Populated)));
                let actual = json!({"populated": populated, "matches": populations});
                if populated {
                    DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                } else {
                    DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        DetectiveCaveat::TargetTextEmpty.english(),
                    )
                    .with_actual(actual)
                }
            }
            Some(Ok(_)) => target_dependency_unavailable(run_id, check_id, "target row is absent"),
            Some(Err(error)) => {
                builder.failed(CHECK_TARGET_TEXT, EvidenceSource::Counterfactual, error)
            }
            None => target_dependency_unavailable(run_id, check_id, "target lookup did not run"),
        };
        builder.push(
            case,
            evidence,
            &target_query_indices(builder, CHECK_TARGET_TEXT),
        );
    }

    pub(super) fn collect_vector(
        &self,
        case: &DetectiveCase,
        schema: &std::result::Result<SchemaMetadata, String>,
        vector_schema: &std::result::Result<Option<usize>, String>,
        lookup_dimensions: usize,
        lookup: Option<&std::result::Result<TargetLookup, String>>,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_TARGET_VECTOR);
        let expected_dimensions = case
            .original_run()
            .config()
            .model
            .as_ref()
            .map(|m| m.dimensions);
        let evidence = match vector_schema {
            Err(error) => DiagnosticEvidence::suspected(
                run_id,
                check_id,
                EvidenceSource::Counterfactual,
                error.clone(),
            )
            .with_actual(json!({
                "valid": false,
                "expected_dimensions": expected_dimensions,
                "schema": schema.as_ref().ok().and_then(|schema| vector_schema_actual(schema, case.original_run().config())),
            })),
            Ok(None) => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Engine,
                EvidenceUnavailable::MissingCapability {
                    capability: "target_vector_checks_require_a_raw_vector_search".into(),
                },
            ),
            Ok(Some(actual_dimensions))
                if *actual_dimensions > case.limits().max_vector_dimensions =>
            {
                DiagnosticEvidence::not_available(
                    run_id,
                    check_id,
                    EvidenceSource::Counterfactual,
                    EvidenceUnavailable::MissingCapability {
                        capability: format!(
                            "vector component inspection is bounded to {} dimensions",
                            case.limits().max_vector_dimensions
                        ),
                    },
                )
                .with_actual(json!({"actual_dimensions": actual_dimensions}))
            }
            Ok(Some(_)) if lookup_dimensions == 0 => DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Counterfactual,
                EvidenceUnavailable::Unknown {
                    reason: "vector components were not collected".into(),
                },
            ),
            Ok(Some(actual_dimensions)) => match lookup {
                Some(Ok(lookup)) if !lookup.rows.is_empty() => {
                    let rows: Vec<_> = lookup.rows.iter().map(vector_row_actual).collect();
                    let valid = lookup.rows.iter().all(|row| {
                        row.vector.len() == *actual_dimensions
                            && expected_dimensions == Some(*actual_dimensions)
                            && row.vector.iter().all(|value| value.is_some_and(f64::is_finite))
                    });
                    let actual = json!({
                        "valid": valid,
                        "expected_dimensions": expected_dimensions,
                        "actual_dimensions": actual_dimensions,
                        "matches": rows,
                    });
                    if valid {
                        DiagnosticEvidence::verified(
                            run_id,
                            check_id,
                            EvidenceSource::Counterfactual,
                            actual,
                        )
                    } else {
                        DiagnosticEvidence::suspected(
                            run_id,
                            check_id,
                            EvidenceSource::Counterfactual,
                            DetectiveCaveat::TargetVectorInvalid.english(),
                        )
                        .with_actual(actual)
                    }
                }
                Some(Ok(_)) => target_dependency_unavailable(run_id, check_id, "target row is absent"),
                Some(Err(error)) => {
                    builder.failed(CHECK_TARGET_VECTOR, EvidenceSource::Counterfactual, error)
                }
                None => target_dependency_unavailable(run_id, check_id, "target lookup did not run"),
            },
        };
        builder.push(
            case,
            evidence,
            &target_query_indices(builder, CHECK_TARGET_VECTOR),
        );
    }

    pub(super) async fn collect_filter_acceptance(
        &self,
        case: &DetectiveCase,
        lookup: Option<&std::result::Result<TargetLookup, String>>,
        id_type: Option<&DataType>,
        cancellation: &CancellationToken,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_METADATA_FILTERS);
        let filters = &case.original_run().config().filters;
        if filters.is_empty() {
            builder.push(case, DiagnosticEvidence::not_run(run_id, check_id), &[]);
            return;
        }
        let Some(Ok(base)) = lookup else {
            let evidence = match lookup {
                Some(Err(error)) => builder.failed(
                    CHECK_METADATA_FILTERS,
                    EvidenceSource::Counterfactual,
                    error,
                ),
                _ => target_dependency_unavailable(
                    run_id,
                    check_id,
                    "filter acceptance requires an existing target row",
                ),
            };
            builder.push(case, evidence, &[]);
            return;
        };
        if base.rows.is_empty() {
            builder.push(
                case,
                target_dependency_unavailable(
                    run_id,
                    check_id,
                    "filter acceptance requires an existing target row",
                ),
                &[],
            );
            return;
        }

        let mut observations = Vec::new();
        let mut query_indices = Vec::new();
        let mut failure = None;
        for (index, filter) in filters.iter().enumerate() {
            let sql = target_lookup_sql(case, 0, false, Some(&filter.expression), id_type);
            let query_index = builder.record_sql(
                CheckId::from(CHECK_METADATA_FILTERS),
                CounterfactualQueryKind::MetadataFilterAcceptance,
                sql.clone(),
            );
            query_indices.push(query_index);
            match self
                .lookup_target(
                    case,
                    sql,
                    0,
                    false,
                    case.limits().max_target_matches,
                    cancellation,
                )
                .await
            {
                Ok(filtered) => {
                    let unfiltered_count = base.rows.len();
                    let accepted_count = filtered.rows.len();
                    observations.push(json!({
                        "filter_index": index,
                        "stage": filter.stage,
                        "expression": filter.expression,
                        "accepted_count_at_least": accepted_count,
                        "unfiltered_count_at_least": unfiltered_count,
                        "accepted": accepted_count == unfiltered_count && !filtered.truncated && !base.truncated,
                        "count_complete": !filtered.truncated && !base.truncated,
                    }));
                }
                Err(error) => {
                    failure = Some(format!("filter {index}: {error}"));
                    break;
                }
            }
        }
        let actual = json!({"filters": observations});
        let evidence = if let Some(error) = failure {
            DiagnosticEvidence::not_available(
                run_id,
                check_id,
                EvidenceSource::Counterfactual,
                EvidenceUnavailable::CheckFailed { message: error },
            )
            .with_actual(actual)
        } else {
            let accepted = observations
                .iter()
                .all(|filter| filter.get("accepted").and_then(Value::as_bool) == Some(true));
            if accepted {
                DiagnosticEvidence::verified(
                    run_id,
                    check_id,
                    EvidenceSource::Counterfactual,
                    actual,
                )
            } else {
                DiagnosticEvidence::suspected(
                    run_id,
                    check_id,
                    EvidenceSource::Counterfactual,
                    DetectiveCaveat::FilterRejectsTarget.english(),
                )
                .with_actual(actual)
            }
        };
        builder.push(case, evidence, &query_indices);
    }
}
