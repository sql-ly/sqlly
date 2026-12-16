//! The run orchestrator: source -> normalize -> chunk -> embed -> validate ->
//! write Lance -> index -> evaluate.
//!
//! Idempotency and resume come from the destination itself. Each record's
//! wanted `lineage_key` is compared with the keys already stored for its
//! source id: matching records are skipped, new or changed records are
//! appended first and their stale rows deleted second. Each commit holds
//! whole records only, so an interrupted run leaves either nothing or a
//! complete new copy of a record (plus stale rows the next run removes),
//! never a half-written record or a duplicate that survives a rerun.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use chrono::Utc;
use sqlly_lance::{
    ApprovedCatalogAction, CancellationToken, CatalogIntent, LanceAdapter, MutationIntent,
};

use super::IngestionError;
use super::chunking::{Chunk, chunk_text, truncation_warnings};
use super::config::{DeletePolicy, PipelineConfig, TargetIsolation, resolve};
use super::embed::{
    EmbedStats, ResolvedEmbedder, check_budget, embed_texts, estimate_cost, lineage_for,
    resolve_embedder,
};
use super::lineage::{
    ChunkRow, DestinationState, ModelLineage, build_batch, chunk_columns, chunk_schema,
    lineage_key, quote_literal, scan_destination, sha256_hex, table_exists,
};
use super::run::{
    CheckpointStore, DestinationCommit, EvaluationOutcome, INGESTION_RUN_SCHEMA_VERSION,
    IndexOutcome, IngestionRun, MAX_RECORDED_WARNINGS, RecordWarning, RunCounts, RunStatus,
    SourceSummary, TargetSummary,
};
use super::source::{SourceEnvironment, SourceRecord, SourceSnapshot, read_source};

/// Run warning after the count of source records that vanished while the
/// delete policy keeps their chunks; the app matches it to show the
/// warning in its own language.
pub const ORPHANS_RETAINED_WARNING: &str =
    " source records are gone from the source; their chunks are retained (delete_policy = retain)";

/// Per-invocation permissions. Everything defaults to "no".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// Without it the run is a dry run that reports what it would change.
    pub allow_target_write: bool,
    /// Required in addition when the target isolation is `production`.
    pub allow_production_write: bool,
    pub approve_paid_calls: bool,
    pub approve_network: bool,
}

pub struct EvaluationContext<'a> {
    pub adapter: &'a LanceAdapter,
    pub table: &'a str,
    pub version: Option<u64>,
    pub embedder: Option<&'a ResolvedEmbedder>,
}

/// Runs after the write and index steps, typically against the isolated test
/// table, so a candidate is measured before anything touches production.
#[async_trait]
pub trait EvaluationHook: Send + Sync {
    async fn evaluate(&self, context: EvaluationContext<'_>) -> EvaluationOutcome;
}

enum Action {
    Unchanged,
    Cleanup,
    Embed { changed: bool },
}

struct PlannedRecord<'a> {
    record: &'a SourceRecord,
    key: String,
    action: Action,
    /// Stored rows under keys other than `key`.
    stale_rows: u64,
    /// Pre-chunked output populated on write runs so planning and execution do
    /// not chunk the same records twice.
    chunks: Vec<Chunk>,
}

pub struct IngestionPipeline {
    config: PipelineConfig,
    base_dir: PathBuf,
    source_env: SourceEnvironment,
    embedder: Option<ResolvedEmbedder>,
    evaluation: Option<Arc<dyn EvaluationHook>>,
}

impl IngestionPipeline {
    /// `base_dir` resolves relative paths in the config (normally the
    /// directory holding the config file).
    pub fn new(
        config: PipelineConfig,
        base_dir: impl Into<PathBuf>,
    ) -> Result<Self, IngestionError> {
        config.validate()?;
        Ok(Self {
            config,
            base_dir: base_dir.into(),
            source_env: SourceEnvironment::default(),
            embedder: None,
            evaluation: None,
        })
    }

    pub fn with_source_environment(mut self, env: SourceEnvironment) -> Self {
        self.source_env = env;
        self
    }

    /// Use this provider instead of building the configured one.
    pub fn with_embedder(mut self, embedder: ResolvedEmbedder) -> Self {
        self.embedder = Some(embedder);
        self
    }

