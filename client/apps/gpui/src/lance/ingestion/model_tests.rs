use super::*;
use sqlly_services::ingestion::{CancellationToken, IngestionPipeline, estimate_cost};

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    crate::ensure_test_tokio_runtime();
    crate::tokio_handle().block_on(future)
}

fn csv_draft(dir: &Path) -> IngestionDraft {
    let csv = dir.join("tickets.csv");
    std::fs::write(
        &csv,
        "id,body,api_token\n1,Refunds take five days,abc\n2,Shipping is free over 50,def\n",
    )
    .unwrap();
    let mut draft = IngestionDraft::new(Some(&dir.join("lake")));
    draft.source = SourceKind::File;
    draft.set(DraftField::FilePath, &csv.display().to_string());
    draft.set(DraftField::IdColumn, "id");
    draft.set(DraftField::TextColumns, "body");
    draft.set(DraftField::ChunkSize, "8");
    draft
}

fn planned_run(draft: &IngestionDraft) -> IngestionRun {
    let config = draft.to_config().expect("valid config");
    let base = config.target.path.clone();
    let pipeline = IngestionPipeline::new(config, base).expect("pipeline");
    block_on(pipeline.plan(&CancellationToken::new())).expect("plan")
}

#[test]
fn a_new_draft_assumes_no_chunk_size() {
    let draft = IngestionDraft::new(None);
    assert_eq!(
        draft.chunk_size(),
        Err(DraftError::Required(DraftField::ChunkSize))
    );
    assert_eq!(draft.approvals, Approvals::default());
    assert_eq!(draft.isolation, TargetIsolation::TestDataset);
}

#[test]
fn a_source_preview_does_not_need_a_chunk_size() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.set(DraftField::ChunkSize, "");
    assert!(draft.preview_config().is_ok());
    assert_eq!(
        draft.to_config(),
        Err(DraftError::Required(DraftField::ChunkSize))
    );
    assert_eq!(
        draft.to_config().unwrap_err().field(),
        Some(DraftField::ChunkSize)
    );
    assert_eq!(DraftError::NoConnection.field(), None);
    draft.set(DraftField::ChunkSize, "abc");
    assert_eq!(
        draft.preview_config(),
        Err(DraftError::NotANumber(DraftField::ChunkSize))
    );
}

#[test]
fn pdf_and_missing_connection_are_refused_before_any_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.source = SourceKind::Pdf;
    assert_eq!(draft.to_config(), Err(DraftError::PdfUnavailable));
    draft.source = SourceKind::Relational;
    draft.set(DraftField::Query, "select 1");
    assert_eq!(draft.to_config(), Err(DraftError::NoConnection));
}

#[test]
fn numbers_and_backend_validation_surface_as_draft_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.set(DraftField::Dimensions, "many");
    assert_eq!(
        draft.to_config(),
        Err(DraftError::NotANumber(DraftField::Dimensions))
    );
    draft.set(DraftField::Dimensions, "32");
    draft.set(DraftField::ChunkOverlap, "8");
    assert!(matches!(draft.to_config(), Err(DraftError::Invalid(_))));
}

#[test]
fn file_sources_split_root_and_name_and_preview_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let draft = csv_draft(dir.path());
    let config = draft.preview_config().unwrap();
    match &config.source {
        SourceConfig::File {
            root,
            path,
            max_records,
            ..
        } => {
            assert_eq!(root, dir.path());
            assert_eq!(path, Path::new("tickets.csv"));
            assert_eq!(*max_records, PREVIEW_RECORDS);
        }
        other => panic!("unexpected source {other:?}"),
    }
    assert_eq!(config.target.resolved_table(), "chunks__test");
}

#[test]
fn writes_need_the_explicit_toggle() {
    let mut draft = IngestionDraft::new(None);
    assert!(!draft.run_options(true).allow_target_write);
    draft.approvals.target_write = true;
    assert!(draft.run_options(true).allow_target_write);
    assert!(!draft.run_options(false).allow_target_write);
    assert!(!draft.run_options(true).allow_production_write);
}

#[test]
fn comparison_covers_every_strategy_at_the_draft_size() {
    let dir = tempfile::tempdir().unwrap();
    let draft = csv_draft(dir.path());
    let strategies = draft.comparison_strategies().unwrap();
    assert_eq!(strategies.len(), StrategyKind::ALL.len());
    assert_eq!(
        strategies[0].1,
        ChunkingConfig::FixedChars {
            max_chars: 8,
            overlap_chars: 0
        }
    );
}

