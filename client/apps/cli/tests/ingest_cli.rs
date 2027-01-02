//! `sqlly-cli ingest` honors the global `--json` flag: the run summary (or
//! the failure) comes back in the CLI's envelope, like every other command.

mod own_audit_folder;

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

#[test]
fn watch_mode_runs_bounded_cycles_and_skips_unchanged_sources() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());
    let ckpt = dir.path().join("watch-checkpoint.json");
    let output = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--write",
            "--watch",
            "--interval",
            "0",
            "--max-cycles",
            "2",
            "--checkpoint",
            ckpt.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["data"]["cycles_completed"], 2, "{value}");
    assert!(ckpt.is_file(), "checkpoint file should be created");

    let cycles = value["data"]["cycles"].as_array().unwrap();
    assert_eq!(cycles.len(), 2);
    // Cycle 1: ingests both documents.
    assert_eq!(cycles[0]["cycle"], 1);
    assert_eq!(cycles[0]["status"], "completed", "{value}");
    assert_eq!(cycles[0]["processed"], 2);
    assert_eq!(cycles[0]["skipped_unchanged"], 0);
    assert_eq!(cycles[0]["run"]["counts"]["chunks_written"], 2);
    // Cycle 2: nothing changed, skips both as NoOp.
    assert_eq!(cycles[1]["cycle"], 2);
    assert_eq!(cycles[1]["status"], "no_op", "{value}");
    assert_eq!(cycles[1]["processed"], 0);
    assert_eq!(cycles[1]["skipped_unchanged"], 2);
    assert_eq!(cycles[1]["run"]["counts"]["chunks_written"], 0);
}

#[test]
fn watch_mode_without_json_prints_readable_summary() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());
    let output = ingest(
        dir.path(),
        &[
            "--config",
            config.to_str().unwrap(),
            "--write",
            "--watch",
            "--interval",
            "0",
            "--max-cycles",
            "1",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(stdout.contains("Watch completed 1 cycle(s)"), "{stdout}");
    assert!(stdout.contains("Cycle 1:"), "{stdout}");
}

#[test]
fn resume_with_checkpoint_skips_committed_and_ingests_newly_added_doc() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());
    let ckpt = dir.path().join("resume-ckpt.json");

    // First write run creates the checkpoint.
    let first = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--write",
            "--checkpoint",
            ckpt.to_str().unwrap(),
        ],
    );
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    let v1 = envelope(&first);
    assert_eq!(v1["ok"], true, "{v1}");
    assert_eq!(v1["data"]["status"], "completed", "{v1}");
    assert_eq!(v1["data"]["counts"]["chunks_written"], 2, "{v1}");

    // Second run with --resume skips both unchanged documents.
    let second = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--write",
            "--resume",
            "--checkpoint",
            ckpt.to_str().unwrap(),
        ],
    );
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    let v2 = envelope(&second);
    assert_eq!(v2["ok"], true, "{v2}");
    assert_eq!(v2["data"]["status"], "no_op", "{v2}");
    assert_eq!(v2["data"]["counts"]["skipped_unchanged"], 2, "{v2}");
    assert_eq!(v2["data"]["counts"]["chunks_written"], 0, "{v2}");

    // Add a 3rd document and resume: only the new document is embedded & written.
    std::fs::write(
        dir.path().join("docs").join("shipping.md"),
        "# Shipping\n\nOrders ship within two business days.\n",
    )
    .unwrap();
    let third = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--write",
            "--resume",
            "--checkpoint",
            ckpt.to_str().unwrap(),
        ],
    );
    assert_eq!(third.status.code(), Some(0), "{third:?}");
    let v3 = envelope(&third);
    assert_eq!(v3["ok"], true, "{v3}");
    assert_eq!(v3["data"]["status"], "completed", "{v3}");
    assert_eq!(v3["data"]["counts"]["skipped_unchanged"], 2, "{v3}");
    assert_eq!(v3["data"]["counts"]["sources_processed"], 1, "{v3}");
    assert_eq!(v3["data"]["counts"]["chunks_written"], 1, "{v3}");
}

#[test]
fn watch_rejects_zero_max_cycles_and_export_combination() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_pipeline(dir.path());

    let zero_cycles = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--watch",
            "--max-cycles",
            "0",
        ],
    );
    assert_eq!(zero_cycles.status.code(), Some(2), "{zero_cycles:?}");
    let v = envelope(&zero_cycles);
    assert_eq!(v["error"]["code"], "usage", "{v}");

    let out = dir.path().join("exp");
    let with_export = ingest(
        dir.path(),
        &[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--watch",
            "--export",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(with_export.status.code(), Some(2), "{with_export:?}");
    let v = envelope(&with_export);
    assert_eq!(v["error"]["code"], "usage", "{v}");
}