    pub fn with_evaluation(mut self, hook: Arc<dyn EvaluationHook>) -> Self {
        self.evaluation = Some(hook);
        self
    }

    pub fn config(&self) -> &PipelineConfig {
        &self.config
    }

    pub fn target_path(&self) -> PathBuf {
        resolve(&self.base_dir, &self.config.target.path)
    }

    pub fn checkpoints(&self) -> CheckpointStore {
        CheckpointStore::new(self.config.state_dir(&self.base_dir))
    }

    fn model(&self) -> ModelLineage {
        self.embedder
            .as_ref()
            .map(|embedder| embedder.lineage.clone())
            .unwrap_or_else(|| lineage_for(&self.config.embedding))
    }

    /// Read the source and diff it against the destination without writing.
    pub async fn plan(&self, cancel: &CancellationToken) -> Result<IngestionRun, IngestionError> {
        self.run(RunOptions::default(), cancel).await
    }

    /// Returns `Err` only when the run could not start (bad config, missing
    /// approval, unreadable source). Failures after the first destination
    /// write come back as a saved run with `Failed` or `Cancelled` status.
    pub async fn run(
        &self,
        options: RunOptions,
        cancel: &CancellationToken,
    ) -> Result<IngestionRun, IngestionError> {
        let config = &self.config;
        let writing = options.allow_target_write;
        if writing
            && config.target.isolation == TargetIsolation::Production
            && !options.allow_production_write
        {
            return Err(IngestionError::ApprovalRequired(
                "the target is the production table; evaluate on the test dataset, then pass the production-write approval".into(),
            ));
        }
        let snapshot = read_source(config, &self.base_dir, &self.source_env, cancel).await?;
        let model = self.model();
        let chunking_hash = config.chunking_config_hash();
        let config_hash = config.config_hash();
        let fingerprint = snapshot.fingerprint();
        let run_key = sha256_hex(format!("{config_hash}\u{1f}{fingerprint}").as_bytes());
        let store = self.checkpoints();
        let resumable = if writing {
            let store_clone = store.clone();
            let key_clone = run_key.clone();
            tokio::task::spawn_blocking(move || store_clone.resumable(&key_clone))
                .await
                .map_err(|err| {
                    IngestionError::Checkpoint(format!("checkpoint worker failed: {err}"))
                })??
        } else {
            None
        };
        let mut run = self.new_run(
            &snapshot,
            &model,
            &config_hash,
            &chunking_hash,
            fingerprint,
            &run_key,
            resumable.as_ref(),
        );

        // Read the destination read-only first; nothing is created until the
        // plan has passed the approval and budget gates.
        let table = config.target.resolved_table();
        let target_path = self.target_path();
        let target_is_dir = tokio::fs::metadata(&target_path)
            .await
            .is_ok_and(|meta| meta.is_dir());
        let reader = if target_is_dir {
            Some(LanceAdapter::open_embedded(&target_path).await?)
        } else {
            None
        };
        let table_present = match &reader {
            Some(reader) => table_exists(reader, &table, cancel).await?,
            None => false,
        };
        let state = match &reader {
            Some(reader) if table_present => scan_destination(reader, &table, cancel).await?,
            _ => DestinationState::default(),
        };
        drop(reader);
        run.destination_version = state.version;

        let mut planned = plan_records(&snapshot, &state, &chunking_hash, &model);
        let orphans: Vec<(String, u64)> = {
            let wanted: std::collections::BTreeSet<&str> = snapshot
                .records
                .iter()
                .map(|r| r.source_id.as_str())
                .collect();
            state
                .by_source
                .iter()
                .filter(|(id, _)| !wanted.contains(id.as_str()))
                .map(|(id, keys)| (id.clone(), keys.values().sum()))
                .collect()
        };
        count_plan(&mut run.counts, &planned, orphans.len() as u64);

        // Token estimate and truncation warnings for everything to embed,
        // before any provider is built or called. On write runs, retain the
        // chunks on each planned record so execution does not chunk twice.
        let mut tokens = 0u64;
        for item in planned
            .iter_mut()
            .filter(|p| matches!(p.action, Action::Embed { .. }))
        {
            let chunks = chunk_text(&item.record.text, &config.chunking, &config.tokenizer);
            tokens += chunks.iter().map(|c| c.token_estimate as u64).sum::<u64>();
            for warning in truncation_warnings(&chunks, config.embedding.max_input_tokens) {
                if run.truncation_warnings.len() < MAX_RECORDED_WARNINGS {
                    run.truncation_warnings.push(RecordWarning {
                        source_id: item.record.source_id.clone(),
                        warning,
                    });
                }
            }
            if writing {
                item.chunks = chunks;
            }
        }
        let estimate = estimate_cost(&config.embedding, tokens);
        run.cost_estimate = Some(estimate.clone());
        let delete_orphans = config.delete_policy == DeletePolicy::Propagate && !orphans.is_empty();
        if delete_orphans && snapshot.truncated {
            return Err(IngestionError::InvalidConfig(
                "delete propagation needs a complete source snapshot, but max_records cut it short"
                    .into(),
            ));
        }
        if !orphans.is_empty() && !delete_orphans {
            run.warn(format!("{}{ORPHANS_RETAINED_WARNING}", orphans.len()));
        }

        if !writing {
            run.status = RunStatus::Planned;
            run.finished_at = Some(Utc::now());
            return Ok(run);
        }
        if tokens > 0 {
            check_budget(&config.embedding, &estimate, options.approve_paid_calls)?;
        }
        tokio::fs::create_dir_all(&target_path)
            .await
            .map_err(|error| IngestionError::Destination(error.to_string()))?;
        let adapter = LanceAdapter::open_writable_embedded(&target_path, true).await?;
        if !table_present {
            create_table(&adapter, &table, &model, cancel).await?;
        }
        let needs_index = self.missing_indexes(&adapter, &table, cancel).await?;
        if !run.counts.changes_planned(config.delete_policy) && !needs_index {
            run.status = RunStatus::NoOp;
            run.finished_at = Some(Utc::now());
            self.run_evaluation(&adapter, &table, &mut run, None).await;
            save_checkpoint(&store, &mut run).await?;
            return Ok(run);
        }

        run.status = RunStatus::Running;
        save_checkpoint(&store, &mut run).await?;
        let outcome = self
            .execute(
                &adapter,
                &table,
                &mut planned,
                &orphans,
                delete_orphans,
                &model,
                &chunking_hash,
                &mut run,
                &store,
                options,
                cancel,
            )
            .await;
        match outcome {
            Ok(embedder) => {
                self.run_indexes(&adapter, &table, &mut run, cancel).await;
                self.run_evaluation(&adapter, &table, &mut run, embedder.as_ref())
                    .await;
                run.status = if run.warnings.is_empty()
                    && run.indexes.iter().all(|index| index.status != "failed")
                {
                    RunStatus::Completed
                } else {
                    RunStatus::CompletedWithWarnings
                };
            }
            Err(IngestionError::Cancelled) => {
                run.status = RunStatus::Cancelled;
                run.error = Some("cancelled".into());
            }
            Err(error) => {
                run.status = RunStatus::Failed;
                run.error = Some(error.to_string());
            }
        }
        run.finished_at = Some(Utc::now());
        save_checkpoint(&store, &mut run).await?;
        Ok(run)
    }