#[test]
fn secret_like_columns_fail_at_the_source_stage() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.set(DraftField::MetadataColumns, "api_token");
    let config = draft.to_config().unwrap();
    let base = config.target.path.clone();
    let pipeline = IngestionPipeline::new(config, base).unwrap();
    let error =
        block_on(pipeline.plan(&CancellationToken::new())).expect_err("secret column refused");
    let lab = lab_error(&error);
    assert_eq!(lab.key, "lance.ingestion.error_secret_column");
    assert_eq!(lab.stage, Some(PipelineStage::Source));
    draft.approved_secret_columns.insert("api_token".into());
    assert!(draft.to_config().unwrap().mapping.approved_secret_columns == vec!["api_token"]);
}

#[test]
fn graph_moves_from_waiting_to_planned_to_done() {
    let dir = tempfile::tempdir().unwrap();
    let draft = csv_draft(dir.path());
    let waiting = stage_statuses(StageInputs::default());
    assert!(waiting.iter().all(|(stage, status)| match stage {
        PipelineStage::Index | PipelineStage::Evaluate => *status == StageStatus::NotConfigured,
        _ => *status == StageStatus::Waiting,
    }));
    let plan = planned_run(&draft);
    let planned = stage_statuses(StageInputs {
        plan: Some(&plan),
        ..StageInputs::default()
    });
    assert_eq!(planned[0].1, StageStatus::Done);
    assert_eq!(planned[4].1, StageStatus::Planned);
    assert_eq!(planned[6].1, StageStatus::Planned);

    let mut run = plan.clone();
    run.status = RunStatus::Completed;
    run.counts.texts_embedded = 2;
    run.counts.chunks_written = 2;
    let done = stage_statuses(StageInputs {
        plan: Some(&plan),
        run: Some(&run),
        ..StageInputs::default()
    });
    for stage in [
        PipelineStage::Chunk,
        PipelineStage::Embed,
        PipelineStage::Validate,
        PipelineStage::Write,
    ] {
        let status = done.iter().find(|(s, _)| *s == stage).unwrap().1;
        assert_eq!(status, StageStatus::Done, "{stage:?}");
    }
    run.status = RunStatus::NoOp;
    run.counts.texts_embedded = 0;
    run.counts.chunks_written = 0;
    let noop = stage_statuses(StageInputs {
        run: Some(&run),
        ..StageInputs::default()
    });
    assert_eq!(noop[4].1, StageStatus::Skipped);
    assert_eq!(noop[6].1, StageStatus::Skipped);
}

#[test]
fn a_start_up_failure_marks_its_stage_and_relational_sources_skip_parsing() {
    let statuses = stage_statuses(StageInputs {
        relational: true,
        failed_at: Some(PipelineStage::Embed),
        ..StageInputs::default()
    });
    assert_eq!(statuses[1].1, StageStatus::NotApplicable);
    assert_eq!(statuses[4].1, StageStatus::Failed);
}

#[test]
fn budget_gate_needs_approval_before_paid_calls() {
    let mut draft = IngestionDraft::new(None);
    draft.set(DraftField::PricePerMillion, "0.02");
    draft.set(DraftField::BudgetCost, "0.000001");
    let config = draft.embedding().unwrap();
    let estimate = estimate_cost(&config, 1_000_000);
    assert_eq!(
        budget_state(&config, &estimate, false),
        BudgetState::NeedsApproval
    );
    assert!(matches!(
        budget_state(&config, &estimate, true),
        BudgetState::OverBudget(_)
    ));
    let free = IngestionDraft::new(None).embedding().unwrap();
    assert_eq!(
        budget_state(&free, &estimate_cost(&free, 10), false),
        BudgetState::Free
    );
}

#[test]
fn resume_needs_a_failed_run_of_the_same_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = planned_run(&csv_draft(dir.path()));
    let hash = run.config_hash.clone();
    assert_eq!(resume_state(&run, Some(&hash)), ResumeState::NotResumable);
    run.status = RunStatus::Failed;
    assert_eq!(resume_state(&run, Some(&hash)), ResumeState::Resumable);
    assert_eq!(
        resume_state(&run, Some("other")),
        ResumeState::ConfigChanged
    );
    assert_eq!(resume_state(&run, None), ResumeState::ConfigChanged);
}

