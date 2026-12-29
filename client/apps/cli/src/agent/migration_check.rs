//! `sqlly-cli migration-check`: draft a plan, run it, render its report.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Subcommand;
use serde_json::json;
use sqlly_services::Services;
use sqlly_services::datacompare::proof::checkpoint::{Checkpoint, Earlier, Existing, Header};
use sqlly_services::datacompare::proof::doubt::{DoubtAbout, acceptances, connection_key};
use sqlly_services::datacompare::proof::plan::{Endpoint, Plan};
use sqlly_services::datacompare::proof::reader::{ReadError, Side};
use sqlly_services::datacompare::proof::report::{Outcome, Report};
use sqlly_services::datacompare::proof::run::{self, Progress};
use sqlly_services::datacompare::proof::{render, words};
use sqlly_services::mcp::rules::{FileRules, RulesSource as _};
use tokio_util::sync::CancellationToken;

use super::connections::{
    StoreFile, apply_database_override, effective_database, load_store, resolve_connection,
    store_path,
};
use super::{CliError, ExitCode, emit};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ReportFormat {
    Html,
    Text,
    Csv,
}

/// What a person can accept not to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Unverified {
    /// Whether Oracle redacts values for this login.
    Redaction,
    /// Whether a row security policy keeps rows from this login.
    RowFilters,
    /// Whether there are tables this login is not told about.
    MissingTables,
    /// Whether both connections lead to different databases.
    Identity,
    /// Whether data changed during the check; it is then read only once.
    Changes,
}

