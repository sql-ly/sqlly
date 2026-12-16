//! WOW-08 / WOW-11 acceptance on Dataset D: ingest a seeded SQLite support
//! database into Lance with the offline fixture provider, rerun as a no-op,
//! update the source and reprocess only the affected tickets, fail mid-run
//! and resume without duplicates, join hits back to operational rows, search
//! schema descriptions by meaning, and prove the read-only source file is
//! byte-for-byte unchanged by every ingestion step.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow_array::{Array, Int64Array, RecordBatch, StringArray};
use async_trait::async_trait;
use futures::TryStreamExt;
use sqlly_ai::catalog::{EmbeddingError, EmbeddingProvider};
use sqlly_lance::{CancellationToken, LanceAdapter, ScanRequest, SearchMode, SearchRequest};
use sqlly_services::ingestion::bridge::{JoinRequest, MetadataEntry, SemanticMetadataIndex};
use sqlly_services::ingestion::demo_data;
use sqlly_services::ingestion::source::DatabaseReadOnlyMode;
use sqlly_services::ingestion::*;
use sqlly_services::query::{DefaultQueryExecutor, QueryExecutor};

const TICKETS: usize = 40;

struct Demo {
    _temp: tempfile::TempDir,
    dir: PathBuf,
    queries: Arc<dyn QueryExecutor>,
}

impl Demo {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let connection = rusqlite::Connection::open(dir.join("support.sqlite")).unwrap();
        connection
            .execute_batch(&demo_data::seed_sql(&demo_data::generate(TICKETS)))
            .unwrap();
        drop(connection);
        Self {
            _temp: temp,
            dir,
            queries: Arc::new(DefaultQueryExecutor::new()),
        }
    }

    fn config(&self) -> PipelineConfig {
        PipelineConfig::from_json(&demo_data::pipeline_config_json("support.sqlite", "lance"))
            .unwrap()
    }

    fn pipeline(&self, config: PipelineConfig) -> IngestionPipeline {
        IngestionPipeline::new(config, &self.dir)
            .unwrap()
            .with_source_environment(SourceEnvironment {
                queries: Some(self.queries.clone()),
                saved_profile: None,
            })
    }

    fn source_bytes(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("support.sqlite")).unwrap()
    }

    fn apply_update(&self) {
        let connection = rusqlite::Connection::open(self.dir.join("support.sqlite")).unwrap();
        connection.execute_batch(&demo_data::update_sql()).unwrap();
    }

    fn lance_dir(&self) -> PathBuf {
        self.dir.join("lance")
    }
}

fn write() -> RunOptions {
    RunOptions {
        allow_target_write: true,
        ..RunOptions::default()
    }
}

#[derive(Debug, Clone)]
struct StoredChunk {
    source_id: String,
    ordinal: i64,
    content_hash: String,
    run_id: String,
    metadata: String,
}

async fn stored(dir: &Path) -> Vec<StoredChunk> {
    let adapter = LanceAdapter::open_embedded(dir).await.unwrap();
    let mut request = ScanRequest::new("support_chunks__test");
    request.limit = 100_000;
    request.projection = [
        "source_id",
        "chunk_ordinal",
        "content_hash",
        "pipeline_run_id",
        "metadata_json",
    ]
    .map(str::to_owned)
    .to_vec();
    let batches: Vec<RecordBatch> = adapter
        .scan(request, CancellationToken::new())
        .await
        .unwrap()
        .stream
        .try_collect()
        .await
        .unwrap();
    let text = |batch: &RecordBatch, name: &str| {
        batch
            .column_by_name(name)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .clone()
    };
    let mut rows = Vec::new();
    for batch in &batches {
        let ids = text(batch, "source_id");
        let hashes = text(batch, "content_hash");
        let runs = text(batch, "pipeline_run_id");
        let metadata = text(batch, "metadata_json");
        let ordinals = batch
            .column_by_name("chunk_ordinal")
            .unwrap()
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .clone();
        for row in 0..batch.num_rows() {
            rows.push(StoredChunk {
                source_id: ids.value(row).to_owned(),
                ordinal: ordinals.value(row),
                content_hash: hashes.value(row).to_owned(),
                run_id: runs.value(row).to_owned(),
                metadata: metadata.value(row).to_owned(),
            });
        }
    }
    rows
}

