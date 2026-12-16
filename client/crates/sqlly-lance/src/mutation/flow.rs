//! Preview, approval and commit entry points on [`LanceAdapter`].

use super::*;

impl LanceAdapter {
    pub async fn preview_mutation(
        &self,
        intent: MutationIntent,
        cancellation: &CancellationToken,
    ) -> Result<MutationPreview> {
        self.preview_mutation_with_options(intent, MutationPreviewOptions::default(), cancellation)
            .await
    }

    pub async fn preview_mutation_with_options(
        &self,
        intent: MutationIntent,
        options: MutationPreviewOptions,
        cancellation: &CancellationToken,
    ) -> Result<MutationPreview> {
        let state = self.mutation_state("preview mutation")?;
        if let Some(kind) = intent.required_capability() {
            self.capabilities().require(kind, "preview mutation")?;
        }
        validate_options(options)?;
        validate_intent_shape(&intent)?;
        let (dataset, target) = self
            .fresh_mutation_dataset(intent.table(), cancellation)
            .await?;
        let observed_head_version = dataset.version_id();
        let indexed = self.indexed_columns(&intent, cancellation).await?;
        let preview_data = build_preview(
            &dataset,
            &intent,
            &indexed,
            options.sample_limit,
            cancellation,
        )
        .await?;
        let operation_hash = hash::operation_hash(&target, observed_head_version, &intent);
        let expires_at = expiry_time(options.approval_expiry)?;
        let preview_id = next_id();
        let preview = MutationPreview {
            preview_id,
            intent,
            operation_hash,
            target,
            observed_head_version,
            affected_rows: preview_data.affected_rows,
            samples: preview_data.samples,
            expires_at,
            warnings: preview_data.warnings,
            merge_counts: preview_data.merge_counts,
        };
        let mut registry = lock_registry(&state.registry);
        prune_expired(&mut registry, Utc::now());
        if registry.previews.len() >= MAX_PENDING_PREVIEWS {
            return Err(LanceError::invalid_input(
                "previews",
                format!("no more than {MAX_PENDING_PREVIEWS} previews may be pending"),
            ));
        }
        let merge_expected = preview
            .merge_counts
            .as_ref()
            .map(|counts| (counts.expected_updates, counts.expected_inserts));
        registry.previews.insert(
            preview_id,
            PreviewRecord {
                operation_hash: preview.operation_hash.clone(),
                target: preview.target.clone(),
                observed_head_version,
                expires_at,
                approval_id: None,
                merge_expected,
            },
        );
        Ok(preview)
    }

    pub fn approve_mutation(&self, preview: &MutationPreview) -> Result<ApprovedMutation> {
        let state = self.mutation_state("approve mutation")?;
        let computed = hash::operation_hash(
            &preview.target,
            preview.observed_head_version,
            &preview.intent,
        );
        if computed != preview.operation_hash {
            return Err(LanceError::InvalidApproval {
                reason: "the preview operation hash does not match its contents".to_owned(),
            });
        }
        let now = Utc::now();
        let mut registry = lock_registry(&state.registry);
        let record = registry
            .previews
            .get_mut(&preview.preview_id)
            .ok_or_else(|| LanceError::InvalidApproval {
                reason: "the preview is unknown, expired, or already consumed".to_owned(),
            })?;
        if record.operation_hash != computed
            || record.target != preview.target
            || record.observed_head_version != preview.observed_head_version
        {
            return Err(LanceError::InvalidApproval {
                reason: "the preview target, head, or operation changed".to_owned(),
            });
        }
        if record.approval_id.is_some() {
            return Err(LanceError::InvalidApproval {
                reason: "an approval was already issued for this preview".to_owned(),
            });
        }
        if record.expires_at.is_some_and(|expiry| expiry <= now) {
            return Err(LanceError::ApprovalExpired {
                expires_at: record.expires_at.expect("checked expiry"),
            });
        }
        let approval_id = next_id();
        record.approval_id = Some(approval_id);
        Ok(ApprovedMutation {
            approval_id,
            preview_id: preview.preview_id,
            operation_hash: computed,
            target: preview.target.clone(),
            observed_head_version: preview.observed_head_version,
            expires_at: preview.expires_at,
        })
    }

    /// Commits an approved mutation. The committed receipt, or an outcome the
    /// engine could not confirm, is appended to the write audit trail when one
    /// is attached (see [`LanceAdapter::set_write_audit`]).
    pub async fn commit_mutation(
        &self,
        approval: ApprovedMutation,
        operation: MutationIntent,
        cancellation: &CancellationToken,
    ) -> Result<CommitReceipt> {
        let table = operation.table().to_owned();
        let kind = operation.kind();
        let result = self
            .commit_mutation_unaudited(approval, operation, cancellation)
            .await;
        match &result {
            Ok(receipt) => self.audit_commit(receipt).await,
            Err(LanceError::MutationOutcomeUnknown {
                operation_hash,
                old_version,
                new_version,
                ..
            }) => {
                self.audit_unknown_mutation(
                    &table,
                    kind,
                    operation_hash,
                    *old_version,
                    *new_version,
                )
                .await
            }
            Err(_) => {}
        }
        result
    }

