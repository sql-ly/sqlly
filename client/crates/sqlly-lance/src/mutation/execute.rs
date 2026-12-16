//! Applies an approved mutation to the dataset.

use super::*;

pub(super) async fn execute_mutation(
    dataset: &Dataset,
    operation: &MutationIntent,
    observed_head_version: u64,
    operation_hash: &str,
    merge_expected: Option<(u64, u64)>,
    cancellation: &CancellationToken,
) -> Result<CommitExecution> {
    match operation {
        MutationIntent::Append { batches, .. } => {
            let affected_rows = append_row_count(batches)?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let params = WriteParams {
                mode: WriteMode::Append,
                ..Default::default()
            };
            let source = Arc::new(dataset.clone());
            let transaction = cancellable(
                async {
                    InsertBuilder::new(source.clone())
                        .with_params(&params)
                        .execute_uncommitted(batches.clone())
                        .await
                        .map_err(LanceError::lance("stage append"))
                },
                cancellation,
            )
            .await?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let committed = cancellable(
                async {
                    CommitBuilder::new(source)
                        .with_max_retries(0)
                        .execute(transaction)
                        .await
                        .map_err(LanceError::lance("commit append"))
                },
                cancellation,
            )
            .await?;
            Ok(CommitExecution {
                dataset: committed,
                affected_rows,
                outcome: MutationOutcome::Committed,
                restored_version: None,
            })
        }
        MutationIntent::Delete {
            predicate,
            expected_count,
            ..
        } => {
            let count = matching_count(dataset, predicate, cancellation).await?;
            ensure_expected_count(*expected_count, count)?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let source = Arc::new(dataset.clone());
            let staged = cancellable(
                async {
                    DeleteBuilder::new(source.clone(), predicate)
                        .conflict_retries(0)
                        .execute_uncommitted()
                        .await
                        .map_err(LanceError::lance("stage delete"))
                },
                cancellation,
            )
            .await?;
            ensure_expected_count(*expected_count, staged.num_deleted_rows)?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let mut commit = CommitBuilder::new(source).with_max_retries(0);
            if let Some(affected_rows) = staged.affected_rows {
                commit = commit.with_affected_rows(affected_rows);
            }
            let committed = cancellable(
                async {
                    commit
                        .execute(staged.transaction)
                        .await
                        .map_err(LanceError::lance("commit delete"))
                },
                cancellation,
            )
            .await?;
            Ok(CommitExecution {
                dataset: committed,
                affected_rows: staged.num_deleted_rows,
                outcome: MutationOutcome::Committed,
                restored_version: None,
            })
        }
        MutationIntent::Update {
            predicate,
            assignments,
            expected_count,
            ..
        } => {
            validate_update(dataset, predicate, assignments)?;
            let count = matching_count(dataset, predicate, cancellation).await?;
            ensure_expected_count(*expected_count, count)?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let mut builder = UpdateBuilder::new(Arc::new(dataset.clone()))
                .update_where(predicate)
                .map_err(LanceError::lance("validate update predicate"))?
                .conflict_retries(0);
            for (column, expression) in assignments {
                builder = builder
                    .set(column, expression)
                    .map_err(LanceError::lance("validate update assignment"))?;
            }
            let result = cancellable(
                async {
                    builder
                        .build()
                        .map_err(LanceError::lance("plan update"))?
                        .execute()
                        .await
                        .map_err(LanceError::lance("commit update"))
                },
                cancellation,
            )
            .await?;
            if result.rows_updated != *expected_count {
                return Err(LanceError::MutationOutcomeUnknown {
                    operation_hash: operation_hash.to_owned(),
                    old_version: observed_head_version,
                    new_version: Some(result.new_dataset.version_id()),
                    reason: format!(
                        "the engine updated {} rows after {} were approved",
                        result.rows_updated, expected_count
                    ),
                });
            }
            let committed = Arc::try_unwrap(result.new_dataset)
                .unwrap_or_else(|dataset| dataset.as_ref().clone());
            Ok(CommitExecution {
                dataset: committed,
                affected_rows: result.rows_updated,
                outcome: MutationOutcome::Committed,
                restored_version: None,
            })
        }
        MutationIntent::Restore { version, .. } => {
            let mut retained = checkout(dataset, *version, cancellation).await?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            cancellable(
                async {
                    retained
                        .restore_from(observed_head_version)
                        .await
                        .map_err(LanceError::lance("commit guarded restore"))
                },
                cancellation,
            )
            .await?;
            let affected_rows = retained.count_rows(None).await.map_err(|error| {
                LanceError::MutationOutcomeUnknown {
                    operation_hash: operation_hash.to_owned(),
                    old_version: observed_head_version,
                    new_version: Some(retained.version_id()),
                    reason: error.to_string(),
                }
            })?;
            Ok(CommitExecution {
                dataset: retained,
                affected_rows: affected_rows as u64,
                outcome: MutationOutcome::Restored,
                restored_version: Some(*version),
            })
        }
        MutationIntent::Merge {
            table,
            batches,
            options,
        } => {
            let (dataset, affected_rows, outcome) = merge::execute(
                dataset,
                table,
                batches,
                options,
                observed_head_version,
                merge_expected,
                cancellation,
            )
            .await?;
            Ok(CommitExecution {
                dataset,
                affected_rows,
                outcome,
                restored_version: None,
            })
        }
        MutationIntent::AddColumns { columns, .. } => {
            let rows = schema::row_count(dataset, cancellation).await?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let (dataset, outcome) = schema::execute_add(dataset, columns, cancellation).await?;
            Ok(CommitExecution {
                dataset,
                affected_rows: rows,
                outcome,
                restored_version: None,
            })
        }
        MutationIntent::DropColumns { columns, .. } => {
            let rows = schema::row_count(dataset, cancellation).await?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let (dataset, outcome) = schema::execute_drop(dataset, columns, cancellation).await?;
            Ok(CommitExecution {
                dataset,
                affected_rows: rows,
                outcome,
                restored_version: None,
            })
        }
        MutationIntent::AlterColumns { changes, .. } => {
            let rows = schema::row_count(dataset, cancellation).await?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            let (dataset, outcome) = schema::execute_alter(dataset, changes, cancellation).await?;
            Ok(CommitExecution {
                dataset,
                affected_rows: rows,
                outcome,
                restored_version: None,
            })
        }
    }
}
