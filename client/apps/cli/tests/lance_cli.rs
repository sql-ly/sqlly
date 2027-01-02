//! End-to-end integration tests for `sqlly-cli lance` (`hybrid`, `diagnose-miss`, and `sql` including `--parquet`).

mod own_audit_folder;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent, IndexBuildSpec};
use sqlly_lance::{
    CancellationToken, ExportOptions, LanceAdapter, ScanRequest, TransferFormat, export_batches,
};

struct LanceFixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    lance_dir: PathBuf,
    table: String,
    parquet_path: PathBuf,
    sample_chunk_id: String,
}

fn run_cli(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(args)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("APPDATA", home.join("appdata"))
        .env("SQLLY_LANCE_AUDIT_DIR", home.join("audit"))
        .output()
        .expect("run sqlly-cli")
}

fn parse_stdout_json(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "cli failed (code={:?})\nstdout: {stdout}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "stdout is not valid JSON ({error}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

async fn create_lance_fixture() -> LanceFixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let docs = dir.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(
        docs.join("refunds.md"),
        "# Refunds\n\nRefunds are processed within five business days of request.\n",
    )
    .unwrap();
    std::fs::write(
        docs.join("returns.md"),
        "# Returns\n\nReturns require an original purchase receipt and packaging.\n",
    )
    .unwrap();
    std::fs::write(
        docs.join("shipping.md"),
        "# Shipping\n\nExpress shipping delivers overnight across domestic regions.\n",
    )
    .unwrap();

    let config = dir.path().join("pipeline.json");
    std::fs::write(
        &config,
        r#"{
  "schema_version": 1,
  "name": "lance-cli-fixture",
  "source": { "kind": "documents", "root": "docs" },
  "chunking": { "strategy": "heading_aware", "max_tokens": 40, "overlap_tokens": 4 },
  "tokenizer": { "kind": "whitespace" },
  "embedding": { "provider": "fixture", "model": "fixture-v1", "dimensions": 8, "batch_size": 4 },
  "target": { "path": "lance", "table": "docs" }
}
"#,
    )
    .unwrap();

    let ingest_out = run_cli(
        &home,
        &[
            "--json",
            "ingest",
            "--config",
            config.to_str().unwrap(),
            "--write",
        ],
    );
    let ingest_json = parse_stdout_json(&ingest_out);
    assert_eq!(ingest_json["ok"], true);
    let table = ingest_json["data"]["target"]["table"]
        .as_str()
        .expect("ingested table name")
        .to_owned();
    let lance_dir = dir.path().join("lance");

    // Create a native FTS index on `text` so `lance hybrid` works end to end.
    let cancel = CancellationToken::new();
    let adapter = LanceAdapter::open_writable_embedded(&lance_dir, true)
        .await
        .expect("open writable lance dir");
    let preview = adapter
        .preview_catalog_action(
            CatalogIntent::CreateIndex {
                table: table.clone(),
                column: "text".to_owned(),
                name: None,
                spec: IndexBuildSpec::FullText,
            },
            &cancel,
        )
        .await
        .expect("preview FTS index");
    adapter
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
            &cancel,
        )
        .await
        .expect("commit FTS index");

    // Export a copy of the table to Parquet for `--parquet` cross-engine SQL joins.
    let scan = adapter
        .scan(ScanRequest::new(table.clone()), cancel.clone())
        .await
        .expect("scan table");
    let parquet_path = dir.path().join("external_docs.parquet");
    export_batches(
        dir.path(),
        &parquet_path,
        TransferFormat::Parquet,
        scan.schema,
        scan.stream,
        ExportOptions::default(),
        &cancel,
        |_| {},
    )
    .await
    .expect("export parquet");

    // Grab one real chunk_id via `lance sql --json`.
    let sql_out = run_cli(
        &home,
        &[
            "--json",
            "lance",
            "sql",
            lance_dir.to_str().unwrap(),
            "--query",
            &format!("SELECT chunk_id FROM {table} ORDER BY chunk_id"),
            "--limit",
            "1",
        ],
    );
    let rows = parse_stdout_json(&sql_out);
    let sample_chunk_id = rows
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|row| row.get("chunk_id"))
        .and_then(|v| v.as_str())
        .expect("sample chunk_id")
        .to_owned();

    LanceFixture {
        _dir: dir,
        home,
        lance_dir,
        table,
        parquet_path,
        sample_chunk_id,
    }
}

