//! `sqlly-cli ingest` honors the global `--json` flag: the run summary (or
//! the failure) comes back in the CLI's envelope, like every other command.

use std::path::Path;
use std::process::{Command, Output};

/// A two-document pipeline with the offline fixture embedder, so a dry run
/// needs no network, model or database.
fn write_pipeline(dir: &Path) -> std::path::PathBuf {
    let docs = dir.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(
        docs.join("refunds.md"),
        "# Refunds\n\nRefunds take five days.\n",
    )
    .unwrap();
    std::fs::write(
        docs.join("returns.md"),
        "# Returns\n\nReturns need a receipt.\n",
    )
    .unwrap();
    let config = dir.join("pipeline.json");
    std::fs::write(
        &config,
        r#"{
  "schema_version": 1,
  "name": "cli-json-docs",
  "source": { "kind": "documents", "root": "docs" },
  "chunking": { "strategy": "heading_aware", "max_tokens": 40, "overlap_tokens": 4 },
  "tokenizer": { "kind": "whitespace" },
  "embedding": { "provider": "fixture", "model": "m", "dimensions": 8, "batch_size": 4 },
  "target": { "path": "lance", "table": "docs" }
}
"#,
    )
    .unwrap();
    config
}

fn ingest(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .arg("ingest")
        .args(args)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("APPDATA", home.join("appdata"))
        .output()
        .expect("run sqlly-cli")
}

fn envelope(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON envelope ({error}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn a_json_dry_run_prints_the_run_summary_in_the_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());
    let output = ingest(
        dir.path(),
        &["--json", "--config", config.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["data"]["status"], "planned", "{value}");
    assert_eq!(value["data"]["pipeline_name"], "cli-json-docs", "{value}");
    assert!(value["data"]["counts"].is_object(), "{value}");
    // The readable summary is not printed alongside the envelope.
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Dry run: nothing was written"),
        "{output:?}"
    );
}

#[test]
fn without_json_the_dry_run_prints_the_readable_summary() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());
    let output = ingest(dir.path(), &["--config", config.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Dry run: nothing was written"), "{stdout}");
    assert!(serde_json::from_str::<serde_json::Value>(stdout.trim()).is_err());
}

#[test]
fn a_json_config_error_is_a_usage_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("broken.json");
    std::fs::write(&config, r#"{"schema_version": 1}"#).unwrap();
    let output = ingest(
        dir.path(),
        &["--json", "--config", config.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "usage", "{value}");
}

#[test]
fn a_json_export_reports_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());
    let out = dir.path().join("exported");
    let output = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--export",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(
        value["data"]["exported_to"].as_str().map(Path::new),
        Some(out.as_path()),
        "{value}"
    );
}
