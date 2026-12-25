//! Running a benchmark: exact references, ANN attempts, summaries and the
//! recall/latency frontier.

#[allow(clippy::wildcard_imports)]
use super::*;

pub async fn run_index_lab(
    adapter: &LanceAdapter,
    request: &IndexLabRequest,
    control: &IndexLabRunControl,
) -> Result<IndexLabReport, IndexLabError> {
    request.validate()?;
    let context = BenchmarkContext::capture(adapter);
    let resolved_version = match control.cancellation() {
        Some(_) => None,
        None => match adapter
            .schema(&request.table, request.version, &control.cancellation)
            .await
        {
            Ok(schema) if control.is_current() => Some(schema.resolved_version),
            Ok(_) => None,
            Err(LanceError::Cancelled) => None,
            Err(_) if control.cancellation().is_some() => None,
            Err(error) => return Err(IndexLabError::Resolve(error)),
        },
    };

    let mut configurations = Vec::with_capacity(request.configurations.len());
    let mut scans_used = 0;
    if let Some(resolved_version) = resolved_version {
        let exact_index = request
            .configurations
            .iter()
            .position(|configuration| configuration.mode == IndexLabMode::Exact)
            .expect("request validation requires one exact configuration");
        let exact = run_configuration(
            adapter,
            request,
            &request.configurations[exact_index],
            resolved_version,
            control,
            &mut scans_used,
            None,
        )
        .await;
        let references = exact_references(&exact);
        configurations.push(exact);
        for (index, configuration) in request.configurations.iter().enumerate() {
            if index != exact_index {
                configurations.push(
                    run_configuration(
                        adapter,
                        request,
                        configuration,
                        resolved_version,
                        control,
                        &mut scans_used,
                        Some(&references),
                    )
                    .await,
                );
            }
        }
    } else {
        for configuration in ordered_configurations(request) {
            configurations.push(unfinished_configuration(configuration, request, control));
        }
    }

    if let Some(cancellation) = control.cancellation() {
        for report in &mut configurations {
            if report.outcome == ConfigurationOutcome::SkippedUnsupported {
                continue;
            }
            let mut queries = std::mem::take(&mut report.queries);
            for query in &mut queries {
                if query.status == QueryBenchmarkStatus::Succeeded {
                    query.status = QueryBenchmarkStatus::Cancelled;
                    query.detail = Some(cancellation.detail().into());
                    query.cancellation = Some(cancellation);
                    query.exact_reference_count = None;
                    query.recall_at_k = SourcedMetric::not_applicable(cancellation.detail());
                    query.missed_ids.clear();
                }
            }
            let outcome = configuration_outcome(&queries);
            *report = summarize_configuration(
                report.configuration.clone(),
                outcome,
                report.skip_reason.clone(),
                queries,
                request.latency_policy,
            );
        }
    }

    let frontier_points = configurations
        .iter()
        .map(|configuration| frontier_point(configuration, request.frontier_policy))
        .collect::<Vec<_>>();
    let frontier = compare_frontier(&frontier_points);
    let resolved_metric = resolved_version.map_or_else(
        || {
            SourcedMetric::not_applicable(
                "the dataset version was not resolved before cancellation",
            )
        },
        |version| SourcedMetric::available(version, StatSource::Engine),
    );
    Ok(IndexLabReport {
        schema_version: INDEX_LAB_SCHEMA_VERSION,
        target: BenchmarkTarget {
            table: request.table.clone(),
            requested_version: request.version,
            resolved_version: resolved_metric,
            vector_column: request.vector_column.clone(),
            id_column: request.id_column.clone(),
            filter: request.filter.clone(),
            prefilter: request.prefilter,
            k: request.k,
            metric: request.metric,
        },
        query_set: request.query_set.clone(),
        repetitions: request.repetitions,
        exact_budget: ExactBudgetReport {
            max_scans: request.exact_scan_budget.max_scans,
            scans_used,
            source: StatSource::Measured,
        },
        latency_policy: request.latency_policy,
        frontier_policy: request.frontier_policy,
        context,
        configurations,
        frontier,
        caveats: vec![
            "Recall@K uses IDs returned by the exact reference, not human relevance judgments."
                .into(),
            "Fixed-K exact results cannot reveal a tied row immediately outside the cutoff; per-query tie caveats record this limitation.".into(),
            "The exact scan budget applies to exact reference attempts; an approximate request that the engine executes as a flat scan is labeled by its observed execution.".into(),
            "Latency includes adapter search setup, available plan capture, and complete result-stream consumption.".into(),
        ],
    })
}

