//! Per-query ranking metrics (precision, recall, MRR, nDCG) from judged hits.

use super::*;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryMetricEvaluation {
    pub metrics: MetricSet,
    pub coverage: JudgmentCoverage,
}

pub fn evaluate_hits(
    judgments: &BTreeMap<RecordId, Judgment>,
    hits: &[SearchHit],
    top_k: usize,
) -> Result<QueryMetricEvaluation> {
    if top_k == 0 {
        return Err(RetrievalError::ZeroK);
    }
    validate_hits(hits, hits.len())?;
    for (record_id, judgment) in judgments {
        record_id.validate("judgment record ID")?;
        judgment.validate()?;
    }
    evaluate_hits_validated(judgments, hits, top_k)
}

pub(super) fn evaluate_hits_validated(
    judgments: &BTreeMap<RecordId, Judgment>,
    hits: &[SearchHit],
    top_k: usize,
) -> Result<QueryMetricEvaluation> {
    let hits = &hits[..hits.len().min(top_k)];
    let mut ideal_grades: Vec<u32> = judgments
        .values()
        .filter(|judgment| judgment.grade > 0)
        .map(|judgment| judgment.grade)
        .collect();
    let positive_count = ideal_grades.len();

    let mut unjudged_hit_ids = Vec::new();
    let mut relevant_retrieved = 0_usize;
    let mut first_relevant_index: Option<usize> = None;
    let mut dcg = 0.0_f64;

    for (index, hit) in hits.iter().enumerate() {
        match judgments.get(&hit.record_id) {
            None => unjudged_hit_ids.push(hit.record_id.clone()),
            Some(judgment) if judgment.grade > 0 => {
                relevant_retrieved += 1;
                if first_relevant_index.is_none() {
                    first_relevant_index = Some(index);
                }
                if positive_count > 0 {
                    dcg += graded_gain(judgment.grade)? / ((index + 2) as f64).log2();
                }
            }
            Some(_) => {}
        }
    }

    let coverage = JudgmentCoverage {
        judged_hit_count: hits.len() - unjudged_hit_ids.len(),
        unjudged_hit_count: unjudged_hit_ids.len(),
        unjudged_hit_ids,
        positive_judgment_count: positive_count,
    };
    let mut metrics = MetricSet::default();
    if positive_count == 0 {
        for name in QUALITY_METRICS {
            metrics.insert(
                name,
                MetricValue::not_applicable("query has no positive relevance judgments"),
            );
        }
        return Ok(QueryMetricEvaluation { metrics, coverage });
    }

    let hit = if relevant_retrieved == 0 { 0.0 } else { 1.0 };
    let precision = relevant_retrieved as f64 / top_k as f64;
    let recall = relevant_retrieved as f64 / positive_count as f64;
    let reciprocal_rank = first_relevant_index.map_or(0.0, |index| 1.0 / (index + 1) as f64);
    for (name, value) in [
        (HIT_AT_K, hit),
        (PRECISION_AT_K, precision),
        (RECALL_AT_K, recall),
        (MRR_AT_K, reciprocal_rank),
    ] {
        if !value.is_finite() {
            return Err(RetrievalError::InvalidDomain(format!(
                "metric `{name}` produced a non-finite value"
            )));
        }
        let metric = if coverage.is_complete() {
            MetricValue::available(value)
        } else {
            MetricValue::incomplete(
                value,
                "computed from explicit judgments; unjudged hits may be relevant and are not declared irrelevant",
            )
        };
        metrics.insert(name, metric);
    }

    let idcg = compute_idcg(&mut ideal_grades, top_k)?;
    let ndcg = finalize_ndcg(dcg, idcg, coverage.is_complete())?.map(|components| components.ndcg);
    metrics.insert(NDCG_AT_K, ndcg);
    Ok(QueryMetricEvaluation { metrics, coverage })
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NdcgComponents {
    pub dcg: f64,
    pub idcg: f64,
    pub ndcg: f64,
}

/// Standard nDCG@K: DCG over the first K hits divided by the IDCG of the best
/// K judged grades, so a ranking that places the K best documents first scores
/// 1.0 even when more than K positives are judged.
pub fn ndcg_at_k(
    judgments: &BTreeMap<RecordId, Judgment>,
    hits: &[SearchHit],
    top_k: usize,
) -> Result<MetricValue<NdcgComponents>> {
    if top_k == 0 {
        return Err(RetrievalError::ZeroK);
    }
    validate_hits(hits, hits.len())?;
    for (record_id, judgment) in judgments {
        record_id.validate("judgment record ID")?;
        judgment.validate()?;
    }
    let mut ideal_grades: Vec<u32> = judgments
        .values()
        .filter(|judgment| judgment.grade > 0)
        .map(|judgment| judgment.grade)
        .collect();
    if ideal_grades.is_empty() {
        return Ok(MetricValue::not_applicable(
            "query has no positive relevance judgments",
        ));
    }
    let hits = &hits[..hits.len().min(top_k)];
    let mut dcg = 0.0_f64;
    let mut complete = true;
    for (index, hit) in hits.iter().enumerate() {
        match judgments.get(&hit.record_id) {
            None => complete = false,
            Some(judgment) if judgment.grade > 0 => {
                dcg += graded_gain(judgment.grade)? / ((index + 2) as f64).log2();
            }
            Some(_) => {}
        }
    }
    let idcg = compute_idcg(&mut ideal_grades, top_k)?;
    finalize_ndcg(dcg, idcg, complete)
}

fn compute_idcg(ideal_grades: &mut Vec<u32>, top_k: usize) -> Result<f64> {
    if ideal_grades.len() > top_k {
        ideal_grades.select_nth_unstable_by(top_k, |left, right| right.cmp(left));
        ideal_grades.truncate(top_k);
    }
    ideal_grades.sort_unstable_by(|left, right| right.cmp(left));
    let mut idcg = 0.0_f64;
    for (index, &grade) in ideal_grades.iter().enumerate() {
        idcg += graded_gain(grade)? / ((index + 2) as f64).log2();
    }
    Ok(idcg)
}

fn finalize_ndcg(dcg: f64, idcg: f64, complete: bool) -> Result<MetricValue<NdcgComponents>> {
    if !dcg.is_finite() || !idcg.is_finite() || idcg <= 0.0 {
        return Err(RetrievalError::InvalidDomain(
            "nDCG computation produced invalid DCG values".into(),
        ));
    }
    let ndcg = dcg / idcg;
    if !ndcg.is_finite() {
        return Err(RetrievalError::InvalidDomain(
            "nDCG computation produced a non-finite value".into(),
        ));
    }
    let components = NdcgComponents { dcg, idcg, ndcg };
    if complete {
        Ok(MetricValue::available(components))
    } else {
        Ok(MetricValue::incomplete(
            components,
            "DCG uses explicit grades only; unjudged hits may be relevant",
        ))
    }
}

pub(super) fn graded_gain(grade: u32) -> Result<f64> {
    if grade == 0 {
        return Ok(0.0);
    }
    if grade <= 53 {
        return Ok(((1_u64 << grade) - 1) as f64);
    }
    if grade <= 1023 {
        let power = f64::from_bits((u64::from(grade) + 1023) << 52);
        return Ok(power - 1.0);
    }
    Err(RetrievalError::InvalidDomain(
        "relevance grade is too large for finite nDCG gain".into(),
    ))
}