    #[allow(clippy::too_many_arguments)]
    fn new_run(
        &self,
        snapshot: &SourceSnapshot,
        model: &ModelLineage,
        config_hash: &str,
        chunking_hash: &str,
        fingerprint: String,
        run_key: &str,
        resumable: Option<&IngestionRun>,
    ) -> IngestionRun {
        let now = Utc::now();
        let config = &self.config;
        IngestionRun {
            schema_version: INGESTION_RUN_SCHEMA_VERSION,
            run_id: resumable
                .map(|run| run.run_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            run_key: run_key.to_owned(),
            resumed_from_run: resumable.map(|run| run.run_id.clone()),
            pipeline_name: config.name.clone(),
            config_hash: config_hash.to_owned(),
            chunking_config_hash: chunking_hash.to_owned(),
            source: SourceSummary {
                kind: snapshot.kind.clone(),
                identity: snapshot.identity.clone(),
                snapshot_time: snapshot.snapshot_time,
                records: snapshot.records.len() as u64,
                fingerprint,
                truncated: snapshot.truncated,
                read_only: snapshot.read_only.clone(),
                columns: snapshot.columns.clone(),
            },
            mapping: config.mapping.clone(),
            model: model.clone(),
            target: TargetSummary {
                path: self.target_path(),
                table: config.target.resolved_table(),
                isolation: config.target.isolation,
            },
            delete_policy: config.delete_policy,
            status: RunStatus::Planned,
            counts: RunCounts {
                source_records: snapshot.records.len() as u64,
                rejected_records: snapshot.rejected_count,
                ..RunCounts::default()
            },
            cost_estimate: None,
            truncation_warnings: Vec::new(),
            rejected: snapshot.rejected.clone(),
            destination_commits: Vec::new(),
            destination_version: None,
            indexes: Vec::new(),
            evaluation: None,
            warnings: Vec::new(),
            error: None,
            started_at: now,
            updated_at: now,
            finished_at: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &self,
        adapter: &LanceAdapter,
        table: &str,
        planned: &mut [PlannedRecord<'_>],
        orphans: &[(String, u64)],
        delete_orphans: bool,
        model: &ModelLineage,
        chunking_hash: &str,
        run: &mut IngestionRun,
        store: &CheckpointStore,
        options: RunOptions,
        cancel: &CancellationToken,
    ) -> Result<Option<ResolvedEmbedder>, IngestionError> {
        let config = &self.config;
        let to_embed_indices: Vec<usize> = planned
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| matches!(p.action, Action::Embed { .. }).then_some(idx))
            .collect();
        let embedder = if to_embed_indices.is_empty() {
            None
        } else {
            Some(match &self.embedder {
                Some(embedder) => embedder.clone(),
                None => resolve_embedder(&config.embedding, options.approve_network).await?,
            })
        };
        // Build batches against the stored schema: storage may report field
        // nullability (e.g. the vector item) differently from the DDL spec.
        let schema = adapter.schema(table, None, cancel).await?.arrow_schema;
        let expected = chunk_schema(model)?;
        let names = |s: &sqlly_lance::SchemaRef| {
            s.fields()
                .iter()
                .map(|f| f.name().clone())
                .collect::<Vec<_>>()
        };
        if names(&schema) != names(&expected) {
            return Err(IngestionError::Destination(format!(
                "table {table} does not have the ingestion chunk schema; choose another table"
            )));
        }
        // A table that declares its embedding model must not receive vectors
        // from a different one: search would compare incompatible spaces.
        if let Ok(vector) = schema.field_with_name("vector") {
            let declared = vector.metadata();
            for (key, value) in model.vector_field_metadata() {
                if let Some(stored) = declared.get(&key)
                    && stored != &value
                {
                    return Err(IngestionError::Destination(format!(
                        "table {table} holds vectors with {key} = {stored}, but this pipeline writes {value}; choose another table"
                    )));
                }
            }
        }
        let stats = EmbedStats::default();
        for group_indices in to_embed_indices.chunks(config.commit_every_records) {
            if cancel.is_cancelled() {
                return Err(IngestionError::Cancelled);
            }
            let embedder = embedder.as_ref().expect("embedder resolved for embed work");
            let mut rows = Vec::new();
            for &idx in group_indices {
                let item = &mut planned[idx];
                let chunks = if item.chunks.is_empty() {
                    chunk_text(&item.record.text, &config.chunking, &config.tokenizer)
                } else {
                    std::mem::take(&mut item.chunks)
                };
                for chunk in chunks {
                    rows.push(ChunkRow {
                        record: item.record,
                        chunk,
                        vector: Vec::new(),
                        lineage_key: item.key.clone(),
                    });
                }
            }
            let texts = rows.iter().map(|row| row.chunk.text.clone()).collect();
            let result = embed_texts(embedder, &config.embedding, texts, &stats, cancel).await;
            run.counts.embedding_calls = stats.calls.load(Ordering::Relaxed);
            run.counts.embedding_retries = stats.retries.load(Ordering::Relaxed);
            run.counts.texts_embedded = stats.texts.load(Ordering::Relaxed);
            for (row, vector) in rows.iter_mut().zip(result?) {
                row.vector = vector;
            }
            let batch = build_batch(&schema, &rows, chunking_hash, model, &run.run_id)?;
            let receipt =
                commit(adapter, MutationIntent::append(table, vec![batch]), cancel).await?;
            record_commit(run, "append", &receipt);
            run.counts.chunks_written += rows.len() as u64;
            let stale: Vec<&PlannedRecord<'_>> = group_indices
                .iter()
                .map(|&idx| &planned[idx])
                .filter(|p| p.stale_rows > 0)
                .collect();
            delete_stale(adapter, table, &stale, run, cancel).await?;
            run.counts.records_processed += group_indices.len() as u64;
            save_checkpoint(store, run).await?;
        }
        let cleanup: Vec<&PlannedRecord<'_>> = planned
            .iter()
            .filter(|p| matches!(p.action, Action::Cleanup))
            .collect();
        for group in cleanup.chunks(config.commit_every_records) {
            delete_stale(adapter, table, group, run, cancel).await?;
            run.counts.records_processed += group.len() as u64;
            save_checkpoint(store, run).await?;
        }
        if delete_orphans {
            for group in orphans.chunks(config.commit_every_records) {
                let ids: Vec<String> = group.iter().map(|(id, _)| quote_literal(id)).collect();
                let expected: u64 = group.iter().map(|(_, rows)| rows).sum();
                let predicate = format!("source_id IN ({})", ids.join(", "));
                let receipt = commit(
                    adapter,
                    MutationIntent::delete(table, predicate, expected),
                    cancel,
                )
                .await?;
                record_commit(run, "delete_orphans", &receipt);
                run.counts.chunks_deleted += receipt.affected_rows;
                run.counts.orphaned_deleted += group.len() as u64;
                save_checkpoint(store, run).await?;
            }
        }
        Ok(embedder)
    }

    async fn missing_indexes(
        &self,
        adapter: &LanceAdapter,
        table: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, IngestionError> {
        if self.config.indexes.is_empty() {
            return Ok(false);
        }
        let existing = adapter.indexes(table, None, cancel).await?.indices;
        Ok(self.config.indexes.iter().any(|step| {
            !existing.iter().any(|index| {
                index.columns == [step.column.clone()]
                    && step.name.as_ref().is_none_or(|name| &index.name == name)
            })
        }))
    }

    /// (Re)build configured indexes after data changed. Index failures are
    /// recorded, not fatal: the data commit already succeeded.
    async fn run_indexes(
        &self,
        adapter: &LanceAdapter,
        table: &str,
        run: &mut IngestionRun,
        cancel: &CancellationToken,
    ) {
        for step in &self.config.indexes {
            let intent = CatalogIntent::CreateIndex {
                table: table.to_owned(),
                column: step.column.clone(),
                name: step.name.clone(),
                spec: step.spec.clone(),
            };
            let outcome = match adapter.preview_catalog_action(intent, cancel).await {
                Ok(preview) => adapter
                    .commit_catalog_action(
                        ApprovedCatalogAction {
                            preview_id: preview.preview_id,
                            operation_hash: preview.operation_hash,
                        },
                        cancel,
                    )
                    .await
                    .map(|receipt| receipt.new_version),
                Err(error) => Err(error),
            };
            run.indexes.push(match outcome {
                Ok(version) => {
                    if version.is_some() {
                        run.destination_version = version;
                    }
                    IndexOutcome {
                        column: step.column.clone(),
                        name: step.name.clone(),
                        status: "built".into(),
                        detail: None,
                        new_version: version,
                    }
                }
                Err(error) => IndexOutcome {
                    column: step.column.clone(),
                    name: step.name.clone(),
                    status: "failed".into(),
                    detail: Some(error.to_string()),
                    new_version: None,
                },
            });
        }
    }

    async fn run_evaluation(
        &self,
        adapter: &LanceAdapter,
        table: &str,
        run: &mut IngestionRun,
        embedder: Option<&ResolvedEmbedder>,
    ) {
        let Some(hook) = &self.evaluation else {
            return;
        };
        let outcome = hook
            .evaluate(EvaluationContext {
                adapter,
                table,
                version: run.destination_version,
                embedder: embedder.or(self.embedder.as_ref()),
            })
            .await;
        if !outcome.passed {
            run.warn(format!("evaluation did not pass: {}", outcome.summary));
        }
        run.evaluation = Some(outcome);
    }
}

fn plan_records<'a>(
    snapshot: &'a SourceSnapshot,
    state: &DestinationState,
    chunking_hash: &str,
    model: &ModelLineage,
) -> Vec<PlannedRecord<'a>> {
    snapshot
        .records
        .iter()
        .map(|record| {
            let key = lineage_key(
                &record.source_id,
                &record.content_hash,
                chunking_hash,
                model,
            );
            let stored = state.by_source.get(&record.source_id);
            let stale_rows: u64 = stored
                .map(|keys| {
                    keys.iter()
                        .filter(|(k, _)| **k != key)
                        .map(|(_, n)| n)
                        .sum()
                })
                .unwrap_or(0);
            let has_current = stored.is_some_and(|keys| keys.contains_key(&key));
            let action = match (has_current, stale_rows) {
                (true, 0) => Action::Unchanged,
                (true, _) => Action::Cleanup,
                (false, _) => Action::Embed {
                    changed: stored.is_some(),
                },
            };
            PlannedRecord {
                record,
                key,
                action,
                stale_rows,
                chunks: Vec::new(),
            }
        })
        .collect()
}

async fn save_checkpoint(
    store: &CheckpointStore,
    run: &mut IngestionRun,
) -> Result<(), IngestionError> {
    let store = store.clone();
    let mut snapshot = run.clone();
    let updated_at = tokio::task::spawn_blocking(move || {
        store.save(&mut snapshot)?;
        Ok::<_, IngestionError>(snapshot.updated_at)
    })
    .await
    .map_err(|err| IngestionError::Checkpoint(format!("checkpoint worker failed: {err}")))??;
    run.updated_at = updated_at;
    Ok(())
}

fn count_plan(counts: &mut RunCounts, planned: &[PlannedRecord<'_>], orphans: u64) {
    for item in planned {
        match item.action {
            Action::Unchanged => counts.unchanged += 1,
            Action::Cleanup => counts.cleanup_only += 1,
            Action::Embed { changed: true } => counts.changed_records += 1,
            Action::Embed { changed: false } => counts.new_records += 1,
        }
    }
    counts.orphaned_records = orphans;
}

async fn delete_stale(
    adapter: &LanceAdapter,
    table: &str,
    items: &[&PlannedRecord<'_>],
    run: &mut IngestionRun,
    cancel: &CancellationToken,
) -> Result<(), IngestionError> {
    let expected: u64 = items.iter().map(|item| item.stale_rows).sum();
    if expected == 0 {
        return Ok(());
    }
    let ids: Vec<String> = items
        .iter()
        .map(|item| quote_literal(&item.record.source_id))
        .collect();
    let keys: Vec<String> = items.iter().map(|item| quote_literal(&item.key)).collect();
    let predicate = format!(
        "source_id IN ({}) AND lineage_key NOT IN ({})",
        ids.join(", "),
        keys.join(", ")
    );
    let receipt = commit(
        adapter,
        MutationIntent::delete(table, predicate, expected),
        cancel,
    )
    .await?;
    record_commit(run, "delete_stale", &receipt);
    run.counts.chunks_deleted += receipt.affected_rows;
    Ok(())
}

async fn commit(
    adapter: &LanceAdapter,
    intent: MutationIntent,
    cancel: &CancellationToken,
) -> Result<sqlly_lance::CommitReceipt, IngestionError> {
    let preview = adapter.preview_mutation(intent.clone(), cancel).await?;
    let approval = adapter.approve_mutation(&preview)?;
    Ok(adapter.commit_mutation(approval, intent, cancel).await?)
}

fn record_commit(run: &mut IngestionRun, operation: &str, receipt: &sqlly_lance::CommitReceipt) {
    run.destination_version = Some(receipt.new_version);
    run.destination_commits.push(DestinationCommit {
        operation: operation.to_owned(),
        old_version: receipt.old_version,
        new_version: receipt.new_version,
        rows: receipt.affected_rows,
        committed_at: receipt.committed_at,
    });
}

async fn create_table(
    adapter: &LanceAdapter,
    table: &str,
    model: &ModelLineage,
    cancel: &CancellationToken,
) -> Result<(), IngestionError> {
    let preview = adapter
        .preview_catalog_action(
            CatalogIntent::CreateTable {
                table: table.to_owned(),
                columns: chunk_columns(model),
                table_metadata: Default::default(),
            },
            cancel,
        )
        .await?;
    adapter
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
            cancel,
        )
        .await?;
    Ok(())
}

/// Read every chunk row's lineage for a source id (tests and the lab UI).
pub fn lineage_summary(state: &DestinationState) -> BTreeMap<String, u64> {
    state
        .by_source
        .iter()
        .map(|(id, keys)| (id.clone(), keys.values().sum()))
        .collect()
}