    async fn commit_mutation_unaudited(
        &self,
        approval: ApprovedMutation,
        operation: MutationIntent,
        cancellation: &CancellationToken,
    ) -> Result<CommitReceipt> {
        let state = self.mutation_state("commit mutation")?;
        if let Some(kind) = operation.required_capability() {
            self.capabilities().require(kind, "commit mutation")?;
        }
        validate_intent_shape(&operation)?;
        let target = MutationTarget {
            backend: self.backend(),
            path: self.info().path.clone(),
            table: operation.table().to_owned(),
        };
        if target != approval.target {
            return Err(LanceError::InvalidApproval {
                reason: "the operation, target, or observed head does not match the approval"
                    .to_owned(),
            });
        }
        let operation_hash =
            hash::operation_hash(&approval.target, approval.observed_head_version, &operation);
        if operation_hash != approval.operation_hash {
            return Err(LanceError::InvalidApproval {
                reason: "the operation, target, or observed head does not match the approval"
                    .to_owned(),
            });
        }

        let _commit_guard = state.commit_lock.lock().await;
        let preview_record = consume_approval(&state, &approval)?;
        let (dataset, current_target) = self
            .fresh_mutation_dataset(operation.table(), cancellation)
            .await?;
        if current_target != target {
            return Err(LanceError::InvalidApproval {
                reason: "the resolved mutation target changed".to_owned(),
            });
        }
        ensure_head(&dataset, approval.observed_head_version, cancellation).await?;
        let execution = execute_mutation(
            &dataset,
            &operation,
            approval.observed_head_version,
            &operation_hash,
            preview_record.merge_expected,
            cancellation,
        )
        .await?;
        let new_version = execution.dataset.version_id();
        let latest = execution
            .dataset
            .latest_version_id()
            .await
            .map_err(|error| LanceError::MutationOutcomeUnknown {
                operation_hash: operation_hash.clone(),
                old_version: approval.observed_head_version,
                new_version: Some(new_version),
                reason: error.to_string(),
            })?;
        if new_version <= approval.observed_head_version || latest != new_version {
            return Err(LanceError::MutationOutcomeUnknown {
                operation_hash,
                old_version: approval.observed_head_version,
                new_version: Some(new_version),
                reason: format!(
                    "the committed handle reports version {new_version} while storage reports {latest}"
                ),
            });
        }

        if let Inner::Raw { dataset, .. } = &self.inner {
            replace_dataset(dataset, execution.dataset);
        }
        Ok(CommitReceipt {
            operation: operation.kind(),
            operation_hash,
            target,
            old_version: approval.observed_head_version,
            new_version,
            affected_rows: execution.affected_rows,
            outcome: execution.outcome,
            restored_version: execution.restored_version,
            committed_at: Utc::now(),
        })
    }

    fn mutation_state(&self, operation: &'static str) -> Result<Arc<MutationState>> {
        self.mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied { operation })
    }

    async fn fresh_mutation_dataset(
        &self,
        table: &str,
        cancellation: &CancellationToken,
    ) -> Result<(Dataset, MutationTarget)> {
        let dataset = self.head_dataset(table, cancellation).await?;
        Ok((
            dataset,
            MutationTarget {
                backend: self.backend(),
                path: self.info().path.clone(),
                table: table.to_owned(),
            },
        ))
    }

    /// Opens a fresh raw handle on the latest main-branch version of `table`.
    ///
    /// Reuses the live handle's `Dataset` (which carries the connection's
    /// object store options and credentials) before falling back to a bare
    /// `Dataset::open(&uri)`.
    pub(crate) async fn head_dataset(
        &self,
        table: &str,
        cancellation: &CancellationToken,
    ) -> Result<Dataset> {
        let resolved = self.resolve_table(table, None, cancellation).await?;
        let mut dataset = match resolved {
            ResolvedTable::Raw { dataset, .. } => dataset.as_ref().clone(),
            ResolvedTable::Embedded { table: handle, .. } => {
                cancellable(
                    async {
                        match handle.dataset() {
                            Some(native) => match native.get().await {
                                Ok(dataset) => Ok(dataset.as_ref().clone()),
                                Err(error) => {
                                    let uri =
                                        handle.uri().await.unwrap_or_else(|_| table.to_owned());
                                    Err(self.open_table_error(&uri, &error))
                                }
                            },
                            None => {
                                let uri = handle
                                    .uri()
                                    .await
                                    .map_err(LanceError::lancedb("resolve mutation table URI"))?;
                                Dataset::open(&uri)
                                    .await
                                    .map_err(|error| self.open_table_error(&uri, &error))
                            }
                        }
                    },
                    cancellation,
                )
                .await?
            }
        };
        let latest = cancellable(
            async {
                dataset
                    .latest_version_id()
                    .await
                    .map_err(LanceError::lance("resolve mutation head"))
            },
            cancellation,
        )
        .await?;
        if dataset.version_id() != latest {
            dataset = cancellable(
                async {
                    dataset
                        .checkout_version(latest)
                        .await
                        .map_err(LanceError::lance("checkout mutation head"))
                },
                cancellation,
            )
            .await?;
        }
        Ok(dataset)
    }
}

