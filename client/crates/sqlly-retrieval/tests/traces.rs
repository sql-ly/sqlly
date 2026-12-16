use std::path::PathBuf;

use sqlly_retrieval::trace::{
    ChunkFate, DropReason, FindingBasis, RagTrace, StageRecord, TraceFindingKind,
    TraceImportLimits, TraceRepro, TraceStage, analyze_rag_trace, import_rag_traces_jsonl,
    import_rag_traces_jsonl_reader, trace_detective_seeds, trace_judged_query, trace_repro,
};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, JudgmentSource,
    Modality, ModelId, ModelRef, RecordId, ResolvedDataset, SearchIntent, VectorMetric,
    VectorNormalization,
};

fn fixture_text() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/lance-studio/traces/context-budget-drop.jsonl");
    std::fs::read_to_string(path).unwrap()
}

fn fixture() -> Vec<RagTrace> {
    import_rag_traces_jsonl(&fixture_text(), &TraceImportLimits::default()).unwrap()
}

fn fixture_trace(id: &str) -> RagTrace {
    fixture()
        .into_iter()
        .find(|trace| trace.trace_id.as_str() == id)
        .unwrap()
}

#[test]
fn context_budget_drop_names_the_stage_where_the_answer_chunk_disappeared() {
    let trace = fixture_trace("acme-e417-budget-drop");
    let analysis = analyze_rag_trace(&trace);

    let answer = analysis.lineage_for("chunk-00042").unwrap();
    assert!(answer.expected);
    assert_eq!(answer.retrieval_rank, Some(2));
    assert!(answer.context_positions.is_empty());
    assert_eq!(
        answer.fate,
        ChunkFate::LostAt {
            stage: TraceStage::Context,
            reason: Some(DropReason::TokenBudget)
        }
    );
    assert_eq!(analysis.failing_stage(), Some(TraceStage::Context));

    let missing: Vec<_> = analysis
        .findings_of(TraceFindingKind::MissingExpectedChunk)
        .collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].stage, Some(TraceStage::Context));
    let truncation: Vec<_> = analysis
        .findings_of(TraceFindingKind::TruncationDrop)
        .collect();
    assert_eq!(truncation.len(), 1);
    assert_eq!(truncation[0].basis, FindingBasis::Recorded);

    // Retrieval succeeded: the chunk that was sent and cited is marked cited,
    // and nothing claims the model relied on it.
    assert_eq!(
        analysis.lineage_for("chunk-00101").unwrap().fate,
        ChunkFate::SentToModel { cited: Some(true) }
    );
    assert_eq!(
        analysis.lineage_for("chunk-00102").unwrap().fate,
        ChunkFate::SentToModel { cited: Some(false) }
    );
    let unverifiable: Vec<_> = analysis
        .findings_of(TraceFindingKind::UnverifiableCitation)
        .collect();
    assert_eq!(unverifiable.len(), 2, "{unverifiable:#?}");
    assert!(
        unverifiable
            .iter()
            .any(|finding| finding.chunk_id == Some(RecordId::from("chunk-00999")))
    );
    assert!(
        unverifiable
            .iter()
            .any(|finding| finding.chunk_id.is_none())
    );
}

#[test]
fn absent_stages_are_not_traced_while_empty_stages_are_empty() {
    let trace = fixture_trace("acme-e417-empty-retrieval");
    let analysis = analyze_rag_trace(&trace);
    assert_eq!(analysis.stages[&TraceStage::Retrieval], StageRecord::Empty);
    assert_eq!(analysis.stages[&TraceStage::Rerank], StageRecord::NotTraced);
    assert_eq!(
        analysis.stages[&TraceStage::Context],
        StageRecord::NotTraced
    );
    assert_eq!(analysis.stages[&TraceStage::Answer], StageRecord::NotTraced);
    assert_eq!(
        analysis.lineage_for("chunk-00042").unwrap().fate,
        ChunkFate::NotRetrieved
    );
    assert_eq!(analysis.failing_stage(), Some(TraceStage::Retrieval));

    // A context that is traced but empty is a different, explicit state.
    let mut empty_context = fixture_text()
        .lines()
        .nth(1)
        .unwrap()
        .replace("\"context\":null", "\"context\":{\"chunks\":[]}");
    empty_context.push('\n');
    let parsed = import_rag_traces_jsonl(&empty_context, &TraceImportLimits::default()).unwrap();
    let analysis = analyze_rag_trace(&parsed[0]);
    assert_eq!(analysis.stages[&TraceStage::Context], StageRecord::Empty);
}