fn ordered_configurations(request: &IndexLabRequest) -> Vec<&IndexLabConfiguration> {
    let exact = request
        .configurations
        .iter()
        .filter(|configuration| configuration.mode == IndexLabMode::Exact);
    let approximate = request
        .configurations
        .iter()
        .filter(|configuration| configuration.mode != IndexLabMode::Exact);
    exact.chain(approximate).collect()
}

fn unfinished_configuration(
    configuration: &IndexLabConfiguration,
    request: &IndexLabRequest,
    control: &IndexLabRunControl,
) -> ConfigurationReport {
    let cancellation = control
        .cancellation()
        .unwrap_or(BenchmarkCancellation::Requested);
    let queries = request
        .query_set
        .queries
        .iter()
        .map(|query| {
            QueryBenchmark::not_run(
                &query.id,
                QueryBenchmarkStatus::Cancelled,
                cancellation.detail().into(),
                Some(cancellation),
            )
        })
        .collect();
    summarize_configuration(
        configuration.clone(),
        ConfigurationOutcome::Cancelled,
        None,
        queries,
        request.latency_policy,
    )
}

#[derive(Clone)]
struct ExactReference {
    hits: Vec<BenchmarkHit>,
    caveats: Vec<String>,
}

async fn run_configuration(
    adapter: &LanceAdapter,
    request: &IndexLabRequest,
    configuration: &IndexLabConfiguration,
    resolved_version: u64,
    control: &IndexLabRunControl,
    scans_used: &mut usize,
    references: Option<&BTreeMap<String, ExactReference>>,
) -> ConfigurationReport {
    let mut queries = Vec::with_capacity(request.query_set.queries.len());
    for query in &request.query_set.queries {
        if let Some(cancellation) = control.cancellation() {
            queries.push(QueryBenchmark::not_run(
                &query.id,
                QueryBenchmarkStatus::Cancelled,
                cancellation.detail().into(),
                Some(cancellation),
            ));
            continue;
        }
        if configuration.mode == IndexLabMode::Exact
            && scans_used.saturating_add(request.repetitions) > request.exact_scan_budget.max_scans
        {
            queries.push(QueryBenchmark::not_run(
                &query.id,
                QueryBenchmarkStatus::Censored,
                format!(
                    "the exact scan budget has {} scans remaining and this query requires {} attempts",
                    request
                        .exact_scan_budget
                        .max_scans
                        .saturating_sub(*scans_used),
                    request.repetitions
                ),
                None,
            ));
            continue;
        }

        let mut benchmark = QueryBenchmark {
            query_id: query.id.clone(),
            status: QueryBenchmarkStatus::Succeeded,
            detail: None,
            cancellation: None,
            attempts: Vec::with_capacity(request.repetitions),
            exact_reference_count: None,
            recall_at_k: SourcedMetric::not_applicable("recall has not been evaluated"),
            missed_ids: Vec::new(),
            caveats: Vec::new(),
        };
        for repetition in 0..request.repetitions {
            if let Some(cancellation) = control.cancellation() {
                benchmark.status = QueryBenchmarkStatus::Cancelled;
                benchmark.cancellation = Some(cancellation);
                benchmark.detail = Some(cancellation.detail().into());
                benchmark.attempts.push(SearchAttempt::not_run(
                    repetition,
                    AttemptStatus::Cancelled,
                    cancellation.detail().into(),
                ));
                break;
            }
            if configuration.mode == IndexLabMode::Exact {
                *scans_used += 1;
            }
            let mut search_request = SearchRequest::new(
                request.table.clone(),
                request.vector_column.clone(),
                query.vector.clone(),
            );
            search_request.version = Some(resolved_version);
            search_request.k = request.k;
            search_request.mode = match configuration.mode {
                IndexLabMode::Exact => SearchMode::Exact,
                IndexLabMode::Approximate => SearchMode::Approximate,
            };
            search_request.metric = request.metric;
            search_request.projection = vec![request.id_column.clone()];
            search_request.filter = request.filter.clone();
            search_request.prefilter = request.prefilter;
            search_request.nprobes = configuration.ann.nprobes;
            search_request.refine_factor = configuration.ann.refine_factor;
            search_request.ef = configuration.ann.ef;
            search_request.distance_range = None;
            search_request.fast_search = configuration.ann.fast_search;
            let attempt = measure_attempt(adapter, search_request, control, repetition).await;
            let failed = attempt.status != AttemptStatus::Succeeded;
            benchmark.attempts.push(attempt);
            if failed {
                let attempt = benchmark.attempts.last().expect("attempt was recorded");
                benchmark.status = if attempt.status == AttemptStatus::Cancelled {
                    QueryBenchmarkStatus::Cancelled
                } else {
                    QueryBenchmarkStatus::Failed
                };
                benchmark.cancellation = control.cancellation();
                benchmark.detail = attempt.error.clone();
                break;
            }
            if let Some(cancellation) = control.cancellation() {
                benchmark.status = QueryBenchmarkStatus::Cancelled;
                benchmark.cancellation = Some(cancellation);
                benchmark.detail = Some(cancellation.detail().into());
                break;
            }
        }

        if benchmark.status == QueryBenchmarkStatus::Succeeded {
            let first_ids = benchmark
                .attempts
                .first()
                .map(|attempt| hit_ids(&attempt.hits))
                .unwrap_or_default();
            if benchmark
                .attempts
                .iter()
                .skip(1)
                .any(|attempt| hit_ids(&attempt.hits) != first_ids)
            {
                benchmark.status = QueryBenchmarkStatus::Failed;
                benchmark.detail = Some(
                    "repeated searches returned different ordered IDs; recall and latency were excluded"
                        .into(),
                );
            }
        }

        if benchmark.status == QueryBenchmarkStatus::Succeeded {
            let hits = benchmark.attempts[0].hits.clone();
            match configuration.mode {
                IndexLabMode::Exact => {
                    let caveats = reference_caveats(&hits, request.k);
                    benchmark.exact_reference_count = Some(hits.len());
                    benchmark.recall_at_k = exact_recall(&hits);
                    benchmark.caveats = caveats;
                }
                IndexLabMode::Approximate => {
                    if let Some(reference) = references.and_then(|all| all.get(&query.id)) {
                        benchmark.exact_reference_count = Some(reference.hits.len());
                        benchmark.caveats = reference.caveats.clone();
                        let (recall, missed) = ann_recall(&hits, reference);
                        benchmark.recall_at_k = recall;
                        benchmark.missed_ids = missed;
                    } else {
                        benchmark.recall_at_k = SourcedMetric::not_applicable(
                            "the exact reference failed, was cancelled, or was censored",
                        );
                    }
                }
            }
        } else {
            benchmark.recall_at_k = SourcedMetric::not_applicable(
                benchmark
                    .detail
                    .clone()
                    .unwrap_or_else(|| "the query did not complete successfully".into()),
            );
        }
        queries.push(benchmark);
    }

    let outcome = configuration_outcome(&queries);
    summarize_configuration(
        configuration.clone(),
        outcome,
        None,
        queries,
        request.latency_policy,
    )
}