#[test]
fn every_backend_error_has_a_distinct_key() {
    let errors = [
        IngestionError::InvalidConfig(String::new()),
        IngestionError::Unavailable(String::new()),
        IngestionError::SecretColumnNotApproved(String::new()),
        IngestionError::ApprovalRequired(String::new()),
        IngestionError::BudgetExceeded(String::new()),
        IngestionError::Source(String::new()),
        IngestionError::Provider(String::new()),
        IngestionError::Validation(String::new()),
        IngestionError::Destination(String::new()),
        IngestionError::Checkpoint(String::new()),
        IngestionError::Cancelled,
    ];
    let keys: Vec<_> = errors.iter().map(|error| lab_error(error).key).collect();
    for (index, key) in keys.iter().enumerate() {
        assert!(!keys[..index].contains(key), "{key} repeated");
    }
    assert!(lab_error(&IngestionError::Cancelled).is_cancelled());
}

#[test]
fn configured_index_and_evaluation_wait_then_plan_instead_of_not_configured() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.index = IndexChoice::VectorIvfFlat;
    let config = draft.to_config().unwrap();
    assert_eq!(config.indexes.len(), 1);
    assert_eq!(config.indexes[0].column, "vector");
    draft.set(DraftField::IndexPartitions, "many");
    assert_eq!(
        draft.to_config(),
        Err(DraftError::NotANumber(DraftField::IndexPartitions))
    );
    let configured = StageInputs {
        index_configured: true,
        evaluation_configured: true,
        ..StageInputs::default()
    };
    let waiting = stage_statuses(configured);
    assert_eq!(waiting[7].1, StageStatus::Waiting);
    assert_eq!(waiting[8].1, StageStatus::Waiting);
    draft.set(DraftField::IndexPartitions, "2");
    let plan = planned_run(&draft);
    let planned = stage_statuses(StageInputs {
        plan: Some(&plan),
        ..configured
    });
    assert_eq!(planned[7].1, StageStatus::Planned);
    assert_eq!(planned[8].1, StageStatus::Planned);
    assert_eq!(draft.suite_path(), None);
    draft.set(DraftField::SuitePath, " /tmp/suite.json ");
    assert_eq!(draft.suite_path(), Some(PathBuf::from("/tmp/suite.json")));
}

