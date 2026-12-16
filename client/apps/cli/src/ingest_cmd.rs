//! `sqlly-cli ingest`: run a Lance ingestion pipeline config headlessly.
//! Dry run by default; `--write` writes the configured (test by default)
//! table. Every approval the pipeline can ask for is an explicit flag.

use std::path::{Path, PathBuf};

use sqlly_services::Services;

use crate::agent::{CliError, Envelope, ErrorBody, ExitCode, emit, print_json};
use crate::fs_atomic::{
    MAX_JSON_FILE_BYTES, read_to_string_bounded, write_bytes_atomic,
    write_stdout_ignoring_broken_pipe,
};
use sqlly_services::ingestion::{
    ConnectionRef, IngestionError, IngestionPipeline, IngestionRun, PipelineConfig, RunOptions,
    RunStatus, SourceConfig, SourceEnvironment, export_pipeline,
};

pub struct IngestArgs {
    pub config: PathBuf,
    pub write: bool,
    pub allow_production_write: bool,
    pub approve_paid_calls: bool,
    pub approve_network: bool,
    pub export: Option<PathBuf>,
}

/// What a successful `ingest` call did.
enum Outcome {
    Exported(PathBuf),
    Ran(Box<IngestionRun>),
}

/// Exit codes follow the CLI convention: 0 ok, 1 error, 2 usage, 3 policy
/// refused. With `json` the result is the CLI's envelope on stdout
/// (`{"ok": …, "data": …, "error": …}`): the run summary as `data`, or the
/// export directory; without it a readable summary.
pub async fn run(args: IngestArgs, json: bool) -> anyhow::Result<i32> {
    Ok(report(execute(args).await, json))
}

fn report(result: Result<Outcome, CliError>, json: bool) -> i32 {
    match result {
        Ok(Outcome::Exported(dir)) => {
            let text = format!("Exported pipeline to {}", dir.display());
            emit(
                json,
                Some(text),
                Ok(serde_json::json!({ "exported_to": dir })),
            ) as i32
        }
        Ok(Outcome::Ran(run)) => {
            let (error_code, exit_code) = run_outcome_status(run.status);
            let succeeded = error_code.is_none();
            if json {
                let envelope = Envelope {
                    ok: succeeded,
                    data: Some(&*run),
                    error: error_code.map(|code| ErrorBody {
                        code,
                        message: run_failed_message(&run),
                        hint: None,
                    }),
                };
                print_json(&envelope);
            } else {
                print_summary(&run);
            }
            exit_code
        }
        Err(error) => emit(json, None, Err(error)) as i32,
    }
}

fn run_outcome_status(status: RunStatus) -> (Option<&'static str>, i32) {
    if status.is_terminal_success() || status == RunStatus::Planned {
        (None, ExitCode::Ok as i32)
    } else if status == RunStatus::Cancelled {
        (Some("cancelled"), ExitCode::Cancelled as i32)
    } else {
        (Some("ingestion"), ExitCode::Error as i32)
    }
}

fn run_status_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Planned => "planned",
        RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::CompletedWithWarnings => "completed_with_warnings",
        RunStatus::NoOp => "no_op",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

fn run_failed_message(run: &IngestionRun) -> String {
    let status = run_status_str(run.status);
    match &run.error {
        Some(error) => format!("the run ended {status}: {error}"),
        None => format!("the run ended {status}"),
    }
}

async fn execute(args: IngestArgs) -> Result<Outcome, CliError> {
    let text = read_to_string_bounded(&args.config, MAX_JSON_FILE_BYTES)
        .map_err(|error| CliError::io(format!("{error:#}")))?;
    let config =
        PipelineConfig::from_json(&text).map_err(|error| CliError::usage(error.to_string()))?;
    let base_dir = args
        .config
        .parent()
        .map(Path::to_path_buf)
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(dir) = &args.export {
        write_export(&config, dir).map_err(|error| CliError::io(format!("{error:#}")))?;
        return Ok(Outcome::Exported(dir.clone()));
    }
    let source_env = match &config.source {
        SourceConfig::Relational { connection, .. } => {
            let saved_profile = match connection {
                ConnectionRef::Saved { connection_id } => {
                    let store = crate::agent::connections::load_store(
                        &crate::agent::connections::store_path(),
                    )?;
                    Some(crate::agent::connections::resolve_connection(
                        &store,
                        connection_id,
                    )?)
                }
                ConnectionRef::SqliteFile { .. } => None,
            };
            let services = Services::new();
            SourceEnvironment {
                queries: Some(services.queries.clone()),
                saved_profile,
            }
        }
        SourceConfig::File { .. } | SourceConfig::Documents { .. } => SourceEnvironment::default(),
    };
    if args.write {
        sqlly_services::ingestion::install_write_audit_log(write_audit_path());
    }
    let pipeline = IngestionPipeline::new(config, base_dir)
        .map_err(ingestion_error)?
        .with_source_environment(source_env);
    let options = RunOptions {
        allow_target_write: args.write,
        allow_production_write: args.allow_production_write,
        approve_paid_calls: args.approve_paid_calls,
        approve_network: args.approve_network,
    };
    let cancel = sqlly_services::ingestion::CancellationToken::new();
    let run = pipeline
        .run(options, &cancel)
        .await
        .map_err(ingestion_error)?;
    Ok(Outcome::Ran(Box::new(run)))
}