#[test]
fn duplicated_context_and_rerank_losses_are_reported() {
    let analysis = analyze_rag_trace(&fixture_trace("acme-duplicated-context"));
    let duplicates: Vec<_> = analysis
        .findings_of(TraceFindingKind::DuplicatedContext)
        .collect();
    assert_eq!(duplicates.len(), 2, "{duplicates:#?}");
    assert_eq!(
        analysis
            .lineage_for("chunk-00201")
            .unwrap()
            .context_positions,
        [1, 3]
    );
    assert_eq!(
        analysis.lineage_for("chunk-00202").unwrap().fate,
        ChunkFate::LostAt {
            stage: TraceStage::Rerank,
            reason: None
        }
    );
    assert_eq!(analysis.stages[&TraceStage::Answer], StageRecord::Empty);
}

#[test]
fn import_rejects_misspelled_stages_bad_lines_and_duplicates_atomically() {
    let limits = TraceImportLimits::default();
    let text = fixture_text();
    let misspelled = text.replacen("\"retrieval\"", "\"retreival\"", 1);
    let error = import_rag_traces_jsonl(&misspelled, &limits).unwrap_err();
    assert!(error.to_string().contains("trace line 1"), "{error}");

    let duplicated = format!("{text}{}\n", text.lines().next().unwrap());
    let error = import_rag_traces_jsonl(&duplicated, &limits).unwrap_err();
    assert!(error.to_string().contains("duplicate trace_id"), "{error}");

    let crlf = text.replace('\n', "\r\n");
    assert_eq!(import_rag_traces_jsonl(&crlf, &limits).unwrap().len(), 3);

    let tight = TraceImportLimits {
        max_chunks_per_stage: 2,
        ..limits
    };
    assert!(import_rag_traces_jsonl(&text, &tight).is_err());

    let no_query = text.lines().nth(2).unwrap().replace(
        "\"text\":\"Reset a locked admin account\"",
        "\"text\":\" \"",
    );
    assert!(import_rag_traces_jsonl(&no_query, &limits).is_err());
}

#[test]
fn redaction_replaces_query_text_with_its_fingerprint() {
    let trace = fixture_trace("acme-e417-budget-drop");
    let redacted = trace.redacted();
    assert_eq!(redacted.query.text, None);
    assert_eq!(
        redacted.query.text_sha256,
        fixture_trace("acme-e417-empty-retrieval").query.text_sha256
    );
    let json = serde_json::to_string(&redacted).unwrap();
    assert!(!json.contains("billing sync"));
    redacted.validate(&TraceImportLimits::default()).unwrap();
}

#[test]
fn a_recorded_query_vector_imports_and_redaction_leaves_it_out() {
    let limits = TraceImportLimits::default();
    let line = fixture_text().lines().next().unwrap().replacen(
        "\"query_id\":\"q-e417\"",
        "\"query_id\":\"q-e417\",\"vector\":[0.5,-1.0,2.0]",
        1,
    );
    let trace = import_rag_traces_jsonl(&line, &limits).unwrap().remove(0);
    assert_eq!(trace.query.vector, Some(vec![0.5, -1.0, 2.0]));
    let redacted = trace.redacted();
    assert_eq!(redacted.query.vector, None);
    assert!(
        !serde_json::to_string(&redacted)
            .unwrap()
            .contains("\"vector\":[")
    );

    let empty = line.replace("[0.5,-1.0,2.0]", "[]");
    assert!(import_rag_traces_jsonl(&empty, &limits).is_err());

    // Blank query.text must not overwrite an existing valid text_sha256 during redaction.
    let mut blank_with_hash = trace.redacted();
    let expected_hash = blank_with_hash.query.text_sha256.clone();
    blank_with_hash.query.text = Some("   ".into());
    let re_redacted = blank_with_hash.redacted();
    assert_eq!(re_redacted.query.text, None);
    assert_eq!(re_redacted.query.text_sha256, expected_hash);
}