#[test]
fn saved_sources_show_their_connection_name() {
    let profile = sqlly_core::ConnectionProfile::sql_login(
        "Northwind SQLite",
        "northwind.sqlite",
        "",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    let identity = format!("saved:{}", profile.id.0);
    assert_eq!(
        source_display_name(&identity, std::slice::from_ref(&profile)),
        "Northwind SQLite"
    );
    assert_eq!(source_display_name(&identity, &[]), identity);
    assert_eq!(
        source_display_name("sqlite:/data/support.sqlite", &[profile]),
        "sqlite:/data/support.sqlite"
    );
    let time = chrono::DateTime::parse_from_rfc3339("2026-12-08T07:56:00.521752+00:00")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(snapshot_time_text(&time), "2026-12-08 07:56:00 UTC");
}

#[test]
fn a_stage_chip_reserves_the_same_labels_while_the_pipeline_progresses() {
    let dir = tempfile::tempdir().unwrap();
    let draft = csv_draft(dir.path());
    let plan = planned_run(&draft);
    let waiting = stage_statuses(StageInputs::default());
    let previewed = stage_statuses(StageInputs {
        source_previewed: true,
        chunks_previewed: true,
        ..StageInputs::default()
    });
    let running = stage_statuses(StageInputs {
        source_previewed: true,
        running: true,
        ..StageInputs::default()
    });
    let planned = stage_statuses(StageInputs {
        plan: Some(&plan),
        ..StageInputs::default()
    });
    assert_eq!(previewed[0].1, StageStatus::Previewed);
    for later in [&previewed, &running, &planned] {
        for (before, after) in waiting.iter().zip(later.iter()) {
            assert_eq!(before.0, after.0);
            // Same reserved label set => same chip width => nothing reflows.
            assert_eq!(
                reserved_stage_statuses(before.1),
                reserved_stage_statuses(after.1),
                "{:?}: {:?} -> {:?}",
                before.0,
                before.1,
                after.1
            );
            assert!(reserved_stage_statuses(after.1).contains(&after.1));
        }
    }
}

#[test]
fn picking_a_source_column_toggles_list_fields_and_replaces_single_ones() {
    assert_eq!(pick_column("subject", "body", true), "subject, body");
    assert_eq!(pick_column("subject, body", "subject", true), "body");
    assert_eq!(pick_column(" ,", "body", true), "body");
    assert_eq!(pick_column("ticket_id", "id", false), "id");
    assert_eq!(DraftField::TextColumns.column_picker(), Some(true));
    assert_eq!(DraftField::IdColumn.column_picker(), Some(false));
    assert_eq!(DraftField::ChunkSize.column_picker(), None);
    assert!(DraftField::Query.identifies_source());
    assert!(!DraftField::TextColumns.identifies_source());
}

#[test]
fn a_source_error_marks_the_field_that_names_the_missing_column() {
    let mut draft = IngestionDraft::new(None);
    draft.set(DraftField::IdColumn, "ticket_id");
    draft.set(DraftField::TextColumns, "subject, body_missing");
    draft.set(DraftField::MetadataColumns, "region");
    let marked = fields_named_by_error(
        &draft,
        "query result is missing mapped columns: body_missing",
    );
    assert_eq!(
        marked,
        vec![(DraftField::TextColumns, "body_missing".to_owned())]
    );
    // "body" is not a token of "body_missing".
    draft.set(DraftField::TextColumns, "body");
    assert!(fields_named_by_error(&draft, "missing mapped columns: body_missing.").is_empty());
}

#[test]
fn the_verdict_reports_the_furthest_step_reached() {
    use sqlly_services::ingestion::RunStatus;
    let facts = |status| RunFacts {
        status,
        table: "chunks".into(),
        new_records: 3,
        changed_records: 1,
        unchanged: 116,
        chunks_written: 9,
        version: Some(24),
    };
    assert_eq!(
        ingest_verdict(None, None, None),
        IngestVerdict::NotPreviewed
    );
    assert_eq!(
        ingest_verdict(Some((120, 0, 5)), None, None),
        IngestVerdict::Previewed {
            records: 120,
            rejected: 0,
            mapped: 5
        }
    );
    let planned = ingest_verdict(Some((120, 0, 5)), Some(facts(RunStatus::Planned)), None);
    assert!(matches!(planned, IngestVerdict::Planned(_)));
    // A dry-run result in `run` does not count as a write.
    let dry = ingest_verdict(
        Some((120, 0, 5)),
        Some(facts(RunStatus::Planned)),
        Some(facts(RunStatus::Planned)),
    );
    assert!(matches!(dry, IngestVerdict::Planned(_)));
    assert!(matches!(
        ingest_verdict(None, None, Some(facts(RunStatus::Completed))),
        IngestVerdict::Written(_)
    ));
    assert!(matches!(
        ingest_verdict(None, None, Some(facts(RunStatus::NoOp))),
        IngestVerdict::NoChange(_)
    ));
    assert!(matches!(
        ingest_verdict(None, None, Some(facts(RunStatus::Failed))),
        IngestVerdict::Failed(_)
    ));
}

/// G2: a table the lab writes records its embedding model on the vector
/// column, so Search, Search Lab and the Detective can embed typed questions
/// with that model instead of treating the vectors as precomputed.
#[test]
fn ingested_tables_record_the_model_search_embeds_questions_with() {
    use crate::lance::query_input_model::{EmbedderKind, question_embedder};
    use sqlly_services::ingestion::{
        FixtureEmbeddingProvider, ProviderKind, ResolvedEmbedder, RunStatus,
    };

    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.approvals.target_write = true;
    let mut config = draft.to_config().expect("valid config");
    config.embedding.provider = ProviderKind::Ollama;
    config.embedding.model = "nomic-embed-text".into();
    let embedder = ResolvedEmbedder::custom(
        std::sync::Arc::new(FixtureEmbeddingProvider::new(config.embedding.dimensions)),
        &config.embedding,
    );
    let table = config.target.resolved_table();
    let target = config.target.path.clone();
    let dimensions = config.embedding.dimensions;
    let pipeline = IngestionPipeline::new(config, target.clone())
        .expect("pipeline")
        .with_embedder(embedder);
    let run =
        block_on(pipeline.run(draft.run_options(true), &CancellationToken::new())).expect("run");
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);

    let schema = block_on(async {
        let adapter = sqlly_lance::LanceAdapter::open_embedded(&target)
            .await
            .unwrap();
        adapter
            .schema(&table, None, &CancellationToken::new())
            .await
            .unwrap()
    });
    let model = crate::lance::retrieval_backend::retrieval_model(&schema, "vector").unwrap();
    assert_eq!(model.provider, "ollama:nomic-embed-text");
    assert_eq!(model.provider_model_id, "nomic-embed-text");
    assert_eq!(model.revision, "unspecified");
    assert_eq!(model.dimensions, dimensions);
    let settings = question_embedder(&model, false).expect("typed questions are available");
    assert_eq!(settings.kind, EmbedderKind::Ollama);
}

