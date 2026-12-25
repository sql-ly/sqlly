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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlly_lance::{
    ApprovedCatalogAction, CancellationToken, CatalogIntent, LanceAdapter, MutationIntent,
};

use super::IngestionError;
use super::checkpoint::{DEFAULT_BATCH_FLUSH_ROWS, IngestionCheckpoint, SourceCheckpoint};
use super::chunking::{Chunk, chunk_text, truncation_warnings};
use super::config::{DeletePolicy, PipelineConfig, SourceConfig, TargetIsolation, resolve};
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
use super::source::{
    SourceEnvironment, SourceFileMeta, SourceRecord, SourceSnapshot, SourceStreamEvent,
    read_source, stream_source,
};

/// Run warning after the count of source records that vanished while the
/// delete policy keeps their chunks; the app matches it to show the
/// warning in its own language.
pub const ORPHANS_RETAINED_WARNING: &str =
    " source records are gone from the source; their chunks are retained (delete_policy = retain)";

/// Per-invocation permissions and streaming/checkpoint options. Everything
/// defaults to "no" / dry-run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOptions {
    /// Without it the run is a dry run that reports what it would change.
    #[serde(default)]
    pub allow_target_write: bool,
    /// Required in addition when the target isolation is `production`.
    #[serde(default)]
    pub allow_production_write: bool,
    #[serde(default)]
    pub approve_paid_calls: bool,
    #[serde(default)]
    pub approve_network: bool,
    /// Optional explicit path for the atomic JSON streaming/incremental
    /// checkpoint file. Defaults to `<state_dir>/checkpoint.json` when
    /// `resume` or `incremental` is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_path: Option<PathBuf>,
    /// Resume from the checkpoint file if present, skipping already-committed
    /// sources and records without duplicating rows.
    #[serde(default)]
    pub resume: bool,
    /// Incremental sync mode (for `sqlly-cli ingest --watch`): compare source
    /// file metadata/hashes against the checkpoint and only process newly
    /// added or modified files.
    #[serde(default)]
    pub incremental: bool,
    /// Maximum number of source records buffered in memory before chunking,
    /// embedding, and flushing to Lance + checkpoint. Defaults to
    /// `DEFAULT_BATCH_FLUSH_ROWS` (or `commit_every_records` when smaller).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_flush_rows: Option<usize>,
}

impl RunOptions {
    pub fn with_checkpoint(mut self, path: impl Into<PathBuf>) -> Self {
        self.checkpoint_path = Some(path.into());
        self
    }

    pub fn with_resume(mut self, resume: bool) -> Self {
        self.resume = resume;
        self
    }

    pub fn with_incremental(mut self, incremental: bool) -> Self {
        self.incremental = incremental;
        self
    }

    pub fn with_batch_flush_rows(mut self, rows: usize) -> Self {
        self.batch_flush_rows = Some(rows.max(1));
        self
    }

    pub fn effective_batch_flush_rows(&self, commit_every_records: usize) -> usize {
        let fallback = if commit_every_records > 0 {
            commit_every_records
        } else {
            DEFAULT_BATCH_FLUSH_ROWS
        };
        self.batch_flush_rows.filter(|&n| n > 0).unwrap_or(fallback)
    }

    fn uses_streaming(&self, config: &PipelineConfig) -> bool {
        self.checkpoint_path.is_some()
            || self.resume
            || self.incremental
            || self.batch_flush_rows.is_some()
            || matches!(config.source, SourceConfig::Parquet { .. })
    }
}

