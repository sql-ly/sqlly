//! Spec §9.1 "every exported snippet runs": the generated Python retrieval snippets are
//! executed against a tiny LanceDB database built by the same interpreter.
//!
//! The interpreter is `$SQLLY_SNIPPET_PYTHON` when set, otherwise `python3`. When it cannot
//! `import lancedb, lance` the test prints why and passes without running anything, so CI
//! legs without the Python SDKs stay green.
//!
//! Generated Rust snippets are not compiled here: they need `lancedb` 0.42.1 and its whole
//! dependency graph in a fresh cargo project, which a test cannot resolve offline. Set
//! `SQLLY_RETRIEVAL_SNIPPET_DIR` when running tests/codegen.rs to write them out for a manual
//! `cargo check` (dependency lines: `RUST_DEPENDENCY_GUIDANCE`).
#![cfg(not(target_arch = "wasm32"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use sqlly_retrieval::codegen::{CodegenOutcome, RetrievalCodeLanguage, generate_retrieval_code};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, ExecutionMode,
    FilterSpec, FilterStage, FusionConfig, Modality, ModelId, ModelRef, ResolvedDataset,
    SearchInput, SearchIntent, SearchMode, VectorMetric, VectorNormalization,
};

/// Builds `chunks` (3-d `embedding`, `body` with a native FTS index, `tenant`, `note`) and
/// prints the resolved head version.
const FIXTURE: &str = r#"
import json, sys
import lancedb, pyarrow as pa
db = lancedb.connect(sys.argv[1])
vectors = [[1.0, 0.0, 0.0], [0.9, 0.1, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.5, 0.5, 0.0], [-1.0, 0.0, 0.0]]
bodies = ["lance columnar format", "vector search with lance", "parquet files", "hybrid retrieval", "lance and parquet", "unrelated text"]
schema = pa.schema([
    pa.field("id", pa.int64(), nullable=False),
    pa.field("tenant", pa.int64()),
    pa.field("note", pa.string()),
    pa.field("body", pa.string()),
    pa.field("embedding", pa.list_(pa.float32(), 3)),
])
table = db.create_table("chunks", pa.table({
    "id": list(range(6)),
    "tenant": [7, 7, 7, 8, 7, 7],
    "note": ["quoted", "quoted", "other", "quoted", "quoted", "quoted"],
    "body": bodies,
    "embedding": vectors,
}, schema=schema))
table.create_fts_index("body")
print(json.dumps({"version": table.version}))
"#;