async fn measure_attempt(
    adapter: &LanceAdapter,
    request: SearchRequest,
    control: &IndexLabRunControl,
    repetition: usize,
) -> SearchAttempt {
    let started = Instant::now();
    let result = adapter
        .search(request.clone(), control.cancellation.clone())
        .await;
    let mut attempt = SearchAttempt {
        repetition,
        status: AttemptStatus::Succeeded,
        latency: None,
        hits: Vec::new(),
        observed_execution: None,
        raw_engine_plan: None,
        engine_source: StatSource::Engine,
        error: None,
    };
    let measured_nanos;
    match result {
        Err(error) => {
            measured_nanos = elapsed_nanos(started);
            attempt.status = if matches!(error, LanceError::Cancelled) {
                AttemptStatus::Cancelled
            } else {
                AttemptStatus::Failed
            };
            attempt.engine_source = StatSource::NotAvailable;
            attempt.error = Some(error.to_string());
        }
        Ok(result) => {
            let provenance = result.provenance.clone();
            attempt.observed_execution = Some(provenance.execution);
            attempt.raw_engine_plan = provenance.execution_plan.clone();
            let batches = result.stream.try_collect::<Vec<RecordBatch>>().await;
            measured_nanos = elapsed_nanos(started);
            match batches {
                Err(error) => {
                    attempt.status = if matches!(error, LanceError::Cancelled) {
                        AttemptStatus::Cancelled
                    } else {
                        AttemptStatus::Failed
                    };
                    attempt.error = Some(error.to_string());
                }
                Ok(batches) => match validate_and_extract_hits(&batches, &request, &provenance) {
                    Ok(hits) => attempt.hits = hits,
                    Err(error) => {
                        attempt.status = AttemptStatus::Failed;
                        attempt.error = Some(error);
                    }
                },
            }
        }
    }
    attempt.latency = Some(LatencyMeasurement::measured(measured_nanos));
    if let Some(cancellation) = control.cancellation() {
        attempt.status = AttemptStatus::Cancelled;
        attempt.error = Some(cancellation.detail().into());
        attempt.hits.clear();
    }
    attempt
}