impl Unverified {
    fn about(self) -> DoubtAbout {
        match self {
            Self::Redaction => DoubtAbout::Redaction,
            Self::RowFilters => DoubtAbout::RowFilters,
            Self::MissingTables => DoubtAbout::MissingTables,
            Self::Identity => DoubtAbout::Identity,
            Self::Changes => DoubtAbout::Changes,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum MigrationCheckAction {
    /// Match tables and columns of two databases by name and write a plan file to review and edit.
    Plan {
        /// Saved connection holding the original data.
        source: String,
        /// Saved connection holding the copy.
        target: String,
        /// Plan file to write.
        #[arg(long, short)]
        output: PathBuf,
        #[arg(long)]
        source_database: Option<String>,
        #[arg(long)]
        target_database: Option<String>,
        /// Source schema to include; repeat for more. All user schemas when absent.
        #[arg(long)]
        source_schema: Vec<String>,
        /// Target schema to include; repeat for more. All user schemas when absent.
        #[arg(long)]
        target_schema: Vec<String>,
        /// Accept that something could not be found out, on these very connections. The report says so next to the result. Repeat for more.
        #[arg(long, value_enum, value_name = "WHAT")]
        accept_unverified: Vec<Unverified>,
        /// Replace an existing plan file.
        #[arg(long)]
        force: bool,
    },
    /// Compare the data as the plan says. Only reads. Exit code: 0 all matched, 4 differences, 5 not everything proven, 130 stopped.
    Run {
        /// Plan file from `migration-check plan`.
        plan: PathBuf,
        /// Write the report as a printable web page.
        #[arg(long, value_name = "FILE")]
        html: Option<PathBuf>,
        /// Write the full report as JSON.
        #[arg(long, value_name = "FILE")]
        report_json: Option<PathBuf>,
        /// Write one line per table as CSV.
        #[arg(long, value_name = "FILE")]
        csv: Option<PathBuf>,
        /// Continue the interrupted run of this plan.
        #[arg(long, conflicts_with = "restart")]
        resume: bool,
        /// Discard the interrupted run of this plan and start again.
        #[arg(long)]
        restart: bool,
        /// Where progress is kept for --resume. Default: the plan file's name plus `.progress`.
        #[arg(long, value_name = "FILE")]
        progress_file: Option<PathBuf>,
        /// Do not keep progress; the run cannot be resumed.
        #[arg(long, conflicts_with_all = ["resume", "restart", "progress_file"])]
        no_progress_file: bool,
        /// Tables compared at the same time, instead of the plan's number.
        #[arg(long)]
        parallel: Option<usize>,
        /// Rows read per second from each side of each table, instead of the plan's number. Row counts and totals scan each table once without a limit.
        #[arg(long)]
        rows_per_second: Option<u64>,
        /// Accept that something could not be found out, on these very connections. The report says so next to the result. Repeat for more.
        #[arg(long, value_enum, value_name = "WHAT")]
        accept_unverified: Vec<Unverified>,
        /// Print nothing while running.
        #[arg(long, short)]
        quiet: bool,
    },
    /// Turn a JSON report into a web page, text or CSV.
    Report {
        /// JSON report from `migration-check run --report-json`.
        report: PathBuf,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
        /// File to write; standard output when absent.
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
}

pub async fn dispatch(action: &MigrationCheckAction, json: bool) -> ExitCode {
    match action {
        MigrationCheckAction::Plan {
            source,
            target,
            output,
            source_database,
            target_database,
            source_schema,
            target_schema,
            accept_unverified,
            force,
        } => {
            let result = draft(
                (source, source_database, source_schema),
                (target, target_database, target_schema),
                output,
                accept_unverified,
                *force,
            )
            .await;
            match result {
                Ok(plan) => {
                    let left_out = plan.source_left_out.len() + plan.target_left_out.len();
                    let text = format!(
                        "Wrote {}: {} tables to compare, {left_out} left out. Review it, then run: sqlly-cli migration-check run {}",
                        output.display(),
                        plan.tables.len(),
                        output.display()
                    );
                    emit(
                        json,
                        Some(text),
                        Ok(
                            json!({"plan": output, "tables": plan.tables.len(), "left_out": left_out}),
                        ),
                    )
                }
                Err(error) => emit(json, None, Err(error)),
            }
        }
        MigrationCheckAction::Run { .. } => match check(action, json).await {
            Ok(report) => {
                if json {
                    super::print_json(&json!({"ok": true, "data": report}));
                } else {
                    print!("{}", render::text(&report));
                }
                match report.outcome {
                    Outcome::Matched => ExitCode::Ok,
                    Outcome::Different => ExitCode::AssertionFailed,
                    Outcome::NotProven => ExitCode::NotProven,
                    Outcome::Cancelled => ExitCode::Cancelled,
                }
            }
            Err(error) => emit(json, None, Err(error)),
        },
        MigrationCheckAction::Report {
            report,
            format,
            output,
        } => {
            let result = load_report(report).and_then(|report| {
                let text = match format {
                    ReportFormat::Html => render::html(&report),
                    ReportFormat::Text => render::text(&report),
                    ReportFormat::Csv => render::csv(&report),
                };
                match output {
                    Some(path) => {
                        write(path, &text)?;
                        Ok((format!("Wrote {}", path.display()), json!({"output": path})))
                    }
                    None => Ok((text.trim_end().to_string(), json!({"text": text}))),
                }
            });
            match result {
                Ok((text, data)) => emit(json, Some(text), Ok(data)),
                Err(error) => emit(json, None, Err(error)),
            }
        }
    }
}

fn write(path: &Path, text: &str) -> Result<(), CliError> {
    std::fs::write(path, text)
        .map_err(|error| CliError::io(format!("could not write {}: {error}", path.display())))
}

fn read(path: &Path) -> Result<String, CliError> {
    std::fs::read_to_string(path)
        .map_err(|error| CliError::io(format!("could not read {}: {error}", path.display())))
}

fn load_report(path: &Path) -> Result<Report, CliError> {
    Report::from_json(&read(path)?).map_err(CliError::usage)
}

/// The side a saved connection gives, and what identifies its data.
fn side(
    store: &StoreFile,
    services: &Services,
    connection: &str,
    database: Option<String>,
) -> Result<(Side, String, String), CliError> {
    let profile = apply_database_override(resolve_connection(store, connection)?, database)?;
    let database = effective_database(&profile)?;
    // Named even when it is the login's default, so that the same database
    // has the same key whether or not the plan spells it out.
    let profile = apply_database_override(profile, Some(database.clone()))?;
    let identity = connection_key(&profile);
    let engine = profile.database_type.display_name();
    let masking = FileRules.masking();
    let side = Side::new(profile, services.queries.clone(), masking).ok_or_else(|| {
        CliError::usage(format!(
            "{engine} is not supported by migration-check; use SQL Server, PostgreSQL, MySQL, MariaDB, Oracle or SQLite"
        ))
    })?;
    Ok((side, database, identity))
}

fn read_error(error: ReadError) -> CliError {
    match error {
        ReadError::Cancelled => {
            let mut error = CliError::cancelled("stopped before anything was compared");
            error.exit = ExitCode::Cancelled;
            error
        }
        error => CliError::connection(error.to_string()),
    }
}

/// Ctrl+C stops the servers' work and still produces the report so far.
fn cancel_on_ctrl_c() -> CancellationToken {
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    cancel
}

type Named<'a> = (&'a String, &'a Option<String>, &'a Vec<String>);

async fn draft(
    source: Named<'_>,
    target: Named<'_>,
    output: &Path,
    accepted: &[Unverified],
    force: bool,
) -> Result<Plan, CliError> {
    if output.exists() && !force {
        return Err(CliError::usage(format!(
            "{} already exists; pass --force to replace it",
            output.display()
        )));
    }
    let store = load_store(&store_path())?;
    let services = Services::new();
    let open = |(connection, database, schemas): Named<'_>| {
        let (side, database, _) = side(&store, &services, connection, database.clone())?;
        let endpoint = Endpoint {
            connection: connection.clone(),
            database: Some(database),
            schemas: schemas.clone(),
        };
        Ok::<_, CliError>((side, endpoint))
    };
    let (a, b) = (open(source)?, open(target)?);
    let mut plan = run::draft_plan((&a.0, a.1), (&b.0, b.1), &cancel_on_ctrl_c())
        .await
        .map_err(read_error)?;
    accept(&mut plan, accepted, &a.0, &b.0);
    write(output, &plan.to_json())?;
    Ok(plan)
}

/// Write into the plan what may stay unknown about these very connections.
fn accept(plan: &mut Plan, accepted: &[Unverified], source: &Side, target: &Side) {
    for what in accepted {
        let those = acceptances(what.about(), &source.profile, &target.profile);
        plan.set_accepted(&those, true);
    }
}

async fn check(action: &MigrationCheckAction, json: bool) -> Result<Report, CliError> {
    let MigrationCheckAction::Run {
        plan: path,
        html,
        report_json,
        csv,
        resume,
        restart,
        progress_file,
        no_progress_file,
        parallel,
        rows_per_second,
        accept_unverified,
        quiet,
    } = action
    else {
        unreachable!("called for run only")
    };
    let mut plan =
        Plan::from_json(&read(path)?).map_err(|error| CliError::usage(error.to_string()))?;
    if let Some(parallel) = parallel {
        plan.limits.parallel_tables = *parallel;
    }
    if let Some(rows) = rows_per_second {
        plan.limits.rows_per_second = *rows;
    }
    let store = load_store(&store_path())?;
    let services = Services::new();
    let open = |e: &Endpoint| side(&store, &services, &e.connection, e.database.clone());
    let (source, _, source_id) = open(&plan.source)?;
    let (target, _, target_id) = open(&plan.target)?;
    if source_id == target_id && plan.source.schemas == plan.target.schemas {
        return Err(CliError::usage(
            "source and target are the same database, so this would prove nothing",
        ));
    }

    let files = sqlly_core::hard_open_file_limit();
    if let Some(warning) = words::few_files_warning(&source, &target, files) {
        eprintln!("warning: {warning}");
    }
    accept(&mut plan, accept_unverified, &source, &target);
    let progress_path = progress_file.clone().unwrap_or_else(|| {
        let mut name = path.clone().into_os_string();
        name.push(".progress");
        name.into()
    });
    let (checkpoint, earlier) = if *no_progress_file {
        (Checkpoint::none(), Earlier::default())
    } else {
        let existing = match (resume, restart) {
            (true, _) => Existing::Resume,
            (_, true) => Existing::Replace,
            _ => Existing::Refuse,
        };
        Checkpoint::open(
            &progress_path,
            &Header::new(plan.fingerprint(), source_id, target_id),
            &run::now(),
            existing,
        )
        .map_err(|error| CliError::usage(error.to_string()))?
    };

    let progress = if *quiet || json {
        Arc::new(|_| {}) as run::OnProgress
    } else {
        print_progress(&plan)
    };
    let mut report = run::run(
        plan,
        source,
        target,
        checkpoint,
        earlier,
        cancel_on_ctrl_c(),
        progress,
    )
    .await
    .map_err(read_error)?;
    report.produced_by = concat!("sqlly-cli ", env!("CARGO_PKG_VERSION")).to_string();

    let mut unwritten = None;
    for (path, text) in [
        (html, render::html as fn(&Report) -> String),
        (report_json, Report::to_json),
        (csv, render::csv),
    ] {
        if let Some(path) = path
            && let Err(error) = write(path, &text(&report))
        {
            unwritten = unwritten.or(Some(error));
        }
    }
    if let Some(error) = unwritten {
        // The check may have taken hours: show what it found all the same.
        eprintln!("{}", render::text(&report));
        return Err(error);
    }
    // A finished run has nothing to continue; a stopped one keeps its place.
    if !*no_progress_file && !report.cancelled && !report.has_unfinished_tables() {
        let _ = std::fs::remove_file(&progress_path);
    }
    Ok(report)
}

/// Progress on standard error, a line per table and every million rows.
fn print_progress(plan: &Plan) -> run::OnProgress {
    const EVERY: u64 = 1_000_000;
    let names: Vec<String> = plan.tables.iter().map(|t| t.source.to_string()).collect();
    let steps = || -> Vec<AtomicU64> { names.iter().map(|_| AtomicU64::new(0)).collect() };
    let (shown, again) = (steps(), steps());
    Arc::new(move |event| match event {
        Progress::ReadingCatalogs => eprintln!("Reading tables and columns"),
        Progress::Counted {
            table,
            source,
            target,
        } => eprintln!(
            "{}: {} source rows, {} target rows",
            names[table],
            words::grouped(source),
            words::grouped(target)
        ),
        Progress::Rows { table, rows } => {
            let step = rows / EVERY;
            if shown[table].fetch_max(step, Ordering::Relaxed) < step {
                eprintln!("{}: {} rows read", names[table], words::grouped(rows));
            }
        }
        Progress::RowsAgain { table, rows, total } => {
            let step = rows / EVERY;
            if rows == 0 {
                eprintln!(
                    "{}: changes cannot be watched for, so {} rows are read a second time",
                    names[table],
                    words::grouped(total)
                );
            } else if again[table].fetch_max(step, Ordering::Relaxed) < step {
                eprintln!(
                    "{}: {} of {} rows read a second time",
                    names[table],
                    words::grouped(rows),
                    words::grouped(total)
                );
            }
        }
        Progress::TableFinished { table, report } => {
            eprintln!("{}: {}", names[table], report.verdict.message());
        }
        Progress::CheckingStructure => {
            eprintln!("Checking keys, constraints, indexes and automatic numbers");
        }
        Progress::TableStarted { .. } => {}
    })
}
