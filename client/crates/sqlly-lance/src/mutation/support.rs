//! Sampling, head checks and the approval registry helpers.

use super::*;

pub(super) async fn read_sample(
    dataset: &Dataset,
    predicate: Option<&String>,
    limit: usize,
    cancellation: &CancellationToken,
) -> Result<Vec<RecordBatch>> {
    let mut scanner = dataset.scan();
    if let Some(predicate) = predicate {
        scanner
            .filter(predicate)
            .map_err(LanceError::lance("validate mutation predicate"))?;
    }
    scanner
        .limit(Some(limit as i64), None)
        .map_err(LanceError::lance("bound mutation preview"))?;
    let stream = cancellable(
        async {
            scanner
                .try_into_stream()
                .await
                .map_err(LanceError::lance("start mutation preview scan"))
        },
        cancellation,
    )
    .await?;
    cancellable(
        stream
            .map_err(LanceError::lance("read mutation preview"))
            .try_collect(),
        cancellation,
    )
    .await
}

pub(super) async fn evaluate_preview_batches(
    batches: Vec<RecordBatch>,
    table_name: &'static str,
    build_select: impl FnOnce(&ArrowSchema, &datafusion::dataframe::DataFrame) -> Result<Vec<Expr>>,
    cancellation: &CancellationToken,
) -> Result<Vec<RecordBatch>> {
    if batches.is_empty() {
        return Ok(Vec::new());
    }
    let schema = batches[0].schema();
    let table = MemTable::try_new(schema.clone(), vec![batches])
        .map_err(LanceError::datafusion("create mutation preview table"))?;
    let context = crate::sql::scoped_context();
    context
        .register_table(table_name, Arc::new(table))
        .map_err(LanceError::datafusion("register mutation preview table"))?;
    let dataframe = cancellable(
        async {
            context
                .table(table_name)
                .await
                .map_err(LanceError::datafusion("read mutation preview table"))
        },
        cancellation,
    )
    .await?;
    let expressions = build_select(&schema, &dataframe)?;
    let dataframe = dataframe
        .select(expressions)
        .map_err(LanceError::datafusion("plan mutation preview"))?;
    cancellable(
        async {
            dataframe
                .collect()
                .await
                .map_err(LanceError::datafusion("evaluate mutation preview"))
        },
        cancellation,
    )
    .await
}

pub(super) async fn update_samples(
    before: Vec<RecordBatch>,
    assignments: &BTreeMap<String, String>,
    cancellation: &CancellationToken,
) -> Result<Vec<RecordBatch>> {
    evaluate_preview_batches(
        before,
        "mutation_preview",
        |schema, dataframe| {
            let mut expressions = Vec::with_capacity(schema.fields().len());
            for field in schema.fields() {
                let expression = if let Some(value) = assignments.get(field.name()) {
                    dataframe
                        .parse_sql_expr(value)
                        .map_err(LanceError::datafusion("parse update preview expression"))?
                        .cast_to(field.data_type(), dataframe.schema())
                        .map_err(LanceError::datafusion("cast update preview expression"))?
                } else {
                    Expr::Column(datafusion::common::Column::new_unqualified(field.name()))
                };
                expressions.push(expression.alias(field.name()));
            }
            Ok(expressions)
        },
        cancellation,
    )
    .await
}

pub(super) fn bounded_batches(batches: &[RecordBatch], limit: usize) -> Vec<RecordBatch> {
    let mut remaining = limit;
    let mut bounded = Vec::new();
    for batch in batches {
        if remaining == 0 {
            break;
        }
        let take = remaining.min(batch.num_rows());
        bounded.push(batch.slice(0, take));
        remaining -= take;
    }
    bounded
}

pub(super) async fn checkout(
    dataset: &Dataset,
    version: u64,
    cancellation: &CancellationToken,
) -> Result<Dataset> {
    if version == 0 {
        return Err(LanceError::invalid_input(
            "version",
            "dataset versions start at 1",
        ));
    }
    let retained = cancellable(
        async {
            dataset
                .checkout_version(version)
                .await
                .map_err(LanceError::lance("checkout retained restore version"))
        },
        cancellation,
    )
    .await?;
    if retained.version_id() != version {
        return Err(LanceError::invalid_input(
            "version",
            format!("retained version {version} could not be resolved exactly"),
        ));
    }
    Ok(retained)
}

pub(super) async fn ensure_head(
    dataset: &Dataset,
    expected: u64,
    cancellation: &CancellationToken,
) -> Result<()> {
    let actual = cancellable(
        async {
            dataset
                .latest_version_id()
                .await
                .map_err(LanceError::lance("revalidate mutation head"))
        },
        cancellation,
    )
    .await?;
    if actual != expected {
        return Err(LanceError::StaleHead { expected, actual });
    }
    Ok(())
}

pub(super) fn consume_approval(
    state: &MutationState,
    approval: &ApprovedMutation,
) -> Result<PreviewRecord> {
    let now = Utc::now();
    let mut registry = lock_registry(&state.registry);
    let record =
        registry
            .previews
            .get(&approval.preview_id)
            .ok_or_else(|| LanceError::InvalidApproval {
                reason: "the approval is unknown, replayed, or belongs to another adapter"
                    .to_owned(),
            })?;
    if record.approval_id != Some(approval.approval_id)
        || record.operation_hash != approval.operation_hash
        || record.target != approval.target
        || record.observed_head_version != approval.observed_head_version
    {
        return Err(LanceError::InvalidApproval {
            reason: "the approval identity or contents do not match the issued preview".to_owned(),
        });
    }
    let record = registry
        .previews
        .remove(&approval.preview_id)
        .expect("approval record existed while locked");
    if record.expires_at.is_some_and(|expiry| expiry <= now) {
        return Err(LanceError::ApprovalExpired {
            expires_at: record.expires_at.expect("checked expiry"),
        });
    }
    Ok(record)
}

pub(super) fn prune_expired(registry: &mut ApprovalRegistry, now: DateTime<Utc>) {
    registry
        .previews
        .retain(|_, preview| preview.expires_at.is_none_or(|expiry| expiry > now));
}

pub(super) fn lock_registry(
    registry: &Mutex<ApprovalRegistry>,
) -> std::sync::MutexGuard<'_, ApprovalRegistry> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn next_id() -> u64 {
    NEXT_MUTATION_ID.fetch_add(1, Ordering::Relaxed)
}

/// A process-unique identifier shared by previews, approvals, and maintenance plans.
pub(crate) fn next_operation_id() -> u64 {
    next_id()
}