pub(super) struct PreviewData {
    pub(super) affected_rows: u64,
    pub(super) samples: MutationSamples,
    pub(super) warnings: Vec<MutationWarning>,
    pub(super) merge_counts: Option<MergePreviewCounts>,
}

impl LanceAdapter {
    /// `(index name, columns)` pairs, loaded only for schema changes that can invalidate them.
    async fn indexed_columns(
        &self,
        intent: &MutationIntent,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, Vec<String>)>> {
        if !matches!(
            intent,
            MutationIntent::DropColumns { .. } | MutationIntent::AlterColumns { .. }
        ) {
            return Ok(Vec::new());
        }
        let indexes = self.indexes(intent.table(), None, cancellation).await?;
        Ok(indexes
            .indices
            .into_iter()
            .map(|index| (index.name, index.columns))
            .collect())
    }
}

pub(super) async fn build_preview(
    dataset: &Dataset,
    intent: &MutationIntent,
    indexed: &[(String, Vec<String>)],
    sample_limit: usize,
    cancellation: &CancellationToken,
) -> Result<PreviewData> {
    match intent {
        MutationIntent::Append { batches, .. } => {
            let schema = ArrowSchema::from(dataset.schema());
            validate_append(&schema, batches)?;
            let affected_rows = append_row_count(batches)?;
            let after = bounded_batches(batches, sample_limit);
            Ok(PreviewData {
                affected_rows,
                samples: MutationSamples {
                    before: Vec::new(),
                    truncated: affected_rows > sample_limit as u64,
                    after,
                },
                warnings: Vec::new(),
                merge_counts: None,
            })
        }
        MutationIntent::Delete {
            predicate,
            expected_count,
            ..
        } => {
            let count = matching_count(dataset, predicate, cancellation).await?;
            ensure_expected_count(*expected_count, count)?;
            let before = read_sample(dataset, Some(predicate), sample_limit, cancellation).await?;
            Ok(PreviewData {
                affected_rows: count,
                samples: MutationSamples {
                    before,
                    after: Vec::new(),
                    truncated: count > sample_limit as u64,
                },
                warnings: Vec::new(),
                merge_counts: None,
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
            let before = read_sample(dataset, Some(predicate), sample_limit, cancellation).await?;
            let after = update_samples(before.clone(), assignments, cancellation).await?;
            Ok(PreviewData {
                affected_rows: count,
                samples: MutationSamples {
                    before,
                    after,
                    truncated: count > sample_limit as u64,
                },
                warnings: Vec::new(),
                merge_counts: None,
            })
        }
        MutationIntent::Restore { version, .. } => {
            let retained = checkout(dataset, *version, cancellation).await?;
            let before_count = cancellable(
                async {
                    dataset
                        .count_rows(None)
                        .await
                        .map_err(LanceError::lance("count current rows for restore preview"))
                },
                cancellation,
            )
            .await?;
            let after_count = cancellable(
                async {
                    retained
                        .count_rows(None)
                        .await
                        .map_err(LanceError::lance("count retained rows for restore preview"))
                },
                cancellation,
            )
            .await?;
            let before = read_sample(dataset, None, sample_limit, cancellation).await?;
            let after = read_sample(&retained, None, sample_limit, cancellation).await?;
            Ok(PreviewData {
                affected_rows: after_count as u64,
                samples: MutationSamples {
                    before,
                    after,
                    truncated: before_count > sample_limit || after_count > sample_limit,
                },
                warnings: Vec::new(),
                merge_counts: None,
            })
        }
        MutationIntent::Merge {
            table,
            batches,
            options,
        } => merge::preview(dataset, table, batches, options, sample_limit, cancellation).await,
        MutationIntent::AddColumns { columns, .. } => {
            schema::preview_add(dataset, columns, sample_limit, cancellation).await
        }
        MutationIntent::DropColumns { columns, .. } => {
            schema::preview_drop(dataset, columns, indexed, sample_limit, cancellation).await
        }
        MutationIntent::AlterColumns { table, changes } => {
            schema::preview_alter(dataset, table, changes, indexed, sample_limit, cancellation)
                .await
        }
    }
}