fn assert_no_duplicates(rows: &[StoredChunk]) {
    let mut seen = BTreeSet::new();
    for row in rows {
        assert!(
            seen.insert((row.source_id.clone(), row.ordinal)),
            "duplicate chunk {}#{}",
            row.source_id,
            row.ordinal
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dataset_d_ingest_rerun_update_and_lineage() {
    let demo = Demo::new();
    let original_source = demo.source_bytes();
    let config = demo.config();
    let cancel = CancellationToken::new();

    // Dry run: reads the source, writes nothing.
    let plan = demo.pipeline(config.clone()).plan(&cancel).await.unwrap();
    assert_eq!(plan.status, RunStatus::Planned);
    assert_eq!(plan.counts.new_records, TICKETS as u64);
    assert!(
        !demo.lance_dir().exists(),
        "a dry run must not create the target"
    );
    let evidence = plan.source.read_only.clone().unwrap();
    assert!(evidence.select_only_gate);
    assert_eq!(
        evidence.database_mode,
        DatabaseReadOnlyMode::QueryOnlyPragma
    );

    // First write.
    let first = demo
        .pipeline(config.clone())
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(first.status, RunStatus::Completed, "{:?}", first.error);
    assert_eq!(first.counts.new_records, TICKETS as u64);
    assert_eq!(first.counts.records_processed, TICKETS as u64);
    assert!(
        first.counts.chunks_written > TICKETS as u64,
        "Markdown tickets should split"
    );
    assert_eq!(first.indexes.len(), 1);
    assert_eq!(first.indexes[0].status, "built");
    assert_eq!(first.target.table, "support_chunks__test");
    let rows = stored(&demo.lance_dir()).await;
    assert_eq!(rows.len() as u64, first.counts.chunks_written);
    assert_no_duplicates(&rows);
    let ids: BTreeSet<&str> = rows.iter().map(|r| r.source_id.as_str()).collect();
    assert_eq!(ids.len(), TICKETS);
    assert!(rows.iter().all(|r| r.run_id == first.run_id));
    assert!(rows.iter().all(|r| !r.metadata.contains("tok_synthetic")));
    assert!(rows.iter().all(|r| r.metadata.contains("\"region\"")));
    assert_eq!(
        demo.source_bytes(),
        original_source,
        "ingestion changed the source"
    );

    // The destination schema is the documented contract.
    let adapter = LanceAdapter::open_embedded(demo.lance_dir()).await.unwrap();
    let schema = adapter
        .schema("support_chunks__test", None, &cancel)
        .await
        .unwrap();
    let columns: Vec<String> = schema
        .arrow_schema
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    assert_eq!(
        columns,
        demo_data::EXPECTED_CHUNK_COLUMNS
            .map(str::to_owned)
            .to_vec()
    );
    drop(adapter);

    // Rerun: a no-op that writes nothing.
    let again = demo
        .pipeline(config.clone())
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(again.status, RunStatus::NoOp);
    assert_eq!(again.run_key, first.run_key);
    assert!(again.destination_commits.is_empty());
    assert_eq!(again.counts.unchanged, TICKETS as u64);
    assert_eq!(again.counts.embedding_calls, 0);
    assert_eq!(again.destination_version, first.destination_version);

    // Update the source: two bodies change, one ticket is deleted, and a
    // non-ingested customer email changes.
    demo.apply_update();
    let updated_source = demo.source_bytes();
    let third = demo
        .pipeline(config.clone())
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(third.status, RunStatus::Completed, "{:?}", third.error);
    assert_ne!(third.run_key, first.run_key);
    assert_eq!(third.counts.changed_records, 2);
    assert_eq!(third.counts.new_records, 0);
    assert_eq!(third.counts.unchanged, TICKETS as u64 - 3);
    assert_eq!(third.counts.orphaned_records, 1);
    assert_eq!(third.counts.orphaned_deleted, 1);
    assert_eq!(third.counts.records_processed, 2);
    let after = stored(&demo.lance_dir()).await;
    assert_no_duplicates(&after);
    let by_source: BTreeMap<&str, Vec<&StoredChunk>> =
        after.iter().fold(BTreeMap::new(), |mut map, row| {
            map.entry(row.source_id.as_str()).or_default().push(row);
            map
        });
    assert!(!by_source.contains_key(demo_data::DELETED_TICKET_IDS[0]));
    assert_eq!(by_source.len(), TICKETS - 1);
    for (id, chunks) in &by_source {
        let expected_run = if demo_data::UPDATED_TICKET_IDS.contains(id) {
            &third.run_id
        } else {
            &first.run_id
        };
        assert!(chunks.iter().all(|c| &c.run_id == expected_run), "{id}");
    }
    let changed_hashes: BTreeSet<&str> = after
        .iter()
        .filter(|r| r.source_id == demo_data::UPDATED_TICKET_IDS[0])
        .map(|r| r.content_hash.as_str())
        .collect();
    let original_hashes: BTreeSet<&str> = rows
        .iter()
        .filter(|r| r.source_id == demo_data::UPDATED_TICKET_IDS[0])
        .map(|r| r.content_hash.as_str())
        .collect();
    assert_eq!(changed_hashes.len(), 1);
    assert!(changed_hashes.is_disjoint(&original_hashes));
    assert_eq!(demo.source_bytes(), updated_source);

    // Run history is on disk and never holds source text.
    let history = demo.pipeline(config).checkpoints().list().unwrap();
    assert_eq!(history.len(), 3);
    let json = std::fs::read_to_string(
        demo.lance_dir()
            .join("_sqlly_ingestion")
            .join(format!("{}.json", first.run_id)),
    )
    .unwrap();
    assert!(!json.contains("Restarted the device"));
}

/// Fails every call once `ok_calls` successful calls were made.
struct FailingAfter {
    ok_calls: AtomicUsize,
}

#[async_trait]
impl EmbeddingProvider for FailingAfter {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        Ok(fixture_vector(text, 32))
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        if self
            .ok_calls
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_err()
        {
            return Err(EmbeddingError::Other("simulated provider outage".into()));
        }
        Ok(texts.iter().map(|t| fixture_vector(t, 32)).collect())
    }

    fn dims(&self) -> usize {
        32
    }

    fn provider_id(&self) -> &str {
        "failing-after"
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failure_then_resume_leaves_no_duplicates() {
    let demo = Demo::new();
    let mut config = demo.config();
    config.embedding.concurrency = 1;
    config.embedding.retry.initial_backoff_ms = 1;
    config.embedding.retry.max_backoff_ms = 1;
    let cancel = CancellationToken::new();
    let failing = ResolvedEmbedder::custom(
        Arc::new(FailingAfter {
            ok_calls: AtomicUsize::new(3),
        }),
        &config.embedding,
    );
    let failed = demo
        .pipeline(config.clone())
        .with_embedder(failing)
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("simulated provider outage")
    );
    let partial = stored(&demo.lance_dir()).await;
    assert!(!partial.is_empty(), "some groups should have committed");
    assert!((partial.len() as u64) < failed.counts.new_records * 3);
    let partial_sources: BTreeSet<String> = partial.iter().map(|r| r.source_id.clone()).collect();
    assert_eq!(
        partial_sources.len() as u64,
        failed.counts.records_processed
    );

    let resumed = demo
        .pipeline(config.clone())
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(resumed.status, RunStatus::Completed, "{:?}", resumed.error);
    assert_eq!(
        resumed.resumed_from_run.as_deref(),
        Some(failed.run_id.as_str())
    );
    assert_eq!(resumed.run_id, failed.run_id);
    assert_eq!(resumed.counts.unchanged, failed.counts.records_processed);
    let complete = stored(&demo.lance_dir()).await;
    assert_no_duplicates(&complete);
    assert_eq!(
        complete
            .iter()
            .map(|r| &r.source_id)
            .collect::<BTreeSet<_>>()
            .len(),
        TICKETS
    );

    // A clean ingestion of the same data yields exactly the same chunk set.
    let clean = Demo::new();
    clean
        .pipeline(clean.config())
        .run(write(), &cancel)
        .await
        .unwrap();
    let reference = stored(&clean.lance_dir()).await;
    let keys = |rows: &[StoredChunk]| {
        rows.iter()
            .map(|r| (r.source_id.clone(), r.ordinal, r.content_hash.clone()))
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(keys(&complete), keys(&reference));
    assert_eq!(complete.len(), reference.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn gates_refuse_secrets_paid_calls_and_production_writes() {
    let demo = Demo::new();
    let cancel = CancellationToken::new();

    let mut secret = demo.config();
    if let SourceConfig::Relational { query, .. } = &mut secret.source {
        *query = "SELECT t.ticket_id, t.subject, t.body, c.api_token FROM tickets t JOIN customers c ON c.customer_id = t.customer_id".into();
    }
    secret.mapping.metadata_columns = vec!["api_token".into()];
    secret.mapping.timestamp_column = None;
    let error = demo
        .pipeline(secret.clone())
        .plan(&cancel)
        .await
        .unwrap_err();
    assert!(matches!(error, IngestionError::SecretColumnNotApproved(ref c) if c == "api_token"));
    secret.mapping.approved_secret_columns = vec!["api_token".into()];
    let approved = demo.pipeline(secret).plan(&cancel).await.unwrap();
    let column = approved
        .source
        .columns
        .iter()
        .find(|c| c.name == "api_token")
        .unwrap();
    assert!(column.secret_like && column.approved);

    let mut paid = demo.config();
    paid.embedding.cost.per_million_tokens = 0.13;
    let error = demo
        .pipeline(paid.clone())
        .run(write(), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(error, IngestionError::ApprovalRequired(_)));
    assert!(
        !demo.lance_dir().exists(),
        "no write before paid-call approval"
    );
    paid.embedding.budget.max_estimated_cost = Some(0.000_001);
    let options = RunOptions {
        approve_paid_calls: true,
        ..write()
    };
    let error = demo.pipeline(paid).run(options, &cancel).await.unwrap_err();
    assert!(matches!(error, IngestionError::BudgetExceeded(_)));

    let mut production = demo.config();
    production.target.isolation = TargetIsolation::Production;
    let error = demo
        .pipeline(production)
        .run(write(), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(error, IngestionError::ApprovalRequired(_)));

    let mut pdf = demo.config();
    pdf.source = SourceConfig::Documents {
        root: "docs".into(),
        extensions: vec!["pdf".into()],
        max_records: 10,
    };
    assert!(matches!(
        pdf.validate(),
        Err(IngestionError::Unavailable(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn retrieval_join_and_semantic_metadata_search() {
    let demo = Demo::new();
    let config = demo.config();
    let cancel = CancellationToken::new();
    let run = demo
        .pipeline(config.clone())
        .run(write(), &cancel)
        .await
        .unwrap();
    assert!(run.status.is_terminal_success());

    let adapter = LanceAdapter::open_embedded(demo.lance_dir()).await.unwrap();
    let mut request = SearchRequest::new(
        "support_chunks__test",
        "vector",
        fixture_vector("VPN tunnel drops every hour E-4012", 32),
    );
    request.k = 5;
    request.mode = SearchMode::Exact;
    request.projection = vec!["source_id".into(), "text".into()];
    let result = adapter.search(request, cancel.clone()).await.unwrap();
    let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
    let hits = batches.into_iter().next().unwrap();
    let top = hits
        .column_by_name("text")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0)
        .to_owned();
    assert!(top.contains("E-4012"), "{top}");

    let join = |identity: Option<String>, fields: Vec<String>, approve: bool| JoinRequest {
        hits: hits.clone(),
        hit_id_column: "source_id".into(),
        connection: ConnectionRef::SqliteFile {
            path: "support.sqlite".into(),
        },
        saved_profile: None,
        base_dir: &demo.dir,
        query: demo_data::OPERATIONAL_QUERY.into(),
        id_column: "ticket_id".into(),
        approved_fields: fields,
        approved_secret_columns: Vec::new(),
        max_rows_read: 10_000,
        dataset_source_identity: identity,
        approve_cross_connection: approve,
    };
    let fields: Vec<String> = demo_data::OPERATIONAL_FIELDS.map(str::to_owned).to_vec();
    let joined = join_with_operational(
        demo.queries.as_ref(),
        join(Some(run.source.identity.clone()), fields.clone(), false),
        &cancel,
    )
    .await
    .unwrap();
    let movement = &joined.movement;
    assert_eq!(movement.rows_read, TICKETS as u64);
    assert_eq!(movement.hits, hits.num_rows() as u64);
    assert_eq!(movement.hits_matched, hits.num_rows() as u64);
    assert_eq!(
        movement.read_only.database_mode,
        DatabaseReadOnlyMode::QueryOnlyPragma
    );
    assert!(movement.fields_read.contains(&"customer_name".to_owned()));
    let joined_rows: usize = joined.batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(joined_rows, hits.num_rows());
    assert!(
        joined.batches[0]
            .column_by_name("op_customer_name")
            .is_some()
    );

    let cross = join_with_operational(
        demo.queries.as_ref(),
        join(Some("saved:other-tenant".into()), fields.clone(), false),
        &cancel,
    )
    .await;
    assert!(matches!(cross, Err(IngestionError::ApprovalRequired(_))));
    let secret = join_with_operational(
        demo.queries.as_ref(),
        join(None, vec!["api_token".into()], false),
        &cancel,
    )
    .await;
    assert!(matches!(
        secret,
        Err(IngestionError::SecretColumnNotApproved(_))
    ));

    let entries: Vec<MetadataEntry> = demo_data::column_descriptions()
        .into_iter()
        .map(|(table, column, data_type, description)| MetadataEntry {
            table: table.into(),
            column: column.map(str::to_owned),
            data_type: Some(data_type.into()),
            description: description.into(),
        })
        .collect();
    let index = SemanticMetadataIndex::build(
        entries,
        ResolvedEmbedder::fixture(&config.embedding),
        config.embedding.clone(),
        Vec::new(),
        &cancel,
    )
    .await
    .unwrap();
    let hits = index
        .search("customer geographic region", 3, &cancel)
        .await
        .unwrap();
    assert_eq!(hits[0].entry.column.as_deref(), Some("region"));
    let credentials = index
        .search("api credential token", 18, &cancel)
        .await
        .unwrap();
    let token = credentials
        .iter()
        .find(|hit| hit.entry.column.as_deref() == Some("api_token"))
        .unwrap();
    assert!(token.secret_like && !token.approved);
    assert_eq!(
        demo.source_bytes(),
        std::fs::read(demo.dir.join("support.sqlite")).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_and_csv_sources_and_export() {
    let temp = tempfile::tempdir().unwrap();
    let docs = temp.path().join("docs");
    std::fs::create_dir_all(docs.join("guides")).unwrap();
    std::fs::write(
        docs.join("guides/setup.md"),
        "# Setup\nInstall the agent.\n## Network\nOpen port 8443.\n",
    )
    .unwrap();
    std::fs::write(docs.join("notes.txt"), "Plain notes about billing.").unwrap();
    std::fs::write(docs.join("manual.pdf"), b"%PDF-1.4").unwrap();
    std::fs::write(
        temp.path().join("faq.csv"),
        "id,question,answer\n1,How do I reset?,Hold the button.\n2,Where are logs?,In the admin page.\n",
    )
    .unwrap();
    let base = demo_config_for(temp.path());
    let cancel = CancellationToken::new();

    let mut documents = base.clone();
    documents.source = SourceConfig::Documents {
        root: "docs".into(),
        extensions: vec!["md".into(), "txt".into()],
        max_records: 100,
    };
    documents.mapping = FieldMapping::default();
    let run = IngestionPipeline::new(documents.clone(), temp.path())
        .unwrap()
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);
    assert_eq!(run.counts.new_records, 2, "the PDF is not read");
    let snapshot = read_source(
        &documents,
        temp.path(),
        &SourceEnvironment::default(),
        &cancel,
    )
    .await
    .unwrap();
    let ids: Vec<&str> = snapshot
        .records
        .iter()
        .map(|r| r.source_id.as_str())
        .collect();
    assert_eq!(ids, ["guides/setup.md", "notes.txt"]);
    assert!(snapshot.records[0].source_timestamp.is_some());

    let mut csv = base.clone();
    csv.source = SourceConfig::File {
        root: ".".into(),
        path: "faq.csv".into(),
        format: FileFormat::Csv,
        max_records: 100,
    };
    csv.mapping = FieldMapping {
        id_column: "id".into(),
        text_columns: vec!["question".into(), "answer".into()],
        ..FieldMapping::default()
    };
    let snapshot = read_source(&csv, temp.path(), &SourceEnvironment::default(), &cancel)
        .await
        .unwrap();
    assert_eq!(snapshot.records.len(), 2);
    assert_eq!(snapshot.records[0].source_id, "1");
    assert!(snapshot.records[1].text.contains("admin page"));

    let export = export_pipeline(&csv);
    let round_trip = PipelineConfig::from_json(&export.config_json).unwrap();
    assert_eq!(round_trip, csv);
    for forbidden in ["password", "api_key", "secret\":"] {
        assert!(!export.config_json.to_ascii_lowercase().contains(forbidden));
    }
    assert!(export.shell_example.contains("sqlly-cli ingest"));
}

fn demo_config_for(dir: &Path) -> PipelineConfig {
    let _ = dir;
    PipelineConfig::from_json(&demo_data::pipeline_config_json("unused.sqlite", "lance")).unwrap()
}

#[test]
fn chunk_previews_compare_strategies_without_a_default_size() {
    let text = "# Report\nError E-4012 on the router.\n## Steps\nRestarted twice.\n## Resolution\nUpdate firmware.";
    let previews = compare_strategies(
        text,
        &[
            ChunkingConfig::FixedChars {
                max_chars: 30,
                overlap_chars: 5,
            },
            ChunkingConfig::FixedTokens {
                max_tokens: 4,
                overlap_tokens: 1,
            },
            ChunkingConfig::HeadingAware {
                max_tokens: 20,
                overlap_tokens: 0,
            },
        ],
        &TokenizerConfig::Whitespace,
        Some(3),
    );
    assert_eq!(previews.len(), 3);
    assert_eq!(previews[2].chunks.len(), 3);
    assert!(previews.iter().all(|p| !p.truncation_warnings.is_empty()));
    let missing_chunking = r#"{"schema_version":1,"name":"x","source":{"kind":"documents","root":"d"},"tokenizer":{"kind":"whitespace"},"embedding":{"provider":"fixture","model":"m","dimensions":8,"batch_size":4},"target":{"path":"t","table":"t"}}"#;
    assert!(PipelineConfig::from_json(missing_chunking).is_err());
}

/// The vector column records which model produced it, so search tools can
/// embed a typed question with the same model; a rerun with another model is
/// refused instead of mixing vector spaces in one column.
#[tokio::test(flavor = "multi_thread")]
async fn vector_column_records_the_embedding_model() {
    let demo = Demo::new();
    let mut config = demo.config();
    config.embedding.provider = ProviderKind::Ollama;
    config.embedding.model = "nomic-embed-text".into();
    config.embedding.revision = "v1.5".into();
    let embedder = |config: &PipelineConfig| {
        ResolvedEmbedder::custom(
            Arc::new(FixtureEmbeddingProvider::new(config.embedding.dimensions)),
            &config.embedding,
        )
    };
    let cancel = CancellationToken::new();
    let run = demo
        .pipeline(config.clone())
        .with_embedder(embedder(&config))
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);

    let adapter = LanceAdapter::open_embedded(&demo.lance_dir())
        .await
        .unwrap();
    let schema = adapter
        .schema("support_chunks__test", None, &cancel)
        .await
        .unwrap()
        .arrow_schema;
    let metadata = schema.field_with_name("vector").unwrap().metadata();
    let get = |key: &str| metadata.get(key).map(String::as_str);
    assert_eq!(get("embedding.provider"), Some("ollama:nomic-embed-text"));
    assert_eq!(get("embedding.model"), Some("nomic-embed-text"));
    assert_eq!(get("embedding.revision"), Some("v1.5"));
    let dimensions = config.embedding.dimensions.to_string();
    assert_eq!(get("embedding.dimensions"), Some(dimensions.as_str()));

    demo.apply_update();
    let mut other = config.clone();
    other.embedding.model = "mxbai-embed-large".into();
    let refused = demo
        .pipeline(other.clone())
        .with_embedder(embedder(&other))
        .run(write(), &cancel)
        .await
        .unwrap();
    assert_eq!(refused.status, RunStatus::Failed);
    let error = refused.error.as_deref().unwrap();
    assert!(
        error.contains("embedding.model = nomic-embed-text") && error.contains("mxbai-embed-large"),
        "{error}"
    );
}