#[test]
fn parquet_source_supports_local_and_s3_uris_and_bounds_preview() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = IngestionDraft::new(Some(&dir.path().join("lake")));
    draft.source = SourceKind::Parquet;
    draft.set(DraftField::IdColumn, "id");
    draft.set(DraftField::TextColumns, "body");
    draft.set(DraftField::ChunkSize, "128");
    assert_eq!(
        draft.to_config(),
        Err(DraftError::Required(DraftField::ParquetUri))
    );

    draft.set(DraftField::ParquetUri, "s3://my-bucket/docs/part-0.parquet");
    draft.set(DraftField::ParquetBatchSize, "512");
    assert!(draft.is_remote_parquet());
    let config = draft.to_config().expect("valid parquet config");
    match &config.source {
        SourceConfig::Parquet {
            uri,
            batch_size,
            max_records,
        } => {
            assert_eq!(uri, "s3://my-bucket/docs/part-0.parquet");
            assert_eq!(*batch_size, 512);
            assert_eq!(*max_records, DEFAULT_MAX_RECORDS);
        }
        other => panic!("unexpected source {other:?}"),
    }

    let preview = draft.preview_config().expect("preview parquet config");
    assert_eq!(preview.source.max_records(), PREVIEW_RECORDS);

    draft.set(DraftField::ParquetUri, "/data/local.parquet");
    assert!(!draft.is_remote_parquet());
}

#[test]
fn run_options_propagate_checkpoint_resume_incremental_and_batch_flush() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = csv_draft(dir.path());
    draft.approvals.target_write = true;
    draft.approvals.network = true;
    draft.resume_checkpoint = true;
    draft.incremental = true;
    draft.set(DraftField::CheckpointPath, "/tmp/ingest-ckpt.json");
    draft.set(DraftField::BatchFlushRows, "250");

    let options = draft.run_options(true);
    assert!(options.allow_target_write);
    assert!(options.approve_network);
    assert!(options.resume);
    assert!(options.incremental);
    assert_eq!(
        options.checkpoint_path.as_deref(),
        Some(Path::new("/tmp/ingest-ckpt.json"))
    );
    assert_eq!(options.batch_flush_rows, Some(250));

    // Zero or non-numeric batch flush rows are rejected during validation.
    draft.set(DraftField::BatchFlushRows, "0");
    assert_eq!(
        draft.to_config(),
        Err(DraftError::NotANumber(DraftField::BatchFlushRows))
    );
    draft.set(DraftField::BatchFlushRows, "not-a-number");
    assert_eq!(
        draft.to_config(),
        Err(DraftError::NotANumber(DraftField::BatchFlushRows))
    );
}

#[test]
fn applying_saved_embedding_profile_updates_provider_model_and_dimensions() {
    use sqlly_services::embedding_profiles::{EmbeddingProfile, EmbeddingProviderKind};

    let mut draft = IngestionDraft::new(None);
    let mut profile = EmbeddingProfile::from_preset(EmbeddingProviderKind::OpenAi, "Prod OpenAI");
    profile.model = "text-embedding-3-large".into();
    profile.dimensions = Some(3072);

    draft.apply_embedding_profile(&profile);
    assert_eq!(
        draft.selected_embedding_profile_id.as_deref(),
        Some(profile.id.as_str())
    );
    assert_eq!(draft.provider, ProviderKind::OpenAi);
    assert_eq!(draft.get(DraftField::Model), "text-embedding-3-large");
    assert_eq!(draft.get(DraftField::Dimensions), "3072");

    draft.clear_embedding_profile();
    assert_eq!(draft.selected_embedding_profile_id, None);
}