fn elapsed_nanos(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

fn validate_and_extract_hits(
    batches: &[RecordBatch],
    request: &SearchRequest,
    provenance: &SearchProvenance,
) -> Result<Vec<BenchmarkHit>, String> {
    if provenance.run.tables.len() != 1 {
        return Err("the engine returned ambiguous table provenance".into());
    }
    let table = &provenance.run.tables[0];
    if table.table != request.table || Some(table.version) != request.version {
        return Err("the engine searched a different table or dataset version".into());
    }
    if provenance.score.metric != request.metric {
        return Err("the engine changed the requested distance metric".into());
    }
    let expected_filter = match (&request.filter, request.prefilter) {
        (None, _) => FilterSemantics::NotRequested,
        (Some(_), true) => FilterSemantics::Prefilter,
        (Some(_), false) => FilterSemantics::Postfilter,
    };
    if provenance.filter != expected_filter {
        return Err("the engine changed the requested filter semantics".into());
    }
    if request.mode == SearchMode::Exact && provenance.execution != SearchExecution::Exact {
        return Err("the exact reference was not executed as an exact search".into());
    }

    let [id_column] = request.projection.as_slice() else {
        return Err("the benchmark requires exactly one projected ID column".into());
    };
    let mut hits = Vec::new();
    let mut seen = BTreeSet::new();
    for batch in batches {
        let schema = batch.schema();
        let id_index = schema
            .fields()
            .iter()
            .position(|field| field.name() == id_column)
            .ok_or_else(|| format!("the search result has no `{id_column}` ID column"))?;
        let distance_index = schema
            .fields()
            .iter()
            .position(|field| field.name() == "_distance");
        for row in 0..batch.num_rows() {
            let values = sqlly_engines::lance::arrow::row_values(batch, row);
            let id = cell_id(values.get(id_index))?;
            if !seen.insert(id.clone()) {
                return Err(format!("the search result contains duplicate ID `{id}`"));
            }
            let distance = match distance_index.and_then(|index| values.get(index)) {
                None | Some(CellValue::Null) => None,
                Some(CellValue::F64(value)) if value.is_finite() => Some(*value),
                Some(CellValue::I64(value)) => Some(*value as f64),
                Some(_) => return Err("the search result contains an invalid distance".into()),
            };
            hits.push(BenchmarkHit { id, distance });
        }
    }
    if hits.len() > request.k {
        return Err(format!(
            "the engine returned {} IDs, above the requested K={}",
            hits.len(),
            request.k
        ));
    }
    Ok(hits)
}

fn cell_id(value: Option<&CellValue>) -> Result<String, String> {
    match value {
        Some(CellValue::I64(value)) => Ok(value.to_string()),
        Some(CellValue::F64(value)) if value.is_finite() => Ok(value.to_string()),
        Some(CellValue::String(value)) if !value.is_empty() => Ok(value.clone()),
        Some(CellValue::Bool(value)) => Ok(value.to_string()),
        Some(CellValue::Bytes(value)) => {
            let mut encoded = String::with_capacity(value.len() * 2);
            for byte in value {
                use std::fmt::Write;
                write!(encoded, "{byte:02x}").expect("writing to a string cannot fail");
            }
            Ok(encoded)
        }
        Some(CellValue::String(_)) => Err("record IDs must not be empty strings".into()),
        Some(CellValue::Null) | None => Err("record IDs must not be null".into()),
        Some(CellValue::F64(_)) => Err("record IDs must be finite".into()),
    }
}

fn hit_ids(hits: &[BenchmarkHit]) -> Vec<String> {
    hits.iter().map(|hit| hit.id.clone()).collect()
}

fn exact_recall(hits: &[BenchmarkHit]) -> SourcedMetric<f64> {
    if hits.is_empty() {
        SourcedMetric::not_applicable("the exact reference is empty; recall@K is undefined")
    } else {
        SourcedMetric::available(1.0, StatSource::Derived)
            .with_caveat("the exact configuration defines the reference IDs")
    }
}

fn reference_caveats(hits: &[BenchmarkHit], k: usize) -> Vec<String> {
    let mut caveats = Vec::new();
    if hits.len() < k {
        caveats.push(format!(
            "the exact reference contains {} IDs, fewer than K={k}; recall uses that observed denominator",
            hits.len()
        ));
    } else {
        caveats.push(
            "a tie straddling the K cutoff cannot be ruled out without an additional exact row; recall uses the engine's fixed-K IDs"
                .into(),
        );
    }
    if let Some(last) = hits.last().and_then(|hit| hit.distance)
        && hits
            .iter()
            .take(hits.len().saturating_sub(1))
            .any(|hit| hit.distance == Some(last))
    {
        caveats.push(
            "the exact reference has equal distances at its K boundary; ID recall is sensitive to engine tie ordering"
                .into(),
        );
    }
    caveats
}

fn ann_recall(
    hits: &[BenchmarkHit],
    reference: &ExactReference,
) -> (SourcedMetric<f64>, Vec<String>) {
    if reference.hits.is_empty() {
        return (
            SourcedMetric::not_applicable("the exact reference is empty; recall@K is undefined"),
            Vec::new(),
        );
    }
    let ann_ids: BTreeSet<_> = hits.iter().map(|hit| hit.id.as_str()).collect();
    let matched = reference
        .hits
        .iter()
        .filter(|hit| ann_ids.contains(hit.id.as_str()))
        .count();
    let missed_ids = reference
        .hits
        .iter()
        .filter(|hit| !ann_ids.contains(hit.id.as_str()))
        .map(|hit| hit.id.clone())
        .collect();
    let mut recall = SourcedMetric::available(
        matched as f64 / reference.hits.len() as f64,
        StatSource::Derived,
    );
    recall.caveats = reference.caveats.clone();
    (recall, missed_ids)
}

fn exact_references(configuration: &ConfigurationReport) -> BTreeMap<String, ExactReference> {
    configuration
        .queries
        .iter()
        .filter(|query| query.status == QueryBenchmarkStatus::Succeeded)
        .filter_map(|query| {
            let hits = query.attempts.first()?.hits.clone();
            Some((
                query.query_id.clone(),
                ExactReference {
                    caveats: query.caveats.clone(),
                    hits,
                },
            ))
        })
        .collect()
}

fn configuration_outcome(queries: &[QueryBenchmark]) -> ConfigurationOutcome {
    if queries
        .iter()
        .all(|query| query.status == QueryBenchmarkStatus::Censored)
    {
        ConfigurationOutcome::Censored
    } else if queries
        .iter()
        .any(|query| query.status == QueryBenchmarkStatus::Cancelled)
    {
        ConfigurationOutcome::Cancelled
    } else if queries
        .iter()
        .any(|query| query.status != QueryBenchmarkStatus::Succeeded)
    {
        ConfigurationOutcome::Partial
    } else {
        ConfigurationOutcome::Completed
    }
}

fn summarize_configuration(
    configuration: IndexLabConfiguration,
    outcome: ConfigurationOutcome,
    skip_reason: Option<String>,
    queries: Vec<QueryBenchmark>,
    latency_policy: LatencyPolicy,
) -> ConfigurationReport {
    let mut counts = QueryCounts {
        total: queries.len(),
        succeeded: 0,
        failed: 0,
        cancelled: 0,
        censored: 0,
        skipped_unsupported: 0,
        quality_excluded: 0,
        source: StatSource::Derived,
    };
    for query in &queries {
        match query.status {
            QueryBenchmarkStatus::Succeeded => counts.succeeded += 1,
            QueryBenchmarkStatus::Failed => counts.failed += 1,
            QueryBenchmarkStatus::Cancelled => counts.cancelled += 1,
            QueryBenchmarkStatus::Censored => counts.censored += 1,
            QueryBenchmarkStatus::SkippedUnsupported => counts.skipped_unsupported += 1,
        }
        if query.recall_at_k.value.is_none() {
            counts.quality_excluded += 1;
        }
    }

    let recall_values = queries
        .iter()
        .filter_map(|query| query.recall_at_k.value)
        .collect::<Vec<_>>();
    let mut recall_at_k = if recall_values.is_empty() {
        SourcedMetric::not_applicable(
            "no successful query has a nonempty exact reference and measured recall",
        )
    } else {
        SourcedMetric::available(
            recall_values.iter().sum::<f64>() / recall_values.len() as f64,
            StatSource::Derived,
        )
    };
    recall_at_k.caveats.push(format!(
        "macro average over {} successful queries with nonempty exact references; failed, cancelled, censored, unsupported, and empty-reference queries are excluded",
        recall_values.len()
    ));
    if queries.iter().any(|query| !query.caveats.is_empty()) {
        recall_at_k
            .caveats
            .push("one or more queries have partial-ground-truth or fixed-K tie caveats".into());
    }

    let samples = queries
        .iter()
        .filter(|query| query.status == QueryBenchmarkStatus::Succeeded)
        .flat_map(|query| query.attempts.iter())
        .filter(|attempt| attempt.status == AttemptStatus::Succeeded)
        .filter_map(|attempt| attempt.latency)
        .filter(|latency| latency.source == sqlly_retrieval::LatencySource::Measured)
        .map(|latency| latency.nanos)
        .collect::<Vec<_>>();
    let latency = LatencySummary {
        p50_nanos: percentile_metric(&samples, LatencyPercentile::P50, latency_policy),
        p95_nanos: percentile_metric(&samples, LatencyPercentile::P95, latency_policy),
        measured_sample_count: samples.len(),
        sample_source: if samples.is_empty() {
            StatSource::NotAvailable
        } else {
            StatSource::Measured
        },
    };
    ConfigurationReport {
        configuration,
        outcome,
        skip_reason,
        queries,
        counts,
        recall_at_k,
        latency,
    }
}

fn percentile_metric(
    samples: &[u64],
    percentile: LatencyPercentile,
    policy: LatencyPolicy,
) -> SourcedMetric<f64> {
    let (probability, required) = match percentile {
        LatencyPercentile::P50 => (0.50, policy.min_p50_samples),
        LatencyPercentile::P95 => (0.95, policy.min_p95_samples),
    };
    if samples.len() < required {
        return SourcedMetric::not_applicable(format!(
            "{} measured successful samples are available; the declared policy requires {required}",
            samples.len()
        ));
    }
    match type_7_percentile(samples, probability) {
        Ok(metric) => match metric.value {
            Some(value) => SourcedMetric::available(value, StatSource::Derived),
            None => SourcedMetric::not_applicable(
                metric
                    .reason
                    .unwrap_or_else(|| "the percentile is unavailable".into()),
            ),
        },
        Err(error) => SourcedMetric::not_applicable(format!(
            "the declared Type-7 percentile calculation failed: {error}"
        )),
    }
}

pub(super) fn frontier_point(
    configuration: &ConfigurationReport,
    policy: FrontierPolicy,
) -> FrontierPoint {
    let latency_nanos = match policy.latency_percentile {
        LatencyPercentile::P50 => configuration.latency.p50_nanos.clone(),
        LatencyPercentile::P95 => configuration.latency.p95_nanos.clone(),
    };
    let exclusion_reason = if configuration.outcome != ConfigurationOutcome::Completed {
        Some(format!(
            "configuration outcome {:?} is incomplete; failed, cancelled, censored, and unsupported runs are excluded",
            configuration.outcome
        ))
    } else if configuration.counts.quality_excluded != 0 {
        Some("at least one query lacks measured recall".into())
    } else {
        None
    };
    FrontierPoint {
        configuration_id: configuration.configuration.id.clone(),
        recall_at_k: configuration.recall_at_k.clone(),
        latency_nanos,
        exclusion_reason,
    }
}

pub fn compare_frontier(points: &[FrontierPoint]) -> Vec<FrontierEntry> {
    let mut eligible = Vec::new();
    let mut entries = BTreeMap::new();
    for point in points {
        let mut exclusion = point.exclusion_reason.clone();
        if exclusion.is_none() && point.recall_at_k.value.is_none() {
            exclusion = point
                .recall_at_k
                .reason
                .clone()
                .or_else(|| Some("measured recall is unavailable".into()));
        }
        if exclusion.is_none() && point.latency_nanos.value.is_none() {
            exclusion = point.latency_nanos.reason.clone().or_else(|| {
                Some("measured latency is unavailable at the selected percentile".into())
            });
        }
        if let Some(recall) = point.recall_at_k.value
            && (!recall.is_finite() || !(0.0..=1.0).contains(&recall))
        {
            exclusion = Some("recorded recall is non-finite or outside 0..=1".into());
        }
        if let Some(latency) = point.latency_nanos.value
            && (!latency.is_finite() || latency < 0.0)
        {
            exclusion = Some("recorded latency is non-finite or negative".into());
        }
        if let Some(reason) = exclusion {
            entries.insert(
                point.configuration_id.clone(),
                FrontierEntry {
                    configuration_id: point.configuration_id.clone(),
                    included: false,
                    pareto_optimal: false,
                    dominated_by: Vec::new(),
                    exclusion_reason: Some(reason),
                    source: StatSource::Derived,
                },
            );
        } else {
            eligible.push(point);
        }
    }

    for point in &eligible {
        let recall = point
            .recall_at_k
            .value
            .expect("eligible points have recall");
        let latency = point
            .latency_nanos
            .value
            .expect("eligible points have latency");
        let dominated_by = eligible
            .iter()
            .filter(|candidate| candidate.configuration_id != point.configuration_id)
            .filter(|candidate| {
                let candidate_recall = candidate
                    .recall_at_k
                    .value
                    .expect("eligible points have recall");
                let candidate_latency = candidate
                    .latency_nanos
                    .value
                    .expect("eligible points have latency");
                candidate_recall >= recall
                    && candidate_latency <= latency
                    && (candidate_recall > recall || candidate_latency < latency)
            })
            .map(|candidate| candidate.configuration_id.clone())
            .collect::<Vec<_>>();
        entries.insert(
            point.configuration_id.clone(),
            FrontierEntry {
                configuration_id: point.configuration_id.clone(),
                included: true,
                pareto_optimal: dominated_by.is_empty(),
                dominated_by,
                exclusion_reason: None,
                source: StatSource::Derived,
            },
        );
    }
    entries.into_values().collect()
}