/// Result of an incremental sync pass (`sqlly-cli ingest --watch`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncrementalSyncSummary {
    pub run: IngestionRun,
    pub skipped_unchanged: u64,
    pub processed: u64,
    pub checkpoint_path: PathBuf,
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

    pub fn default_checkpoint_path(&self) -> PathBuf {
        self.config
            .state_dir(&self.base_dir)
            .join("checkpoint.json")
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

    /// Runs an incremental sync pass against the checkpoint, skipping unchanged
    /// source files/objects and returning a clean summary of skipped vs
    /// processed sources.
    pub async fn sync_incremental(
        &self,
        mut options: RunOptions,
        cancel: &CancellationToken,
    ) -> Result<IncrementalSyncSummary, IngestionError> {
        options.incremental = true;
        options.resume = true;
        let checkpoint_path = options
            .checkpoint_path
            .clone()
            .unwrap_or_else(|| self.default_checkpoint_path());
        options.checkpoint_path = Some(checkpoint_path.clone());
        let run = self.run_streaming(options, cancel).await?;
        Ok(IncrementalSyncSummary {
            skipped_unchanged: run.counts.skipped_unchanged,
            processed: run.counts.sources_processed,
            checkpoint_path,
            run,
        })
    }

    /// Returns `Err` only when the run could not start (bad config, missing
    /// approval, unreadable source). Failures after the first destination
    /// write come back as a saved run with `Failed` or `Cancelled` status.
    pub async fn run(
        &self,
        options: RunOptions,
        cancel: &CancellationToken,
    ) -> Result<IngestionRun, IngestionError> {
        if options.uses_streaming(&self.config) {
            return self.run_streaming(options, cancel).await;
        }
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

    /// Bounded-memory streaming ingestion with atomic per-batch checkpointing,
    /// clean resume, and incremental sync support.
    pub async fn run_streaming(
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

        let batch_flush_rows = options.effective_batch_flush_rows(config.commit_every_records);
        let model = self.model();
        let chunking_hash = config.chunking_config_hash();
        let config_hash = config.config_hash();
        let ckpt_path = options
            .checkpoint_path
            .clone()
            .unwrap_or_else(|| self.default_checkpoint_path());

        let prior_checkpoint = if options.resume || options.incremental {
            let path = ckpt_path.clone();
            let loaded = tokio::task::spawn_blocking(move || IngestionCheckpoint::load(&path))
                .await
                .map_err(|err| {
                    IngestionError::Checkpoint(format!("checkpoint load worker failed: {err}"))
                })??;
            loaded.filter(|ckpt| ckpt.config_hash == config_hash)
        } else {
            None
        };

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
        let mut state = match &reader {
            Some(reader) if table_present => scan_destination(reader, &table, cancel).await?,
            _ => DestinationState::default(),
        };
        drop(reader);

        let skip_unchanged = options.incremental || options.resume;
        let mut stream = stream_source(
            config,
            &self.base_dir,
            &self.source_env,
            batch_flush_rows,
            prior_checkpoint.clone(),
            skip_unchanged,
            options.approve_network,
            cancel,
        )
        .await?;

        let now = Utc::now();
        let run_id = prior_checkpoint
            .as_ref()
            .filter(|_| options.resume && !options.incremental)
            .map(|ckpt| ckpt.run_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let resumed_from_run = prior_checkpoint.as_ref().map(|ckpt| ckpt.run_id.clone());
        let run_key = sha256_hex(format!("{config_hash}\u{1f}{}", stream.identity).as_bytes());

        let mut checkpoint = match prior_checkpoint {
            Some(mut existing) => {
                existing.run_id = run_id.clone();
                existing
            }
            None => IngestionCheckpoint::new(run_id.clone(), config_hash.clone(), ""),
        };

        let mut run = IngestionRun {
            schema_version: INGESTION_RUN_SCHEMA_VERSION,
            run_id,
            run_key,
            resumed_from_run,
            pipeline_name: config.name.clone(),
            config_hash: config_hash.clone(),
            chunking_config_hash: chunking_hash.clone(),
            source: SourceSummary {
                kind: stream.kind,
                identity: stream.identity,
                snapshot_time: stream.snapshot_time,
                records: 0,
                fingerprint: String::new(),
                truncated: false,
                read_only: stream.read_only,
                columns: Vec::new(),
            },
            mapping: config.mapping.clone(),
            model: model.clone(),
            target: TargetSummary {
                path: target_path.clone(),
                table: table.clone(),
                isolation: config.target.isolation,
            },
            delete_policy: config.delete_policy,
            status: if writing {
                RunStatus::Running
            } else {
                RunStatus::Planned
            },
            counts: RunCounts::default(),
            cost_estimate: None,
            truncation_warnings: Vec::new(),
            rejected: Vec::new(),
            destination_commits: Vec::new(),
            destination_version: state.version,
            indexes: Vec::new(),
            evaluation: None,
            warnings: Vec::new(),
            error: None,
            started_at: now,
            updated_at: now,
            finished_at: None,
        };

        let store = self.checkpoints();
        let mut adapter: Option<LanceAdapter> = None;
        let mut arrow_schema: Option<sqlly_lance::SchemaRef> = None;
        let mut embedder: Option<ResolvedEmbedder> = None;
        let stats = EmbedStats::default();
        let mut total_tokens = 0u64;
        let mut pending_records: Vec<SourceRecord> = Vec::with_capacity(batch_flush_rows);
        let mut pending_sources: BTreeMap<String, PendingSourceProgress> = BTreeMap::new();
        let mut has_written = false;

        if writing {
            save_checkpoint(&store, &mut run).await?;
        }

        let stream_result: Result<(), IngestionError> = async {
            while let Some(event) = stream.rx.recv().await {
                if cancel.is_cancelled() {
                    return Err(IngestionError::Cancelled);
                }
                match event? {
                    SourceStreamEvent::Columns(cols) => {
                        run.source.columns = cols;
                    }
                    SourceStreamEvent::SkippedUnchanged {
                        source_key: _,
                        previous_rows,
                    } => {
                        run.counts.skipped_unchanged += 1;
                        run.counts.unchanged += previous_rows;
                    }
                    SourceStreamEvent::Batch(batch) => {
                        run.source.records += batch.records.len() as u64;
                        run.counts.source_records += batch.records.len() as u64;
                        run.counts.rejected_records += batch.rejected_count;
                        for rej in batch.rejected {
                            if run.rejected.len() < MAX_RECORDED_WARNINGS {
                                run.rejected.push(rej);
                            }
                        }
                        if batch.truncated {
                            run.source.truncated = true;
                        }
                        pending_sources.insert(
                            batch.source_key.clone(),
                            PendingSourceProgress {
                                meta: batch.source_meta,
                                row_offset: batch.row_offset,
                                is_final: batch.is_final_for_source,
                            },
                        );
                        pending_records.extend(batch.records);

                        while pending_records.len() >= batch_flush_rows {
                            let drain_len = batch_flush_rows.min(pending_records.len());
                            let chunk_records: Vec<SourceRecord> =
                                pending_records.drain(..drain_len).collect();
                            let flush_sources = if pending_records.is_empty() {
                                std::mem::take(&mut pending_sources)
                            } else {
                                BTreeMap::new()
                            };
                            self.flush_streaming_batch(
                                chunk_records,
                                flush_sources,
                                writing,
                                &options,
                                &table,
                                &target_path,
                                table_present,
                                &model,
                                &chunking_hash,
                                &mut state,
                                &mut adapter,
                                &mut arrow_schema,
                                &mut embedder,
                                &stats,
                                &mut total_tokens,
                                &mut has_written,
                                &mut run,
                                &mut checkpoint,
                                &ckpt_path,
                                &store,
                                cancel,
                            )
                            .await?;
                        }
                    }
                }
            }

            if !pending_records.is_empty() || !pending_sources.is_empty() {
                let remaining = std::mem::take(&mut pending_records);
                let remaining_sources = std::mem::take(&mut pending_sources);
                self.flush_streaming_batch(
                    remaining,
                    remaining_sources,
                    writing,
                    &options,
                    &table,
                    &target_path,
                    table_present,
                    &model,
                    &chunking_hash,
                    &mut state,
                    &mut adapter,
                    &mut arrow_schema,
                    &mut embedder,
                    &stats,
                    &mut total_tokens,
                    &mut has_written,
                    &mut run,
                    &mut checkpoint,
                    &ckpt_path,
                    &store,
                    cancel,
                )
                .await?;
            }
            Ok(())
        }
        .await;

        run.cost_estimate = Some(estimate_cost(&config.embedding, total_tokens));

        if !writing {
            stream_result?;
            run.status = RunStatus::Planned;
            run.finished_at = Some(Utc::now());
            return Ok(run);
        }

        match stream_result {
            Ok(()) => {
                if adapter.is_none() {
                    tokio::fs::create_dir_all(&target_path)
                        .await
                        .map_err(|error| IngestionError::Destination(error.to_string()))?;
                    let opened = LanceAdapter::open_writable_embedded(&target_path, true).await?;
                    if !table_present {
                        create_table(&opened, &table, &model, cancel).await?;
                    }
                    adapter = Some(opened);
                }
                let adapter_ref = adapter.as_ref().expect("adapter opened for write run");
                let needs_index = self.missing_indexes(adapter_ref, &table, cancel).await?;
                if !has_written && !needs_index {
                    run.status = RunStatus::NoOp;
                    self.run_evaluation(adapter_ref, &table, &mut run, embedder.as_ref())
                        .await;
                } else {
                    self.run_indexes(adapter_ref, &table, &mut run, cancel)
                        .await;
                    self.run_evaluation(adapter_ref, &table, &mut run, embedder.as_ref())
                        .await;
                    run.status = if run.warnings.is_empty()
                        && run.indexes.iter().all(|index| index.status != "failed")
                    {
                        RunStatus::Completed
                    } else {
                        RunStatus::CompletedWithWarnings
                    };
                }
                save_ingestion_checkpoint(&ckpt_path, &mut checkpoint).await?;
            }
            Err(error)
                if !has_written
                    && matches!(
                        error,
                        IngestionError::ApprovalRequired(_)
                            | IngestionError::BudgetExceeded(_)
                            | IngestionError::InvalidConfig(_)
                            | IngestionError::SecretColumnNotApproved(_)
                            | IngestionError::Unavailable(_)
                    ) =>
            {
                return Err(error);
            }
            Err(IngestionError::Cancelled) => {
                let _ = save_ingestion_checkpoint(&ckpt_path, &mut checkpoint).await;
                run.status = RunStatus::Cancelled;
                run.error = Some("cancelled".into());
            }
            Err(error) => {
                let _ = save_ingestion_checkpoint(&ckpt_path, &mut checkpoint).await;
                run.status = RunStatus::Failed;
                run.error = Some(error.to_string());
            }
        }

        run.finished_at = Some(Utc::now());
        save_checkpoint(&store, &mut run).await?;
        Ok(run)
    }

    #[allow(clippy::too_many_arguments)]
    async fn flush_streaming_batch(
        &self,
        records: Vec<SourceRecord>,
        sources: BTreeMap<String, PendingSourceProgress>,
        writing: bool,
        options: &RunOptions,
        table: &str,
        target_path: &Path,
        table_present: bool,
        model: &ModelLineage,
        chunking_hash: &str,
        state: &mut DestinationState,
        adapter: &mut Option<LanceAdapter>,
        arrow_schema: &mut Option<sqlly_lance::SchemaRef>,
        embedder: &mut Option<ResolvedEmbedder>,
        stats: &EmbedStats,
        total_tokens: &mut u64,
        has_written: &mut bool,
        run: &mut IngestionRun,
        checkpoint: &mut IngestionCheckpoint,
        ckpt_path: &Path,
        store: &CheckpointStore,
        cancel: &CancellationToken,
    ) -> Result<(), IngestionError> {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        let config = &self.config;
        let mut planned: Vec<PlannedRecord<'_>> = Vec::with_capacity(records.len());
        for record in &records {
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
            let has_current = stored.is_some_and(|keys| keys.contains_key(&key))
                || checkpoint.is_record_committed(&record.source_id, &key);
            let action = match (has_current, stale_rows) {
                (true, 0) => Action::Unchanged,
                (true, _) => Action::Cleanup,
                (false, _) => Action::Embed {
                    changed: stored.is_some(),
                },
            };
            planned.push(PlannedRecord {
                record,
                key,
                action,
                stale_rows,
                chunks: Vec::new(),
            });
        }

        for item in &mut planned {
            match item.action {
                Action::Unchanged => run.counts.unchanged += 1,
                Action::Cleanup => run.counts.cleanup_only += 1,
                Action::Embed { changed: true } => run.counts.changed_records += 1,
                Action::Embed { changed: false } => run.counts.new_records += 1,
            }
            if matches!(item.action, Action::Embed { .. }) {
                let chunks = chunk_text(&item.record.text, &config.chunking, &config.tokenizer);
                *total_tokens += chunks.iter().map(|c| c.token_estimate as u64).sum::<u64>();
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
        }

        if !writing {
            for progress in sources.values() {
                if progress.is_final {
                    run.counts.sources_processed += 1;
                }
            }
            return Ok(());
        }

        let to_embed_indices: Vec<usize> = planned
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| matches!(p.action, Action::Embed { .. }).then_some(idx))
            .collect();
        let cleanup_indices: Vec<usize> = planned
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| matches!(p.action, Action::Cleanup).then_some(idx))
            .collect();

        if !to_embed_indices.is_empty() {
            let estimate = estimate_cost(&config.embedding, *total_tokens);
            check_budget(&config.embedding, &estimate, options.approve_paid_calls)?;
        }

        if !to_embed_indices.is_empty() || !cleanup_indices.is_empty() {
            if adapter.is_none() {
                tokio::fs::create_dir_all(target_path)
                    .await
                    .map_err(|error| IngestionError::Destination(error.to_string()))?;
                let opened = LanceAdapter::open_writable_embedded(target_path, true).await?;
                if !table_present {
                    create_table(&opened, table, model, cancel).await?;
                }
                let schema = opened.schema(table, None, cancel).await?.arrow_schema;
                validate_destination_schema(&schema, table, model)?;
                *arrow_schema = Some(schema);
                *adapter = Some(opened);
            }
            let adapter_ref = adapter.as_ref().expect("adapter initialized");
            let schema_ref = arrow_schema.as_ref().expect("schema initialized");

            if !to_embed_indices.is_empty() {
                if embedder.is_none() {
                    *embedder = Some(match &self.embedder {
                        Some(provided) => provided.clone(),
                        None => {
                            resolve_embedder(&config.embedding, options.approve_network).await?
                        }
                    });
                }
                let embedder_ref = embedder.as_ref().expect("embedder initialized");
                let mut rows = Vec::new();
                let mut chunk_counts: Vec<(usize, u64)> =
                    Vec::with_capacity(to_embed_indices.len());
                for &idx in &to_embed_indices {
                    let item = &mut planned[idx];
                    let chunks = std::mem::take(&mut item.chunks);
                    chunk_counts.push((idx, chunks.len() as u64));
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
                let result =
                    embed_texts(embedder_ref, &config.embedding, texts, stats, cancel).await;
                run.counts.embedding_calls = stats.calls.load(Ordering::Relaxed);
                run.counts.embedding_retries = stats.retries.load(Ordering::Relaxed);
                run.counts.texts_embedded = stats.texts.load(Ordering::Relaxed);
                for (row, vector) in rows.iter_mut().zip(result?) {
                    row.vector = vector;
                }
                let batch = build_batch(schema_ref, &rows, chunking_hash, model, &run.run_id)?;
                let receipt = commit(
                    adapter_ref,
                    MutationIntent::append(table, vec![batch]),
                    cancel,
                )
                .await?;
                record_commit(run, "append", &receipt);
                *has_written = true;
                run.counts.chunks_written += rows.len() as u64;

                let stale: Vec<&PlannedRecord<'_>> = to_embed_indices
                    .iter()
                    .map(|&idx| &planned[idx])
                    .filter(|p| p.stale_rows > 0)
                    .collect();
                delete_stale(adapter_ref, table, &stale, run, cancel).await?;

                for (idx, chunk_count) in chunk_counts {
                    let item = &planned[idx];
                    checkpoint.mark_record_committed(
                        item.record.source_id.clone(),
                        item.key.clone(),
                        chunk_count,
                    );
                    let entry = state
                        .by_source
                        .entry(item.record.source_id.clone())
                        .or_default();
                    entry.clear();
                    entry.insert(item.key.clone(), chunk_count);
                }
                run.counts.records_processed += to_embed_indices.len() as u64;
            }

            if !cleanup_indices.is_empty() {
                let cleanup: Vec<&PlannedRecord<'_>> =
                    cleanup_indices.iter().map(|&idx| &planned[idx]).collect();
                delete_stale(adapter_ref, table, &cleanup, run, cancel).await?;
                *has_written = true;
                for item in &cleanup {
                    if let Some(entry) = state.by_source.get_mut(&item.record.source_id) {
                        entry.retain(|k, _| k == &item.key);
                    }
                }
                run.counts.records_processed += cleanup.len() as u64;
            }
        }

        for (source_key, progress) in sources {
            checkpoint.update_source(SourceCheckpoint {
                source_key,
                content_hash: progress.meta.content_hash,
                row_offset: progress.row_offset,
                mtime_unix_secs: progress.meta.mtime_unix_secs,
                size_bytes: progress.meta.size_bytes,
                completed: progress.is_final,
                updated_at: Utc::now(),
            });
            if progress.is_final {
                run.counts.sources_processed += 1;
            }
        }

        save_ingestion_checkpoint(ckpt_path, checkpoint).await?;
        save_checkpoint(store, run).await?;
        Ok(())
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

struct PendingSourceProgress {
    meta: SourceFileMeta,
    row_offset: u64,
    is_final: bool,
}

fn validate_destination_schema(
    schema: &sqlly_lance::SchemaRef,
    table: &str,
    model: &ModelLineage,
) -> Result<(), IngestionError> {
    let expected = chunk_schema(model)?;
    let names = |s: &sqlly_lance::SchemaRef| {
        s.fields()
            .iter()
            .map(|f| f.name().clone())
            .collect::<Vec<_>>()
    };
    if names(schema) != names(&expected) {
        return Err(IngestionError::Destination(format!(
            "table {table} does not have the ingestion chunk schema; choose another table"
        )));
    }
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
    Ok(())
}

async fn save_ingestion_checkpoint(
    path: &Path,
    checkpoint: &mut IngestionCheckpoint,
) -> Result<(), IngestionError> {
    let path = path.to_path_buf();
    let mut snapshot = checkpoint.clone();
    let updated_at = tokio::task::spawn_blocking(move || {
        snapshot.save_atomic(&path)?;
        Ok::<_, IngestionError>(snapshot.updated_at)
    })
    .await
    .map_err(|err| IngestionError::Checkpoint(format!("checkpoint save worker failed: {err}")))??;
    checkpoint.updated_at = updated_at;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use arrow_array::{Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use sqlly_ai::catalog::{EmbeddingError, EmbeddingProvider};
    use sqlly_lance::{ExportOptions, TransferFormat, export_batches};

    use super::*;
    use crate::ingestion::config::{
        BudgetConfig, ChunkingConfig, CostConfig, EmbeddingConfig, FieldMapping,
        PIPELINE_CONFIG_SCHEMA_VERSION, ProviderKind, RetryConfig, TargetConfig, TokenizerConfig,
    };
    use crate::ingestion::embed::{FIXTURE_PROVIDER_ID, fixture_vector, lineage_for};

    struct FailAfterEmbedder {
        dims: usize,
        fail_after: usize,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl EmbeddingProvider for FailAfterEmbedder {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n >= self.fail_after {
                return Err(EmbeddingError::Other(
                    "simulated mid-run provider failure".into(),
                ));
            }
            Ok(fixture_vector(text, self.dims))
        }

        fn dims(&self) -> usize {
            self.dims
        }

        fn provider_id(&self) -> &str {
            FIXTURE_PROVIDER_ID
        }
    }

    fn base_config(source: SourceConfig, mapping: FieldMapping) -> PipelineConfig {
        PipelineConfig {
            schema_version: PIPELINE_CONFIG_SCHEMA_VERSION,
            name: "streaming-test".into(),
            source,
            mapping,
            chunking: ChunkingConfig::FixedChars {
                max_chars: 256,
                overlap_chars: 0,
            },
            tokenizer: TokenizerConfig::Whitespace,
            embedding: EmbeddingConfig {
                provider: ProviderKind::Fixture,
                model: "fixture-v1".into(),
                revision: "1".into(),
                dimensions: 16,
                batch_size: 4,
                concurrency: 1,
                max_input_tokens: None,
                retry: RetryConfig {
                    max_attempts: 1,
                    initial_backoff_ms: 1,
                    max_backoff_ms: 1,
                },
                cost: CostConfig::default(),
                budget: BudgetConfig::default(),
            },
            target: TargetConfig {
                path: PathBuf::from("lance"),
                table: "chunks".into(),
                isolation: TargetIsolation::TestDataset,
            },
            delete_policy: DeletePolicy::Retain,
            indexes: Vec::new(),
            commit_every_records: 2,
            state_dir: None,
        }
    }

    fn write_parquet_file(dir: &Path, name: &str, rows: &[(&str, &str, i64)]) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("body", DataType::Utf8, false),
            Field::new("score", DataType::Int64, false),
        ]));
        let ids = StringArray::from(rows.iter().map(|r| r.0).collect::<Vec<_>>());
        let bodies = StringArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>());
        let scores = Int64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>());
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(ids), Arc::new(bodies), Arc::new(scores)],
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let stream = futures::stream::iter(vec![Ok::<RecordBatch, sqlly_lance::LanceError>(batch)]);
        let rt = tokio::runtime::Handle::current();
        let dir_buf = dir.to_path_buf();
        let name_path = PathBuf::from(name);
        tokio::task::block_in_place(|| {
            rt.block_on(async {
                export_batches(
                    &dir_buf,
                    &name_path,
                    TransferFormat::Parquet,
                    schema,
                    stream,
                    ExportOptions::default(),
                    &cancel,
                    |_| {},
                )
                .await
                .unwrap();
            });
        });
    }

    async fn destination_summary(dir: &Path) -> BTreeMap<String, u64> {
        let adapter = LanceAdapter::open_embedded(&dir.join("lance"))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let state = scan_destination(&adapter, "chunks__test", &cancel)
            .await
            .unwrap();
        lineage_summary(&state)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_checkpoint_mid_run_failure_and_resume_zero_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let docs_dir = dir.path().join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        for i in 1..=6 {
            std::fs::write(
                docs_dir.join(format!("doc_{i:02}.md")),
                format!("Document number {i} contains unique knowledge about LanceDB."),
            )
            .unwrap();
        }

        let config = base_config(
            SourceConfig::Documents {
                root: PathBuf::from("docs"),
                extensions: vec!["md".into()],
                max_records: 100,
            },
            FieldMapping::default(),
        );
        let ckpt_path = dir.path().join("ckpt.json");
        let cancel = CancellationToken::new();

        // First run: fail on the 3rd text (after batch 1 of 2 records has flushed).
        let failing_embedder = ResolvedEmbedder {
            provider: Arc::new(FailAfterEmbedder {
                dims: config.embedding.dimensions,
                fail_after: 2,
                calls: AtomicUsize::new(0),
            }),
            lineage: lineage_for(&config.embedding),
            model_arg: None,
        };
        let pipeline = IngestionPipeline::new(config.clone(), dir.path())
            .unwrap()
            .with_embedder(failing_embedder);
        let opts = RunOptions {
            allow_target_write: true,
            ..RunOptions::default()
        }
        .with_checkpoint(&ckpt_path)
        .with_batch_flush_rows(2);

        let failed_run = pipeline.run(opts.clone(), &cancel).await.unwrap();
        assert_eq!(failed_run.status, RunStatus::Failed);
        assert_eq!(failed_run.counts.records_processed, 2);
        assert_eq!(failed_run.counts.chunks_written, 2);

        let saved_ckpt = IngestionCheckpoint::load(&ckpt_path).unwrap().unwrap();
        assert_eq!(saved_ckpt.rows_written, 2);
        assert_eq!(saved_ckpt.completed_sources.len(), 2);

        // Resume run with healthy fixture embedder: skips the 2 committed docs,
        // embeds only the remaining 4, and produces exact 6 rows with zero duplicates.
        let resumed_pipeline = IngestionPipeline::new(config, dir.path()).unwrap();
        let resumed_run = resumed_pipeline
            .run(opts.with_resume(true), &cancel)
            .await
            .unwrap();
        assert_eq!(resumed_run.status, RunStatus::Completed);
        assert_eq!(
            resumed_run.resumed_from_run.as_deref(),
            Some(failed_run.run_id.as_str())
        );
        assert_eq!(resumed_run.counts.skipped_unchanged, 2);
        assert_eq!(resumed_run.counts.records_processed, 4);
        assert_eq!(resumed_run.counts.chunks_written, 4);

        let summary = destination_summary(dir.path()).await;
        assert_eq!(summary.len(), 6);
        assert_eq!(summary.values().sum::<u64>(), 6);
        for count in summary.values() {
            assert_eq!(
                *count, 1,
                "each document should have exactly 1 chunk (no duplicates)"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_parquet_directory_in_bounded_batches() {
        let dir = tempfile::tempdir().unwrap();
        let pq_dir = dir.path().join("parquet_data");
        std::fs::create_dir_all(&pq_dir).unwrap();
        write_parquet_file(
            &pq_dir,
            "part-000.parquet",
            &[
                ("p1", "Parquet streaming row one for vector search.", 10),
                ("p2", "Parquet streaming row two for vector search.", 20),
                ("p3", "Parquet streaming row three for vector search.", 30),
            ],
        );
        write_parquet_file(
            &pq_dir,
            "part-001.parquet",
            &[
                ("p4", "Second parquet file row four.", 40),
                ("p5", "Second parquet file row five.", 50),
            ],
        );

        let config = base_config(
            SourceConfig::Parquet {
                uri: "parquet_data".into(),
                batch_size: 2,
                max_records: 100,
            },
            FieldMapping {
                id_column: "id".into(),
                text_columns: vec!["body".into()],
                metadata_columns: vec!["score".into()],
                ..FieldMapping::default()
            },
        );
        let ckpt_path = dir.path().join("parquet-ckpt.json");
        let cancel = CancellationToken::new();
        let pipeline = IngestionPipeline::new(config, dir.path()).unwrap();
        let opts = RunOptions {
            allow_target_write: true,
            ..RunOptions::default()
        }
        .with_checkpoint(&ckpt_path)
        .with_batch_flush_rows(2);

        let run = pipeline.run(opts, &cancel).await.unwrap();
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(run.counts.records_processed, 5);
        assert_eq!(run.counts.chunks_written, 5);
        assert_eq!(run.counts.sources_processed, 2);
        // Bounded batches of 2 across 5 records -> at least 3 append commits.
        assert!(run.destination_commits.len() >= 3);

        let summary = destination_summary(dir.path()).await;
        assert_eq!(summary.len(), 5);
        assert_eq!(summary.values().sum::<u64>(), 5);

        let ckpt = IngestionCheckpoint::load(&ckpt_path).unwrap().unwrap();
        assert_eq!(ckpt.rows_written, 5);
        assert_eq!(ckpt.completed_sources.len(), 2);
        assert!(ckpt.completed_sources.values().all(|s| s.completed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incremental_sync_skips_unchanged_and_picks_up_new_and_modified() {
        let dir = tempfile::tempdir().unwrap();
        let docs_dir = dir.path().join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        std::fs::write(docs_dir.join("alpha.md"), "Alpha initial content.").unwrap();
        std::fs::write(docs_dir.join("beta.md"), "Beta initial content.").unwrap();
        std::fs::write(docs_dir.join("gamma.md"), "Gamma initial content.").unwrap();

        let config = base_config(
            SourceConfig::Documents {
                root: PathBuf::from("docs"),
                extensions: vec!["md".into()],
                max_records: 100,
            },
            FieldMapping::default(),
        );
        let ckpt_path = dir.path().join("watch-ckpt.json");
        let cancel = CancellationToken::new();
        let pipeline = IngestionPipeline::new(config, dir.path()).unwrap();
        let write_opts = || {
            RunOptions {
                allow_target_write: true,
                ..RunOptions::default()
            }
            .with_checkpoint(&ckpt_path)
            .with_batch_flush_rows(2)
        };

        // Pass 1: all 3 files processed.
        let first = pipeline
            .sync_incremental(write_opts(), &cancel)
            .await
            .unwrap();
        assert_eq!(first.run.status, RunStatus::Completed);
        assert_eq!(first.processed, 3);
        assert_eq!(first.skipped_unchanged, 0);
        assert_eq!(first.run.counts.chunks_written, 3);

        // Pass 2: nothing changed -> all 3 skipped, NoOp, zero chunks written.
        let second = pipeline
            .sync_incremental(write_opts(), &cancel)
            .await
            .unwrap();
        assert_eq!(second.run.status, RunStatus::NoOp);
        assert_eq!(second.skipped_unchanged, 3);
        assert_eq!(second.processed, 0);
        assert_eq!(second.run.counts.chunks_written, 0);

        // Modify beta.md (different size + content) and add delta.md.
        std::fs::write(
            docs_dir.join("beta.md"),
            "Beta modified content with significantly more detail for re-embedding.",
        )
        .unwrap();
        std::fs::write(docs_dir.join("delta.md"), "Delta newly added document.").unwrap();

        // Pass 3: alpha & gamma skipped (2), beta & delta processed (2), stale beta chunk deleted.
        let third = pipeline
            .sync_incremental(write_opts(), &cancel)
            .await
            .unwrap();
        assert_eq!(third.run.status, RunStatus::Completed);
        assert_eq!(third.skipped_unchanged, 2);
        assert_eq!(third.processed, 2);
        assert_eq!(third.run.counts.changed_records, 1);
        assert_eq!(third.run.counts.new_records, 1);
        assert_eq!(third.run.counts.chunks_written, 2);
        assert_eq!(third.run.counts.chunks_deleted, 1);

        let summary = destination_summary(dir.path()).await;
        assert_eq!(summary.len(), 4);
        assert_eq!(summary.values().sum::<u64>(), 4);
        for count in summary.values() {
            assert_eq!(*count, 1, "zero stale duplicates after incremental update");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s3_parquet_requires_network_approval() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(
            SourceConfig::Parquet {
                uri: "s3://example-data-bucket/datasets/docs/".into(),
                batch_size: 16,
                max_records: 100,
            },
            FieldMapping {
                id_column: "id".into(),
                text_columns: vec!["body".into()],
                ..FieldMapping::default()
            },
        );
        let pipeline = IngestionPipeline::new(config, dir.path()).unwrap();
        let cancel = CancellationToken::new();
        let err = pipeline
            .run(
                RunOptions {
                    allow_target_write: true,
                    approve_network: false,
                    ..RunOptions::default()
                },
                &cancel,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, IngestionError::ApprovalRequired(_)));
    }

    struct CancelAfterEmbedder {
        dims: usize,
        cancel_after: usize,
        calls: AtomicUsize,
        cancel: CancellationToken,
    }

    #[async_trait]
    impl EmbeddingProvider for CancelAfterEmbedder {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let vec = fixture_vector(text, self.dims);
            if n + 1 >= self.cancel_after {
                self.cancel.cancel();
            }
            Ok(vec)
        }

        fn dims(&self) -> usize {
            self.dims
        }

        fn provider_id(&self) -> &str {
            FIXTURE_PROVIDER_ID
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_single_parquet_file_cancel_and_resume_no_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let pq_dir = dir.path().join("single_pq");
        std::fs::create_dir_all(&pq_dir).unwrap();
        write_parquet_file(
            &pq_dir,
            "events.parquet",
            &[
                ("e1", "Event one body text.", 1),
                ("e2", "Event two body text.", 2),
                ("e3", "Event three body text.", 3),
                ("e4", "Event four body text.", 4),
                ("e5", "Event five body text.", 5),
            ],
        );

        let config = base_config(
            SourceConfig::Parquet {
                uri: "single_pq/events.parquet".into(),
                batch_size: 2,
                max_records: 100,
            },
            FieldMapping {
                id_column: "id".into(),
                text_columns: vec!["body".into()],
                metadata_columns: vec!["score".into()],
                ..FieldMapping::default()
            },
        );
        let ckpt_path = dir.path().join("single-pq-ckpt.json");
        let cancel = CancellationToken::new();
        let cancelling_embedder = ResolvedEmbedder {
            provider: Arc::new(CancelAfterEmbedder {
                dims: config.embedding.dimensions,
                cancel_after: 3,
                calls: AtomicUsize::new(0),
                cancel: cancel.clone(),
            }),
            lineage: lineage_for(&config.embedding),
            model_arg: None,
        };
        let opts = RunOptions {
            allow_target_write: true,
            ..RunOptions::default()
        }
        .with_checkpoint(&ckpt_path)
        .with_batch_flush_rows(2);

        let first_pipeline = IngestionPipeline::new(config.clone(), dir.path())
            .unwrap()
            .with_embedder(cancelling_embedder);
        let cancelled_run = first_pipeline.run(opts.clone(), &cancel).await.unwrap();
        assert_eq!(cancelled_run.status, RunStatus::Cancelled);
        assert_eq!(cancelled_run.counts.records_processed, 2);

        // Resume with fresh cancellation token and healthy fixture embedder.
        let fresh_cancel = CancellationToken::new();
        let resumed_pipeline = IngestionPipeline::new(config, dir.path()).unwrap();
        let resumed_run = resumed_pipeline
            .run(opts.with_resume(true), &fresh_cancel)
            .await
            .unwrap();
        assert_eq!(resumed_run.status, RunStatus::Completed);
        assert_eq!(resumed_run.counts.unchanged, 2);
        assert_eq!(resumed_run.counts.records_processed, 3);
        assert_eq!(resumed_run.counts.chunks_written, 3);

        let summary = destination_summary(dir.path()).await;
        assert_eq!(summary.len(), 5);
        assert_eq!(summary.values().sum::<u64>(), 5);
        for count in summary.values() {
            assert_eq!(*count, 1);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_multi_row_group_parquet_failure_and_resume_zero_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("body", DataType::Utf8, false),
            Field::new("score", DataType::Int64, false),
        ]));
        let batches: Vec<sqlly_lance::Result<RecordBatch>> = [
            vec![
                ("rg1-a", "Row group one record alpha.", 1_i64),
                ("rg1-b", "Row group one record beta.", 2),
                ("rg1-c", "Row group one record gamma.", 3),
            ],
            vec![
                ("rg2-a", "Row group two record alpha.", 4),
                ("rg2-b", "Row group two record beta.", 5),
                ("rg2-c", "Row group two record gamma.", 6),
            ],
            vec![
                ("rg3-a", "Row group three record alpha.", 7),
                ("rg3-b", "Row group three record beta.", 8),
                ("rg3-c", "Row group three record gamma.", 9),
            ],
        ]
        .into_iter()
        .map(|rows| {
            let ids = StringArray::from(rows.iter().map(|r| r.0).collect::<Vec<_>>());
            let bodies = StringArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>());
            let scores = Int64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>());
            Ok(RecordBatch::try_new(
                schema.clone(),
                vec![Arc::new(ids), Arc::new(bodies), Arc::new(scores)],
            )
            .unwrap())
        })
        .collect();

        let cancel = CancellationToken::new();
        let stream = futures::stream::iter(batches);
        export_batches(
            dir.path(),
            Path::new("multi_rg.parquet"),
            TransferFormat::Parquet,
            schema,
            stream,
            ExportOptions::default(),
            &cancel,
            |_| {},
        )
        .await
        .unwrap();

        let config = base_config(
            SourceConfig::Parquet {
                uri: "multi_rg.parquet".into(),
                batch_size: 2,
                max_records: 100,
            },
            FieldMapping {
                id_column: "id".into(),
                text_columns: vec!["body".into()],
                metadata_columns: vec!["score".into()],
                ..FieldMapping::default()
            },
        );
        let ckpt_path = dir.path().join("multi-rg-ckpt.json");

        // Fail after 4 rows (2 bounded batches of 2 committed).
        let failing_embedder = ResolvedEmbedder {
            provider: Arc::new(FailAfterEmbedder {
                dims: config.embedding.dimensions,
                fail_after: 4,
                calls: AtomicUsize::new(0),
            }),
            lineage: lineage_for(&config.embedding),
            model_arg: None,
        };
        let pipeline = IngestionPipeline::new(config.clone(), dir.path())
            .unwrap()
            .with_embedder(failing_embedder);
        let opts = RunOptions {
            allow_target_write: true,
            ..RunOptions::default()
        }
        .with_checkpoint(&ckpt_path)
        .with_batch_flush_rows(2);

        let failed = pipeline.run(opts.clone(), &cancel).await.unwrap();
        assert_eq!(failed.status, RunStatus::Failed);
        assert_eq!(failed.counts.records_processed, 4);
        assert_eq!(failed.counts.chunks_written, 4);

        // Resume to completion: only the remaining 5 rows are embedded & written.
        let resumed_pipeline = IngestionPipeline::new(config, dir.path()).unwrap();
        let resumed = resumed_pipeline
            .run(opts.with_resume(true), &cancel)
            .await
            .unwrap();
        assert_eq!(resumed.status, RunStatus::Completed);
        assert_eq!(resumed.counts.unchanged, 4);
        assert_eq!(resumed.counts.records_processed, 5);
        assert_eq!(resumed.counts.chunks_written, 5);

        let summary = destination_summary(dir.path()).await;
        assert_eq!(summary.len(), 9);
        assert_eq!(summary.values().sum::<u64>(), 9);
        for count in summary.values() {
            assert_eq!(
                *count, 1,
                "zero duplicate chunks after multi-row-group resume"
            );
        }
    }
}