#[tokio::test]
async fn lance_hybrid_supports_rrf_and_linear_fusion_over_cli() {
    let fx = create_lance_fixture().await;
    let uri = fx.lance_dir.to_str().unwrap();
    let vec_arg = "[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]";

    let rrf_out = run_cli(
        &fx.home,
        &[
            "--json",
            "lance",
            "hybrid",
            uri,
            "--table",
            &fx.table,
            "--vector",
            vec_arg,
            "--query",
            "refunds",
            "--vector-column",
            "vector",
            "--text-column",
            "text",
            "--k",
            "3",
            "--rrf-k",
            "60",
            "--metric",
            "cosine",
        ],
    );
    let rrf_rows = parse_stdout_json(&rrf_out);
    let rrf_arr = rrf_rows.as_array().expect("JSON array of rows");
    assert!(!rrf_arr.is_empty(), "expected RRF hybrid hits");
    assert!(rrf_arr.len() <= 3);

    let linear_out = run_cli(
        &fx.home,
        &[
            "--json",
            "lance",
            "hybrid",
            uri,
            "--table",
            &fx.table,
            "--vector",
            vec_arg,
            "--query",
            "receipt",
            "--vector-column",
            "vector",
            "--text-column",
            "text",
            "--k",
            "3",
            "--fusion",
            "linear",
            "--vector-weight",
            "0.7",
            "--metric",
            "l2",
            "--filter",
            "chunk_ordinal >= 0",
        ],
    );
    let linear_rows = parse_stdout_json(&linear_out);
    let linear_arr = linear_rows.as_array().expect("JSON array of rows");
    assert!(!linear_arr.is_empty(), "expected linear hybrid hits");
    assert!(linear_arr.len() <= 3);
}

#[tokio::test]
async fn lance_diagnose_miss_reports_structured_diagnosis_over_cli() {
    let fx = create_lance_fixture().await;
    let uri = fx.lance_dir.to_str().unwrap();
    let vec_arg = "[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]";

    let out = run_cli(
        &fx.home,
        &[
            "--json",
            "lance",
            "diagnose-miss",
            uri,
            "--table",
            &fx.table,
            "--vector",
            vec_arg,
            "--vector-column",
            "vector",
            "--id-column",
            "chunk_id",
            "--expected-id",
            &fx.sample_chunk_id,
            "--k",
            "5",
            "--metric",
            "l2",
            "--filter",
            "chunk_ordinal = 9999",
        ],
    );
    let diagnosis = parse_stdout_json(&out);
    assert_eq!(diagnosis["table"], fx.table);
    assert_eq!(diagnosis["expected_id"], fx.sample_chunk_id);
    assert_eq!(diagnosis["id_column"], "chunk_id");
    assert!(
        diagnosis["checks"]
            .as_array()
            .is_some_and(|checks| !checks.is_empty()),
        "expected diagnostic checks in output: {diagnosis}"
    );
    assert!(
        diagnosis["verdict"].as_str().is_some_and(|v| !v.is_empty()),
        "expected non-empty verdict: {diagnosis}"
    );
}

#[tokio::test]
async fn lance_sql_joins_external_parquet_table_over_cli() {
    let fx = create_lance_fixture().await;
    let uri = fx.lance_dir.to_str().unwrap();
    let parquet_binding = format!("ext={}", fx.parquet_path.display());
    let query = format!(
        "SELECT l.chunk_id, e.source_id FROM {} l JOIN ext e ON l.chunk_id = e.chunk_id ORDER BY l.chunk_id",
        fx.table
    );

    let out = run_cli(
        &fx.home,
        &[
            "--json",
            "lance",
            "sql",
            uri,
            "--query",
            &query,
            "--limit",
            "2",
            "--parquet",
            &parquet_binding,
        ],
    );
    let rows = parse_stdout_json(&out);
    let arr = rows.as_array().expect("JSON array of joined rows");
    assert_eq!(arr.len(), 2, "expected --limit 2 to cap joined rows");
    assert!(arr[0].get("chunk_id").and_then(|v| v.as_str()).is_some());
    assert!(arr[0].get("source_id").and_then(|v| v.as_str()).is_some());
}