#[test]
fn streaming_trace_reader_strips_bom_and_stops_immediately_at_byte_limit() {
    use std::io::{BufReader, Cursor, Read};

    let text = fixture_text();
    let with_bom = format!("\u{feff}{text}");
    let limits = TraceImportLimits::default();
    let traces = import_rag_traces_jsonl_reader(Cursor::new(with_bom.as_bytes()), &limits).unwrap();
    assert_eq!(traces.len(), 3);

    struct InfiniteReader(usize);
    impl Read for InfiniteReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'x');
            self.0 += buf.len();
            Ok(buf.len())
        }
    }
    let tight = TraceImportLimits {
        max_bytes: 64,
        ..limits
    };
    let mut reader = BufReader::with_capacity(32, InfiniteReader(0));
    let error = import_rag_traces_jsonl_reader(&mut reader, &tight).unwrap_err();
    assert!(error.to_string().contains("byte limit"), "{error}");
    assert!(
        reader.get_ref().0 <= 128,
        "reader should stop at max_bytes, read {} bytes",
        reader.get_ref().0
    );
}

#[test]
fn trace_judged_query_deduplicates_expected_chunk_ids() {
    let mut trace = fixture_trace("acme-e417-budget-drop");
    trace.expected_chunk_ids = Some(vec![
        RecordId::from("chunk-00042"),
        RecordId::from("chunk-00042"),
    ]);
    let query = trace_judged_query(&trace).unwrap();
    assert_eq!(query.required.len(), 1);
    assert_eq!(query.judgments.len(), 1);
}

#[test]
fn repro_judged_query_and_detective_seed_hand_off_the_failure() {
    let trace = fixture_trace("acme-e417-budget-drop");
    let analysis = analyze_rag_trace(&trace);

    let repro = trace_repro(&trace, &analysis);
    assert_eq!(repro.failing_stage.as_deref(), Some("context"));
    assert_eq!(repro.expected_chunk_ids, [RecordId::from("chunk-00042")]);
    assert_eq!(repro.observed.sent_to_model.as_ref().unwrap().len(), 2);
    assert_eq!(repro.replay.replayable, ["retrieval"]);
    assert!(repro.replay.not_replayed.contains_key("answer"));
    let restored = TraceRepro::from_json(&repro.to_json_pretty().unwrap()).unwrap();
    assert_eq!(restored, repro);

    let query = trace_judged_query(&trace).unwrap();
    assert_eq!(query.id.as_str(), "q-e417");
    assert_eq!(query.evaluation_k, 3);
    assert_eq!(query.required[0].record_id.as_str(), "chunk-00042");
    let judgment = &query.judgments[&RecordId::from("chunk-00042")];
    assert_eq!(judgment.source, JudgmentSource::Imported);
    // A redacted trace cannot become a replayable query.
    assert!(trace_judged_query(&trace.redacted()).is_err());

    let seeds = trace_detective_seeds(&trace, &analysis);
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0].target.as_str(), "chunk-00042");
    let model = ModelRef::new(
        ModelId::from("model"),
        "fixture",
        "fixture-model",
        "v1",
        Modality::Text,
        2,
        VectorNormalization::None,
        EmbeddingSpaceId::from("space"),
    );
    let dataset = DatasetRef::new(
        DatasetId::from("acme-support-kb"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(22),
    );
    let config = SearchIntent::raw_vector(
        dataset,
        model.clone(),
        "embedding",
        VectorMetric::Cosine,
        vec![1.0, 0.0],
        3,
    );
    let resolved = ResolvedDataset::new(DatasetId::from("acme-support-kb"), 22)
        .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus"));
    let case = seeds[0]
        .detective_case(config.clone(), resolved.clone(), "chunk_id")
        .unwrap();
    assert_eq!(case.original_run().outcome().observed_hits().len(), 3);
    assert_eq!(case.target().record_id.as_str(), "chunk-00042");

    let mut wrong_version = resolved;
    wrong_version.version = 23;
    let mut config_23 = config;
    config_23.dataset.selector = DatasetSelector::Version(23);
    assert!(
        seeds[0]
            .detective_case(config_23, wrong_version, "chunk_id")
            .is_err()
    );
}
