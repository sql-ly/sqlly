//! Counterfactual detective checks that re-execute the original search with
//! one stage changed: exact versus ANN execution, and the search without its
//! reranker. Both are reconstructions at the pinned version, labeled
//! counterfactual; neither reads engine-internal candidate lists.

use sqlly_lance::SearchExecution;
use sqlly_retrieval::detective::{CHECK_ANN_EXACT_VS_ANN, CHECK_RERANKER_DEMOTION};

use super::*;

impl RetrievalDetective<'_> {
    pub(super) async fn collect_ann_exact_vs_ann(
        &self,
        case: &DetectiveCase,
        target_exists: bool,
        existing_exact: Option<&std::result::Result<NativeSearch, String>>,
        cancellation: &CancellationToken,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_ANN_EXACT_VS_ANN);
        let original = case.original_run().config();
        if original.execution != ExecutionMode::Approximate {
            builder.push(case, DiagnosticEvidence::not_run(run_id, check_id), &[]);
            return;
        }
        if raw_vector_parts(original).is_none() || !target_exists {
            let reason = if target_exists {
                "the exact-versus-ANN comparison requires a raw vector search"
            } else {
                "the exact-versus-ANN comparison requires an existing target row"
            };
            builder.push(
                case,
                target_dependency_unavailable(run_id, check_id, reason),
                &[],
            );
            return;
        }
        // Exact ranking with the original filters, deep enough to rank the
        // target; ANN exactly as the original request (same K and knobs).
        let mut exact = original.clone();
        exact.execution = ExecutionMode::Exact;
        exact.top_k = case.limits().max_exact_rows;
        exact.reranker = None;
        exact.index_params.clear();
        let mut ann = original.clone();
        ann.reranker = None;
        builder.record_search(
            check_id.clone(),
            CounterfactualQueryKind::AnnRankComparison,
            exact.clone(),
        );
        builder.record_search(
            check_id.clone(),
            CounterfactualQueryKind::AnnRankComparison,
            ann.clone(),
        );
        let owned_exact;
        let exact_result: &std::result::Result<NativeSearch, String> =
            if original.filters.is_empty()
                && let Some(reused) = existing_exact
            {
                reused
            } else {
                owned_exact = self.run_search(case, &exact, None, cancellation).await;
                &owned_exact
            };
        let ann_result = self.run_search(case, &ann, None, cancellation).await;
        let evidence = match (exact_result, ann_result) {
            (Ok(exact), Ok(ann)) => {
                let target = &case.target().record_id;
                let cutoff = original.top_k;
                let exact_rank = native_hit_rank(&exact.rows, target);
                let ann_rank = native_hit_rank(&ann.rows, target);
                let ann_used = ann.provenance.execution == SearchExecution::Ann;
                let actual = json!({
                    "top_k": cutoff,
                    "exact_rank": exact_rank,
                    "exact_rank_is_lower_bound_when_null": exact_rank.is_none()
                        && exact.rows.len() == case.limits().max_exact_rows,
                    "ann_rank": ann_rank,
                    "ann_execution": ann.provenance.execution,
                    "ann_index_params": original.index_params,
                    "exact_top_k_ids": native_ids(&exact.rows[..exact.rows.len().min(cutoff)]),
                    "ann_ids": native_ids(&ann.rows),
                    "original_rank": hit_rank(case.original_run().outcome().observed_hits(), target),
                    "label": "counterfactual: both searches were re-executed at the pinned version",
                });
                let exact_in_cutoff = exact_rank.is_some_and(|rank| rank <= cutoff);
                if !ann_used {
                    DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                    .with_caveat(DetectiveCaveat::AnnRanAsExact.english())
                } else if exact_in_cutoff && ann_rank.is_none_or(|rank| rank > cutoff) {
                    DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        DetectiveCaveat::AnnMiss.english(),
                    )
                    .with_actual(actual)
                } else if exact_in_cutoff {
                    DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                    .with_caveat(DetectiveCaveat::AnnReexecutionReturnsTarget.english())
                } else {
                    DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                    .with_caveat(DetectiveCaveat::OutsideExactTopK.english())
                }
            }
            (Err(error), _) => builder.failed(
                CHECK_ANN_EXACT_VS_ANN,
                EvidenceSource::Counterfactual,
                error,
            ),
            (_, Err(error)) => builder.failed(
                CHECK_ANN_EXACT_VS_ANN,
                EvidenceSource::Counterfactual,
                &error,
            ),
        };
        builder.push(
            case,
            evidence,
            &query_indices_for(builder, CHECK_ANN_EXACT_VS_ANN),
        );
    }

    pub(super) async fn collect_reranker_demotion(
        &self,
        case: &DetectiveCase,
        target_exists: bool,
        cancellation: &CancellationToken,
        builder: &mut ReportBuilder,
    ) {
        let run_id = case.original_run().run_id().clone();
        let check_id = CheckId::from(CHECK_RERANKER_DEMOTION);
        let original = case.original_run().config();
        if original.reranker.is_none() {
            builder.push(case, DiagnosticEvidence::not_run(run_id, check_id), &[]);
            return;
        }
        if raw_vector_parts(original).is_none() || !target_exists {
            let reason = if target_exists {
                "re-running without the reranker requires a raw vector search"
            } else {
                "re-running without the reranker requires an existing target row"
            };
            builder.push(
                case,
                target_dependency_unavailable(run_id, check_id, reason),
                &[],
            );
            return;
        }
        let mut without = original.clone();
        without.reranker = None;
        builder.record_search(
            check_id.clone(),
            CounterfactualQueryKind::RerankerRemoved,
            without.clone(),
        );
        let evidence = match self.run_search(case, &without, None, cancellation).await {
            Ok(search) => {
                let target = &case.target().record_id;
                let cutoff = original.top_k;
                let retrieval_rank = native_hit_rank(&search.rows, target);
                let reranked_rank = hit_rank(case.original_run().outcome().observed_hits(), target);
                let actual = json!({
                    "top_k": cutoff,
                    "rank_without_reranker": retrieval_rank,
                    "rank_in_original_reranked_results": reranked_rank,
                    "ids_without_reranker": native_ids(&search.rows),
                    "reranker": original.reranker,
                    "execution": search.provenance.execution,
                    "label": "counterfactual: the search was re-executed without the reranker; the reranked list is the recorded original run",
                });
                match (retrieval_rank, reranked_rank) {
                    (Some(_), None) => DiagnosticEvidence::suspected(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        DetectiveCaveat::RerankerDemotion.english(),
                    )
                    .with_actual(actual),
                    (Some(before), Some(after)) if after > before => DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                    .with_caveat(DetectiveCaveat::RerankerKeptTarget.english()),
                    (Some(_), Some(_)) => DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    ),
                    (None, _) => DiagnosticEvidence::verified(
                        run_id,
                        check_id,
                        EvidenceSource::Counterfactual,
                        actual,
                    )
                    .with_caveat(DetectiveCaveat::RerankerNotTheBlocker.english()),
                }
            }
            Err(error) => builder.failed(
                CHECK_RERANKER_DEMOTION,
                EvidenceSource::Counterfactual,
                &error,
            ),
        };
        builder.push(
            case,
            evidence,
            &query_indices_for(builder, CHECK_RERANKER_DEMOTION),
        );
    }
}