fn python() -> Option<String> {
    let python = std::env::var("SQLLY_SNIPPET_PYTHON").unwrap_or_else(|_| "python3".to_owned());
    match Command::new(&python)
        .args(["-c", "import lancedb, lance"])
        .output()
    {
        Ok(output) if output.status.success() => Some(python),
        Ok(output) => {
            eprintln!(
                "SKIPPED: `{python} -c \"import lancedb, lance\"` failed ({}); set SQLLY_SNIPPET_PYTHON to an interpreter with lancedb==0.42.1 and pylance==15.0.0 to run exported snippets",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            None
        }
        Err(error) => {
            eprintln!(
                "SKIPPED: could not start `{python}` ({error}); set SQLLY_SNIPPET_PYTHON to run exported snippets"
            );
            None
        }
    }
}

fn run(python: &str, script: &Path, args: &[&Path], database: Option<&Path>) -> String {
    let mut command = Command::new(python);
    command.arg("-I").arg(script).args(args);
    if let Some(database) = database {
        command.env("SQLLY_LANCEDB_URI", database);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{} failed:\n--- stderr ---\n{}\n--- script ---\n{}",
        script.display(),
        String::from_utf8_lossy(&output.stderr),
        std::fs::read_to_string(script)
            .unwrap_or_default()
            .replace("\r\n", "\n")
    );
    String::from_utf8(output.stdout).unwrap()
}

fn model() -> ModelRef {
    ModelRef::new(
        ModelId::from("model-a"),
        "test-provider",
        "embedding-model-a",
        "revision-1",
        Modality::Text,
        3,
        VectorNormalization::None,
        EmbeddingSpaceId::from("space-a"),
    )
}

fn dataset() -> DatasetRef {
    DatasetRef::new(
        DatasetId::from("dataset"),
        "local-connection".into(),
        "chunks",
        DatasetSelector::Head,
    )
}

fn resolved(version: u64) -> ResolvedDataset {
    ResolvedDataset::new(DatasetId::from("dataset"), version)
        .with_corpus("embedding", CorpusEmbeddingRef::new(model(), "corpus-v1"))
}

fn tenant_filter(stage: FilterStage) -> FilterSpec {
    FilterSpec {
        expression: "tenant = 7 AND note = 'quoted'".into(),
        stage,
    }
}

fn vector_intent(
    execution: ExecutionMode,
    metric: VectorMetric,
    stage: FilterStage,
) -> SearchIntent {
    let mut intent = SearchIntent::raw_vector(
        dataset(),
        model(),
        "embedding",
        metric,
        vec![1.0, 0.0, 0.0],
        3,
    );
    intent.execution = execution;
    intent.filters.push(tenant_filter(stage));
    intent
}

fn intents() -> Vec<(&'static str, SearchIntent)> {
    let mut full_text = SearchIntent::full_text(dataset(), "lance", 3);
    full_text.fts_fields.push("body".into());
    let mut hybrid = SearchIntent::new(
        dataset(),
        SearchMode::Hybrid,
        SearchInput::Hybrid {
            text: "lance".into(),
            vector: Some(vec![1.0, 0.0, 0.0]),
        },
        3,
    );
    hybrid.model = Some(model());
    hybrid.vector_field = Some("embedding".into());
    hybrid.metric = Some(VectorMetric::Euclidean);
    hybrid.fts_fields.push("body".into());
    hybrid.fusion = Some(FusionConfig::ReciprocalRankFusion { rank_constant: 60 });
    vec![
        (
            "raw_exact_l2_prefilter",
            vector_intent(
                ExecutionMode::Exact,
                VectorMetric::Euclidean,
                FilterStage::PreFilter,
            ),
        ),
        (
            "raw_ann_cosine_postfilter",
            vector_intent(
                ExecutionMode::Approximate,
                VectorMetric::Cosine,
                FilterStage::PostFilter,
            ),
        ),
        (
            "raw_exact_dot",
            vector_intent(
                ExecutionMode::Exact,
                VectorMetric::DotProduct,
                FilterStage::PreFilter,
            ),
        ),
        ("full_text", full_text),
        ("hybrid_rrf", hybrid),
    ]
}

/// With `SQLLY_SNIPPET_RUST_DIR` set, writes every generated Rust snippet there as
/// `{name}.rs` so it can be dropped into `src/bin/` of a scratch cargo project and checked.
#[test]
fn rust_snippets_can_be_written_for_manual_compile_checks() {
    let Some(root) = std::env::var_os("SQLLY_SNIPPET_RUST_DIR") else {
        return;
    };
    let root = PathBuf::from(root);
    std::fs::create_dir_all(&root).unwrap();
    for (name, intent) in intents() {
        if let CodegenOutcome::Generated(generated) =
            generate_retrieval_code(RetrievalCodeLanguage::Rust, &intent, &resolved(2)).unwrap()
        {
            std::fs::write(root.join(format!("{name}.rs")), generated.code).unwrap();
        }
    }
}

#[test]
fn every_generated_python_retrieval_snippet_runs_against_a_local_database() {
    let Some(python) = python() else {
        return;
    };
    let temp = tempfile_dir();
    let database = temp.join("db");
    let fixture = temp.join("fixture.py");
    std::fs::write(&fixture, FIXTURE).unwrap();
    let setup: Value =
        serde_json::from_str(run(&python, &fixture, &[&database], None).trim()).unwrap();
    let version = setup["version"].as_u64().unwrap();

    for (name, intent) in intents() {
        let generated = match generate_retrieval_code(
            RetrievalCodeLanguage::Python,
            &intent,
            &resolved(version),
        )
        .unwrap()
        {
            CodegenOutcome::Generated(generated) => generated,
            CodegenOutcome::Unsupported(unsupported) => {
                panic!("{name}: unexpected unsupported export: {unsupported:?}")
            }
        };
        let script = temp.join(format!("{name}.py"));
        std::fs::write(&script, &generated.code).unwrap();
        let stdout = run(&python, &script, &[], Some(&database));
        let rows: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|error| panic!("{name}: output is not JSON ({error}): {stdout}"));
        let rows = rows.as_array().unwrap();
        assert!(!rows.is_empty(), "{name}: no rows");
        assert!(rows.len() <= 3, "{name}: more than top K rows");
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(
                row["rank"].as_u64(),
                Some(index as u64 + 1),
                "{name}: {row}"
            );
            assert!(row["_rowid"].is_u64(), "{name}: {row}");
        }
        if name.starts_with("raw_exact_l2") {
            // Nearest to [1,0,0] among tenant 7 / quoted rows is id 0 (row 0 of one fragment).
            assert_eq!(rows[0]["_rowid"].as_u64(), Some(0), "{name}: {rows:?}");
        }
    }
    std::fs::remove_dir_all(&temp).ok();
}

fn tempfile_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sqlly-retrieval-snippets-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