fn ingestion_error(error: IngestionError) -> CliError {
    let message = error.to_string();
    match error {
        IngestionError::ApprovalRequired(_)
        | IngestionError::BudgetExceeded(_)
        | IngestionError::SecretColumnNotApproved(_) => CliError::policy(message, None),
        IngestionError::InvalidConfig(_) | IngestionError::Unavailable(_) => {
            CliError::usage(message)
        }
        _ => CliError::ingestion(message),
    }
}

fn format_summary(run: &IngestionRun) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let counts = &run.counts;
    let _ = writeln!(
        out,
        "Pipeline {} run {} — {:?}",
        run.pipeline_name, run.run_id, run.status
    );
    let _ = writeln!(
        out,
        "Source {} ({}): {} records read at {}{}",
        run.source.identity,
        run.source.kind,
        run.source.records,
        run.source.snapshot_time.to_rfc3339(),
        if run.source.truncated {
            ", cut off by max_records"
        } else {
            ""
        }
    );
    if let Some(read_only) = &run.source.read_only {
        let _ = writeln!(
            out,
            "Read-only: SELECT-only gate plus {:?} ({})",
            read_only.database_mode, read_only.engine
        );
    }
    let _ = writeln!(
        out,
        "Records: {} new, {} changed, {} unchanged, {} cleanup-only, {} orphaned ({} deleted), {} rejected",
        counts.new_records,
        counts.changed_records,
        counts.unchanged,
        counts.cleanup_only,
        counts.orphaned_records,
        counts.orphaned_deleted,
        counts.rejected_records
    );
    let _ = writeln!(
        out,
        "Chunks: {} written, {} deleted; embedding calls {} ({} retries)",
        counts.chunks_written,
        counts.chunks_deleted,
        counts.embedding_calls,
        counts.embedding_retries
    );
    if let Some(cost) = &run.cost_estimate {
        let _ = writeln!(
            out,
            "Estimate: {} tokens, {:.4} {} (configured price; estimate only)",
            cost.token_estimate, cost.estimated_cost, cost.currency
        );
    }
    if !run.truncation_warnings.is_empty() {
        let _ = writeln!(
            out,
            "{} chunks exceed the model input limit and may be truncated by the provider",
            run.truncation_warnings.len()
        );
    }
    let _ = writeln!(
        out,
        "Target {} table {} at version {}",
        run.target.path.display(),
        run.target.table,
        run.destination_version
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into())
    );
    for index in &run.indexes {
        let _ = writeln!(out, "Index on {}: {}", index.column, index.status);
    }
    for warning in &run.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    if run.status == RunStatus::Planned {
        let _ = writeln!(out, "Dry run: nothing was written. Pass --write to apply.");
    }
    out
}

fn print_summary(run: &IngestionRun) {
    let summary = format_summary(run);
    let _ = write_stdout_ignoring_broken_pipe(summary.as_bytes());
    if let Some(error) = &run.error {
        use std::io::Write as _;
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "error: {error}").and_then(|()| stderr.flush());
    }
}

fn write_export(config: &PipelineConfig, dir: &Path) -> anyhow::Result<()> {
    let export = export_pipeline(config);
    std::fs::create_dir_all(dir)?;
    write_bytes_atomic(
        &dir.join(&export.config_file_name),
        export.config_json.as_bytes(),
    )?;
    write_bytes_atomic(
        &dir.join("run-pipeline.sh"),
        export.shell_example.as_bytes(),
    )?;
    write_bytes_atomic(
        &dir.join("inspect_lineage.py"),
        export.python_example.as_bytes(),
    )?;
    let notes = export.notes.join("\n") + "\n";
    write_bytes_atomic(&dir.join("NOTES.txt"), notes.as_bytes())?;
    Ok(())
}

/// The app's Lance write audit trail: `<data dir>/SQLLY/lance/write-audit.jsonl`,
/// or `SQLLY_LANCE_AUDIT_DIR` when set.
fn write_audit_path() -> std::path::PathBuf {
    std::env::var_os("SQLLY_LANCE_AUDIT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            dirs::data_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("SQLLY")
                .join("lance")
        })
        .join("write-audit.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_outcome_status_maps_cancelled_failed_and_success_codes() {
        assert_eq!(run_outcome_status(RunStatus::Planned), (None, 0));
        assert_eq!(run_outcome_status(RunStatus::Completed), (None, 0));
        assert_eq!(
            run_outcome_status(RunStatus::CompletedWithWarnings),
            (None, 0)
        );
        assert_eq!(run_outcome_status(RunStatus::NoOp), (None, 0));
        assert_eq!(
            run_outcome_status(RunStatus::Cancelled),
            (Some("cancelled"), 130)
        );
        assert_eq!(
            run_outcome_status(RunStatus::Failed),
            (Some("ingestion"), 1)
        );
    }
}
