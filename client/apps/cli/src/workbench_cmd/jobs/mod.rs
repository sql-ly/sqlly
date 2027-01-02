//! Named jobs from a file: run them now, hand them to this computer's
//! scheduler, and see what they did.

pub(super) mod host;

use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::{Value, json};
use sqlly_services::audit_trail::{AuditAction, AuditEntry};
use sqlly_services::delivery::{self, Channel, Message, secret};
use sqlly_services::jobs::condition::Condition;
use sqlly_services::jobs::consent::{self, Consent};
use sqlly_services::jobs::cron::Cron;
use sqlly_services::jobs::file::{Chart, FILE_NAME, Job, JobsFile, Missed, Schedule, folder};
use sqlly_services::jobs::install::{self, Backend};
use sqlly_services::jobs::params::{Parameter, SecretSource};
use sqlly_services::jobs::run::{self, Answer, Start, actor};
use sqlly_services::jobs::store::{Outcome, Record, Store, Trigger, job_id};
use sqlly_services::jobs::{ExportFormat, Task, edit, schedule, timing};
use sqlly_services::report::ChartKind;
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{load_store, resolve_connection, store_path};
use crate::agent::notebook::schedule::backend_parser;
use crate::agent::{CliError, ExitCode, emit, emit_incomplete};
use host::{CliHost, production_named};

const EXIT_CODES: &str = "Exit codes: 0 done, 1 failed or a message was not delivered, 2 wrong usage, 3 refused by a safety rule, 4 the condition is true (with --fail-on condition), 5 the result is unknown, 130 cancelled.";

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Args)]
struct FileArg {
    /// The jobs file. Default: sqlly-jobs.toml in this folder, else your own.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// List jobs with their schedule and last result.
    List {
        #[command(flatten)]
        file: FileArg,
    },
    /// Check a jobs file and its connections without running anything.
    Check {
        #[command(flatten)]
        file: FileArg,
    },
    /// Run a job now.
    #[command(after_help = EXIT_CODES)]
    Run(RunArgs),
    /// Add a job to the file, or replace the one with this name.
    Add(Box<AddArgs>),
    /// Remove a job and its schedule.
    Remove {
        name: String,
        #[command(flatten)]
        file: FileArg,
        #[arg(long)]
        yes: bool,
    },
    /// Allow a job to change data, exactly as it is written now.
    AllowChanges {
        name: String,
        #[command(flatten)]
        file: FileArg,
        /// Only if the job is still the one that was shown: its sha256 from
        /// this command's answer without --yes.
        #[arg(long, value_name = "SHA256")]
        expect: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Let this computer run the job at its times.
    Schedule {
        name: String,
        #[command(flatten)]
        file: FileArg,
        #[arg(long, value_parser = backend_parser())]
        backend: Option<Backend>,
        /// Print what would be installed, without installing.
        #[arg(long)]
        no_install: bool,
        /// Linux (systemd): keep your timers running after you log out.
        #[arg(long)]
        enable_linger: bool,
        /// Needed for a job that changes data.
        #[arg(long)]
        yes: bool,
    },
    /// Stop running the job at its times.
    Unschedule {
        name: String,
        #[command(flatten)]
        file: FileArg,
    },
    /// Show past runs, newest first.
    History {
        name: String,
        #[command(flatten)]
        file: FileArg,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Where messages go.
    Channel {
        #[command(subcommand)]
        action: ChannelAction,
    },
    /// Secrets of channels and parameters, kept in the credential store.
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
}

#[derive(Debug, clap::Args)]
struct RunArgs {
    name: String,
    #[command(flatten)]
    file: FileArg,
    /// Replace a parameter's value for this run. Never for a secret.
    #[arg(long = "param", value_name = "NAME=VALUE")]
    params: Vec<String>,
    /// Exit with 4 when the condition is true.
    #[arg(long, value_parser = ["condition"])]
    fail_on: Option<String>,
    /// Started by the scheduler: run only when a time has come.
    #[arg(long, conflicts_with = "params")]
    scheduled: bool,
}

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("work").required(true)
    .args(["sql", "sql_file", "script", "dump", "command"])))]
struct AddArgs {
    name: String,
    #[command(flatten)]
    file: FileArg,
    #[arg(long)]
    description: Option<String>,
    /// Saved connection name or id.
    #[arg(long)]
    connection: Option<String>,
    #[arg(long)]
    database: Option<String>,
    /// Read rows with this query.
    #[arg(long, allow_hyphen_values = true)]
    sql: Option<String>,
    /// Read rows with the query in this file.
    #[arg(long, value_name = "PATH")]
    sql_file: Option<PathBuf>,
    /// Run this SQL script. It may change data.
    #[arg(long, value_name = "PATH")]
    script: Option<PathBuf>,
    /// Back up the whole database to --output.
    #[arg(long, requires = "output")]
    dump: bool,
    /// Any other command, after `--`.
    #[arg(last = true)]
    command: Vec<String>,
    /// Write the rows to --output as csv, excel or parquet.
    #[arg(long, requires = "output", value_parser = ["csv", "excel", "parquet"])]
    export: Option<String>,
    /// A path that may hold {job}, {date} and {time}.
    #[arg(long)]
    output: Option<String>,
    /// An option for --script or --dump, such as --option=--sqlcmd.
    #[arg(long = "option", allow_hyphen_values = true)]
    options: Vec<String>,
    #[arg(long = "param", value_name = "NAME=VALUE")]
    params: Vec<String>,
    /// NAME=env:VARIABLE, NAME=file:PATH or NAME=keyring:SECRET.
    #[arg(long = "secret-param", value_name = "NAME=SOURCE")]
    secret_params: Vec<String>,
    /// Five-field cron expression (`0 7 * * 1-5`) or @daily, @hourly, …
    #[arg(long)]
    cron: Option<String>,
    /// IANA time zone (`Europe/London`); default: this computer's zone.
    #[arg(long, requires = "cron")]
    tz: Option<String>,
    /// Skip times the computer was off or asleep, instead of one late run.
    #[arg(long, requires = "cron")]
    skip_missed: bool,
    /// Send only when true: rows, rows >= 5, changed, total > 100,
    /// sum(total) > 100, age(updated_at) > 3600.
    #[arg(long, value_name = "CONDITION")]
    when: Option<String>,
    /// Send on every run while the condition holds.
    #[arg(long, requires = "when")]
    repeat: bool,
    /// A channel of the file. Repeat for more.
    #[arg(long, value_name = "CHANNEL")]
    deliver: Vec<String>,
    /// Send a chart, as KIND:X:Y (`bar:day:total`).
    #[arg(long, value_name = "KIND:X:Y")]
    chart: Option<String>,
    /// Attach the exported file to messages.
    #[arg(long, requires = "export")]
    attach: bool,
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
}

#[derive(Debug, clap::Subcommand)]
enum ChannelAction {
    /// Add a channel to the file, or replace the one with this name.
    Add {
        name: String,
        #[arg(value_parser = ["slack", "teams", "webhook", "email"])]
        kind: String,
        #[command(flatten)]
        file: FileArg,
        /// Name of its secret; the channel's own name when left out.
        #[arg(long)]
        secret: Option<String>,
        /// Email: a recipient. Repeat for more.
        #[arg(long)]
        to: Vec<String>,
        /// Read the secret from standard input and save it.
        #[arg(long)]
        secret_stdin: bool,
    },
    Remove {
        name: String,
        #[command(flatten)]
        file: FileArg,
    },
    /// Send a short test message.
    Test {
        name: String,
        #[command(flatten)]
        file: FileArg,
    },
}

#[derive(Debug, clap::Subcommand)]
enum SecretAction {
    /// Save a secret read from standard input.
    Set {
        name: String,
        /// Check that it fits a channel of this kind.
        #[arg(long, value_parser = ["slack", "teams", "webhook", "email"])]
        kind: Option<String>,
    },
    /// Remove a secret from the credential store.
    Forget { name: String },
}

type Answered = Result<(Value, String), CliError>;

pub async fn run(args: Args, json: bool) -> ExitCode {
    let result = match args.action {
        Action::Run(args) => return run_job(args, json).await,
        Action::List { file } => list(file),
        Action::Check { file } => check(file),
        Action::Add(args) => add(*args),
        Action::Remove { name, file, yes } => {
            return confirmed(json, yes, remove_plan(&name, &file), |plan| {
                remove(&name, plan)
            });
        }
        Action::AllowChanges {
            name,
            file,
            expect,
            yes,
        } => {
            let plan = consent_plan(&name, &file).and_then(|plan| as_shown(plan, expect));
            return confirmed(json, yes, plan, |plan| allow(&name, plan));
        }
        Action::Schedule {
            name,
            file,
            backend,
            no_install,
            enable_linger,
            yes,
        } => schedule_job(&name, &file, backend, no_install, enable_linger, yes),
        Action::Unschedule { name, file } => unschedule(&name, &file),
        Action::History { name, file, limit } => history(&name, &file, limit),
        Action::Channel { action } => channel(action).await,
        Action::Secret { action } => secret_action(action),
    };
    finish(json, result)
}

fn finish(json: bool, result: Answered) -> ExitCode {
    match result {
        Ok((data, text)) => emit(json, Some(text), Ok(data)),
        Err(e) => emit(json, None, Err(e)),
    }
}

/// What a change would do, shown before it is done.
struct Plan {
    file: PathBuf,
    store: Store,
    text: String,
    data: Value,
}

/// Show the plan, and carry it out with `--yes`.
fn confirmed(
    json: bool,
    yes: bool,
    plan: Result<Plan, CliError>,
    apply: impl FnOnce(&Plan) -> Answered,
) -> ExitCode {
    let plan = match plan {
        Ok(plan) => plan,
        Err(e) => return emit(json, None, Err(e)),
    };
    if yes {
        return finish(json, apply(&plan));
    }
    emit_incomplete(
        json,
        &plan.text,
        plan.data,
        hinted(usage("nothing was changed"), "add --yes to go ahead"),
    )
}

fn hinted(mut error: CliError, hint: &str) -> CliError {
    error.body.hint = Some(hint.into());
    error
}

fn usage(e: impl Into<String>) -> CliError {
    CliError::usage(e)
}

fn store() -> Result<Store, CliError> {
    Store::open().map_err(CliError::io)
}

/// The jobs file as an absolute path: schedulers start elsewhere.
fn jobs_path(given: &FileArg, store: &Store) -> Result<PathBuf, CliError> {
    let path = match &given.file {
        Some(path) => path.clone(),
        None if Path::new(FILE_NAME).is_file() => PathBuf::from(FILE_NAME),
        None => store.default_file(),
    };
    std::path::absolute(&path).map_err(|e| CliError::io(format!("{}: {e}", path.display())))
}

fn open(given: &FileArg) -> Result<(Store, PathBuf, JobsFile), CliError> {
    let store = store()?;
    let path = jobs_path(given, &store)?;
    if !path.is_file() {
        return Err(hinted(
            CliError::not_found(format!("there is no jobs file at {}", path.display())),
            "make one with: sqlly-cli jobs add",
        ));
    }
    let file = JobsFile::load(&path).map_err(usage)?;
    Ok((store, path, file))
}

fn pairs(given: &[String]) -> Result<Vec<(String, String)>, CliError> {
    given
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .ok_or_else(|| usage("a parameter is written as NAME=VALUE"))
        })
        .collect()
}

fn word(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => text,
        _ => String::new(),
    }
}

async fn run_job(args: RunArgs, json: bool) -> ExitCode {
    let started = open(&args.file).and_then(|open| Ok((open, pairs(&args.params)?)));
    let ((store, path, file), given) = match started {
        Ok(started) => started,
        Err(e) => return emit(json, None, Err(e)),
    };
    let job = match file.job(&args.name) {
        Ok(job) => job,
        Err(e) => return emit(json, None, Err(CliError::not_found(e))),
    };
    if job.task.changes() && !given.is_empty() {
        return emit(
            json,
            None,
            Err(CliError::policy(
                "the values of a job that changes data are part of what was allowed",
                Some("change them in the file and allow the job again".into()),
            )),
        );
    }
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stop.cancel();
        }
    });
    let trigger = if args.scheduled {
        Trigger::Scheduled
    } else {
        Trigger::Manual
    };
    let start = Start {
        file: &file,
        path: &path,
        name: &args.name,
        given: &given,
        trigger,
    };
    match run::run(&CliHost, &store, &start, &cancel).await {
        Err(e) => emit(json, None, Err(CliError::io(e))),
        // Silent: a scheduler may look every minute.
        Ok(Answer::NotDue) if !json => ExitCode::Ok,
        Ok(Answer::NotDue) => emit(json, None, Ok(json!({ "outcome": "not_due" }))),
        Ok(Answer::Ran(record)) => {
            let exit = exit_code(&record, trigger, args.fail_on.is_some());
            let data = json!(record);
            let text = describe(&record);
            match failure(&record, exit) {
                None => emit(json, Some(text), Ok(data)),
                Some(error) => emit_incomplete(json, &text, data, error),
            }
        }
    }
}

fn exit_code(record: &Record, trigger: Trigger, fail_on_condition: bool) -> ExitCode {
    let exit = match record.outcome {
        Outcome::Done
        | Outcome::ConditionFalse
        | Outcome::Baseline
        | Outcome::SkippedMissed
        | Outcome::SkippedPaused => ExitCode::Ok,
        Outcome::ConditionTrue if fail_on_condition => ExitCode::AssertionFailed,
        Outcome::ConditionTrue => ExitCode::Ok,
        Outcome::SkippedOverlap if trigger == Trigger::Scheduled => ExitCode::Ok,
        Outcome::SkippedOverlap | Outcome::Failed | Outcome::Interrupted => ExitCode::Error,
        Outcome::Unknown => ExitCode::NotProven,
        Outcome::Refused => ExitCode::PolicyRefused,
        Outcome::Cancelled => ExitCode::Cancelled,
    };
    let undelivered = record.deliveries.iter().any(|sent| sent.result != "sent");
    if undelivered && matches!(exit, ExitCode::Ok | ExitCode::AssertionFailed) {
        ExitCode::Error
    } else {
        exit
    }
}

fn failure(record: &Record, exit: ExitCode) -> Option<CliError> {
    if exit == ExitCode::Ok {
        return None;
    }
    let code = match exit {
        ExitCode::AssertionFailed => "condition_true",
        ExitCode::NotProven => "unknown",
        ExitCode::PolicyRefused => "policy_refused",
        ExitCode::Cancelled => "cancelled",
        _ if record.outcome == Outcome::SkippedOverlap => "already_running",
        _ if record.outcome == Outcome::Failed => "failed",
        _ => "not_delivered",
    };
    let message = match (code, &record.detail) {
        ("not_delivered", _) => "a message was not delivered".to_string(),
        (_, Some(detail)) => detail.clone(),
        (_, None) => word(&record.outcome),
    };
    let mut error = CliError::internal(message);
    error.exit = exit;
    error.body.code = code;
    Some(error)
}

fn describe(record: &Record) -> String {
    let mut line = format!(
        "{}  {}  {}",
        record.started.format("%Y-%m-%d %H:%M:%S UTC"),
        record.job,
        word(&record.outcome).replace('_', " "),
    );
    if let Some(rows) = record.rows {
        line.push_str(&format!("  {rows} rows"));
    }
    if let Some(detail) = &record.detail {
        line.push_str(&format!("  {detail}"));
    }
    if let Some(output) = &record.output {
        line.push_str(&format!("\n  file: {}", output.display()));
    }
    for sent in &record.deliveries {
        line.push_str(&format!(
            "\n  {}: {}",
            sent.channel,
            sent.result.replace('_', " ")
        ));
        if let Some(detail) = &sent.detail {
            line.push_str(&format!(" ({detail})"));
        }
    }
    line
}

/// Everything known about one job.
fn job_json(store: &Store, path: &Path, name: &str, file: &JobsFile) -> Result<Value, String> {
    let job = file.job(name)?;
    let id = job_id(path, name);
    let installed = store.find_installed(path, name)?;
    let next = installed.as_ref().and_then(|entry| {
        let cron = Cron::parse(&entry.cron).ok()?;
        timing::next_after(&cron, entry.tz.as_deref(), Utc::now())
    });
    let changes = job.task.changes();
    // A file the consent covers may be gone: then nothing is allowed.
    let refusal = consent::refusal(job, folder(path)).unwrap_or_else(Some);
    let accepted = consent::approval(file, job, folder(path)).ok();
    let differs = installed.as_ref().is_some_and(|entry| {
        accepted.is_none()
            || entry.approved != accepted
            || job
                .schedule
                .as_ref()
                .is_none_or(|s| s.cron != entry.cron || s.tz != entry.tz)
    });
    let state = store.state(&id)?;
    let last = store.history(&id)?.pop();
    Ok(json!({
        "file": path,
        "name": name,
        "description": job.description,
        "connection": job.connection,
        "database": job.database,
        "task": job.task,
        "schedule": job.schedule,
        "condition": job.condition,
        "deliver": job.deliver,
        "changes_data": changes,
        "needs_consent": refusal,
        "scheduled": installed.as_ref().map(|entry| json!({
            "backend": entry.backend.describe(),
            "since": entry.at,
            "next": next,
            "differs_from_file": differs,
        })),
        "paused": state.paused,
        // The lock is only tried when a run says it goes on: holding it here
        // for a moment could make a starting run stand back.
        "running": state.running_since.is_some() && store.lock(&id)?.is_none(),
        "last": last,
    }))
}

fn list(given: FileArg) -> Answered {
    list_in(&store()?, given)
}

fn list_in(store: &Store, given: FileArg) -> Answered {
    let files = if given.file.is_some() {
        vec![jobs_path(&given, store)?]
    } else {
        let mut files = vec![jobs_path(&given, store)?];
        for file in store.files().map_err(CliError::io)? {
            if !files.contains(&file) {
                files.push(file);
            }
        }
        files
    };
    let mut jobs = Vec::new();
    let mut channels = Vec::new();
    let mut problems = Vec::new();
    let mut lines = Vec::new();
    for path in files {
        if !path.is_file() {
            // Its schedule may still be there, so it is not passed over.
            if given.file.is_some() || path != store.default_file() {
                problems.push(json!({ "file": path, "error": "the file is not there" }));
                lines.push(format!("{}: the file is not there", path.display()));
            }
            continue;
        }
        let file = match JobsFile::load(&path) {
            Ok(file) => file,
            Err(e) => {
                lines.push(e.clone());
                problems.push(json!({ "file": path, "error": e }));
                continue;
            }
        };
        lines.push(path.display().to_string());
        for name in file.jobs.keys() {
            match job_json(store, &path, name, &file) {
                Ok(entry) => {
                    lines.push(job_line(name, &entry));
                    jobs.push(entry);
                }
                // One damaged state file must not hide the other jobs.
                Err(e) => {
                    let error = format!("job '{name}': {e}");
                    lines.push(format!("  {error}"));
                    problems.push(json!({ "file": path, "error": error }));
                }
            }
        }
        for (name, channel) in &file.channels {
            channels.push(json!({
                "file": path,
                "name": name,
                "kind": channel.kind(),
                "secret": channel.secret_name(),
            }));
        }
    }
    if jobs.is_empty() && problems.is_empty() {
        lines = vec!["No jobs yet. Add one with: sqlly-cli jobs add".into()];
    }
    Ok((
        json!({ "jobs": jobs, "channels": channels, "problems": problems }),
        lines.join("\n"),
    ))
}

fn job_line(name: &str, entry: &Value) -> String {
    let next = entry["scheduled"]["next"].as_str().unwrap_or("-");
    let last = entry["last"]["outcome"].as_str().unwrap_or("never run");
    let mut line = format!("  {name}  next: {next}  last: {}", last.replace('_', " "));
    if entry["paused"] == true {
        line.push_str("  PAUSED");
    }
    if entry["changes_data"] == true {
        line.push_str(if entry["needs_consent"].is_null() {
            "  changes data (allowed)"
        } else {
            "  changes data (not allowed yet)"
        });
    }
    if entry["scheduled"]["differs_from_file"] == true {
        line.push_str("  changed since it was scheduled: schedule it again");
    }
    line
}

fn check(given: FileArg) -> Answered {
    let (_, path, file) = open(&given)?;
    let connections = load_store(&store_path())?;
    let mut found = Vec::new();
    for (name, job) in &file.jobs {
        if let Some(connection) = &job.connection
            && let Err(e) = resolve_connection(&connections, connection)
        {
            found.push(format!("job '{name}': {}", e.body.message));
        }
        if let Some(sql) = job.task.sql_file()
            && !folder(&path).join(sql).is_file()
        {
            found.push(format!("job '{name}': {} is not there", sql.display()));
        }
        if job.task.changes()
            && let Some(live) = production_named(&connections, job.connection.as_deref(), &job.task)
        {
            found.push(format!(
                "job '{name}': it changes data and {live} is a production connection"
            ));
        }
        match consent::refusal(job, folder(&path)) {
            Ok(None) => {}
            Ok(Some(why)) | Err(why) => found.push(format!("job '{name}': {why}")),
        }
    }
    if !found.is_empty() {
        return Err(usage(found.join("\n")));
    }
    let count = file.jobs.len();
    Ok((
        json!({ "file": path, "jobs": count }),
        format!("{}: {count} jobs, no problems", path.display()),
    ))
}

fn parameter_source(text: &str) -> Result<SecretSource, CliError> {
    match text.split_once(':') {
        Some(("env", name)) => Ok(SecretSource::Env(name.into())),
        Some(("file", path)) => Ok(SecretSource::File(path.into())),
        Some(("keyring", name)) => Ok(SecretSource::Keyring(name.into())),
        // Not repeated: it may be the secret itself.
        _ => Err(usage(
            "a secret parameter is written as NAME=env:VARIABLE, NAME=file:PATH or NAME=keyring:SECRET",
        )),
    }
}

fn chart(text: &str) -> Result<Chart, CliError> {
    let wrong = || usage("a chart is written as KIND:X:Y, for example bar:day:total");
    let mut parts = text.splitn(3, ':');
    let (Some(kind), Some(x), Some(y)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(wrong());
    };
    Ok(Chart {
        kind: ChartKind::from_name(kind).ok_or_else(wrong)?,
        x: (!x.is_empty()).then(|| x.to_string()),
        y: y.split(',').map(str::to_string).collect(),
    })
}

fn job_from(args: AddArgs) -> Result<Job, CliError> {
    let reads = args.sql.is_some() || args.sql_file.is_some();
    if args.export.is_some() && !reads {
        return Err(usage("--export needs --sql or --sql-file"));
    }
    if args.output.is_some() && args.export.is_none() && !args.dump {
        return Err(usage("--output needs --export or --dump"));
    }
    if !args.options.is_empty() && args.script.is_none() && !args.dump {
        return Err(usage("--option needs --script or --dump"));
    }
    let output = args.output.unwrap_or_default();
    let task = if let Some(file) = args.script {
        Task::SqlFile {
            file,
            options: args.options,
        }
    } else if args.dump {
        Task::Dump {
            output,
            options: args.options,
        }
    } else if !reads {
        Task::Command { args: args.command }
    } else if let Some(format) = args.export {
        Task::Export {
            sql: args.sql,
            file: args.sql_file,
            format: match format.as_str() {
                "excel" => ExportFormat::Excel,
                "parquet" => ExportFormat::Parquet,
                _ => ExportFormat::Csv,
            },
            output,
        }
    } else {
        Task::Query {
            sql: args.sql,
            file: args.sql_file,
        }
    };
    let mut job = Job::new(task);
    job.description = args.description;
    job.connection = args.connection;
    job.database = args.database;
    for (name, value) in pairs(&args.params)? {
        job.params.insert(name, Parameter::Plain(plain(value)));
    }
    for (name, source) in pairs(&args.secret_params)? {
        let secret = parameter_source(&source)?;
        job.params.insert(name, Parameter::Secret { secret });
    }
    job.schedule = args.cron.map(|cron| Schedule {
        cron,
        tz: args.tz,
        missed: if args.skip_missed {
            Missed::Skip
        } else {
            Missed::RunOnce
        },
    });
    job.condition = args
        .when
        .as_deref()
        .map(Condition::parse)
        .transpose()
        .map_err(usage)?;
    job.repeat = args.repeat;
    job.deliver = args.deliver;
    job.chart = args.chart.as_deref().map(chart).transpose()?;
    job.attach_output = args.attach;
    if let Some(seconds) = args.timeout {
        job.timeout_seconds = seconds;
    }
    Ok(job)
}

/// A whole number or true/false as such, anything else as text. `007` and
/// `1e3` stay text: they are more often codes than numbers.
fn plain(text: String) -> Value {
    if let Ok(number) = text.parse::<i64>()
        && number.to_string() == text
    {
        return json!(number);
    }
    match text.as_str() {
        "true" => json!(true),
        "false" => json!(false),
        _ => json!(text),
    }
}

fn add(args: AddArgs) -> Answered {
    let store = store()?;
    let path = jobs_path(&args.file, &store)?;
    let name = args.name.clone();
    let job = job_from(args)?;
    if let Some(connection) = &job.connection {
        resolve_connection(&load_store(&store_path())?, connection)?;
    }
    let before = edit::read(&path).map_err(CliError::io)?;
    let text = edit::put_job(&before, &name, &job).map_err(usage)?;
    let file = write_edit(&store, &path, &before, &text)?;
    store.add_file(&path).map_err(CliError::io)?;
    let mut said = format!("Saved job '{name}' in {}.", path.display());
    if job.task.changes() {
        said.push_str(&format!(
            "\nIt can change data. Allow that with: sqlly-cli jobs allow-changes {name}"
        ));
    }
    if job.schedule.is_some() {
        said.push_str(&format!(
            "\nStart its schedule on this computer with: sqlly-cli jobs schedule {name}"
        ));
    }
    let entry = job_json(&store, &path, &name, &file).map_err(CliError::io)?;
    Ok((entry, said))
}

/// Write an edit made here; what was accepted for a schedule stays accepted.
fn write_edit(store: &Store, path: &Path, before: &str, text: &str) -> Result<JobsFile, CliError> {
    let old = JobsFile::parse(before).map_err(usage)?;
    let new = JobsFile::parse(text).map_err(usage)?;
    edit::write(path, text).map_err(CliError::io)?;
    schedule::keep_accepted(store, path, &old, &new).map_err(CliError::io)?;
    Ok(new)
}

fn remove_plan(name: &str, given: &FileArg) -> Result<Plan, CliError> {
    let (store, file, jobs) = open(given)?;
    jobs.job(name).map_err(CliError::not_found)?;
    let scheduled = store
        .find_installed(&file, name)
        .map_err(CliError::io)?
        .is_some();
    Ok(Plan {
        text: format!(
            "Removes job '{name}' from {}{}.",
            file.display(),
            if scheduled { " and its schedule" } else { "" }
        ),
        data: json!({ "job": name, "file": file, "scheduled": scheduled }),
        file,
        store,
    })
}

fn remove(name: &str, plan: &Plan) -> Answered {
    // The schedule first: an entry without its job would fail for ever.
    schedule::remove(&plan.store, &plan.file, name).map_err(CliError::io)?;
    let text = edit::read(&plan.file).map_err(CliError::io)?;
    let text = edit::remove_job(&text, name).map_err(usage)?;
    edit::write(&plan.file, &text).map_err(CliError::io)?;
    let mut said = format!("Removed job '{name}'.");
    let id = job_id(&plan.file, name);
    if !plan.store.forget(&id).map_err(CliError::io)? {
        said.push_str(" It is running now, and that run goes on to its end.");
    }
    Ok((plan.data.clone(), said))
}

fn consent_plan(name: &str, given: &FileArg) -> Result<Plan, CliError> {
    let (store, file, jobs) = open(given)?;
    let job = jobs.job(name).map_err(CliError::not_found)?;
    if !job.task.changes() {
        return Err(usage(format!(
            "job '{name}' only reads and needs no consent"
        )));
    }
    let connections = load_store(&store_path())?;
    if let Some(live) = production_named(&connections, job.connection.as_deref(), &job.task) {
        return Err(CliError::policy(
            format!("a job that changes data does not run on a production connection ({live})"),
            None,
        ));
    }
    let sha256 = consent::fingerprint(job, folder(&file)).map_err(CliError::io)?;
    let mut work = match &job.task {
        Task::SqlFile {
            file: script,
            options,
        } => {
            let path = folder(&file).join(script);
            let text = std::fs::read_to_string(&path)
                .map_err(|e| CliError::io(format!("{}: {e}", path.display())))?;
            let options: String = options.iter().map(|word| format!(" {word}")).collect();
            format!(
                "runs {}{options}:\n\n{}\n",
                script.display(),
                text.trim_end()
            )
        }
        Task::Command { args } => format!("runs: sqlly-cli {}\n", args.join(" ")),
        Task::Query { .. } | Task::Export { .. } | Task::Dump { .. } => String::new(),
    };
    for (name, text) in consent::included(job, folder(&file)).map_err(CliError::io)? {
        work.push_str(&format!("\nincludes {name}:\n\n{}\n", text.trim_end()));
    }
    for (name, value) in &job.params {
        // Of a secret this is where it is read, not the secret.
        work.push_str(&format!("\nparameter {name}: {}", json!(value)));
    }
    let target = job
        .connection
        .as_deref()
        .unwrap_or("the connections it names");
    let place = job
        .database
        .as_ref()
        .map_or_else(String::new, |database| format!(", database {database}"));
    Ok(Plan {
        text: format!("Job '{name}' on {target}{place} {work}"),
        data: json!({
            "job": name,
            "file": file,
            "connection": job.connection,
            "database": job.database,
            "work": work,
            "sha256": sha256,
        }),
        file,
        store,
    })
}

/// The plan, when the job is still the one a person said yes to.
fn as_shown(plan: Plan, expect: Option<String>) -> Result<Plan, CliError> {
    match expect {
        Some(expect) if plan.data["sha256"] != expect.as_str() => Err(CliError::policy(
            "the job changed since it was shown; nothing was allowed",
            Some("look at it again".into()),
        )),
        _ => Ok(plan),
    }
}

fn allow(name: &str, plan: &Plan) -> Answered {
    let sha256 = plan.data["sha256"].as_str().unwrap_or_default().to_string();
    let consent = Consent {
        by: actor(),
        at: Utc::now(),
        sha256: sha256.clone(),
    };
    let text = edit::read(&plan.file).map_err(CliError::io)?;
    let text = edit::put_consent(&text, name, &consent).map_err(usage)?;
    edit::write(&plan.file, &text).map_err(CliError::io)?;
    // The same person at the same computer: its schedule goes on with it.
    if let Some(mut entry) = plan
        .store
        .find_installed(&plan.file, name)
        .map_err(CliError::io)?
    {
        let jobs = JobsFile::parse(&text).map_err(usage)?;
        let job = jobs.job(name).map_err(CliError::not_found)?;
        let accepted = consent::approval(&jobs, job, folder(&plan.file)).map_err(CliError::io)?;
        entry.approved = Some(accepted);
        plan.store.add_installed(entry).map_err(CliError::io)?;
    }
    host::record(AuditEntry {
        at: consent.at,
        action: AuditAction::Approval,
        actor: consent.by,
        connection_id: None,
        connection_name: plan.data["connection"].as_str().map(str::to_string),
        database: plan.data["database"].as_str().map(str::to_string),
        sql_sha256: None,
        sql_redacted: None,
        rows: None,
        subject: Some(format!("job {name} may change data ({sha256})")),
        reason: None,
    });
    Ok((
        plan.data.clone(),
        format!("Job '{name}' may change data, until it is edited."),
    ))
}

fn schedule_job(
    name: &str,
    given: &FileArg,
    backend: Option<Backend>,
    no_install: bool,
    enable_linger: bool,
    yes: bool,
) -> Answered {
    let (store, path, file) = open(given)?;
    let job = file.job(name).map_err(CliError::not_found)?;
    let backend = backend.unwrap_or_else(Backend::detect);
    let program = std::env::current_exe()
        .map_err(|e| CliError::io(format!("cannot find this program: {e}")))?;
    if job.task.changes() {
        let connections = load_store(&store_path())?;
        if let Some(live) = production_named(&connections, job.connection.as_deref(), &job.task) {
            return Err(CliError::policy(
                format!("a job that changes data does not run on a production connection ({live})"),
                None,
            ));
        }
        if !yes && !no_install {
            return Err(hinted(
                usage(format!(
                    "job '{name}' changes data each time it runs; nothing was scheduled"
                )),
                "add --yes to go ahead",
            ));
        }
    }
    let plan = schedule::plan(&program.to_string_lossy(), &path, name, &file, backend)
        .map_err(|e| CliError::policy(e, None))?;
    let next = timing::upcoming(&plan.entry.cron, plan.entry.tz.as_deref(), Utc::now(), 3);
    if no_install {
        let files = install::rendered(&plan.entry, backend, &store.logs()).map_err(CliError::io)?;
        let text = files
            .iter()
            .map(|(path, text)| format!("# {path}\n{text}"))
            .collect::<Vec<_>>()
            .join("\n");
        let files: Vec<Value> = files
            .into_iter()
            .map(|(path, text)| json!({ "path": path, "text": text }))
            .collect();
        return Ok((
            json!({ "job": name, "installed": false, "files": files, "next": next }),
            text,
        ));
    }
    let mut warnings = Vec::new();
    if backend == Backend::Systemd {
        if enable_linger {
            install::enable_lingering().map_err(CliError::io)?;
        } else if install::lingering() != Some(true) {
            warnings.push(
                "systemd stops your timers when you log out; add --enable-linger to keep the job running",
            );
        }
    }
    if std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("SQLLY_")) {
        warnings.push(
            "the scheduler does not see the SQLLY_ variables set in this shell; set them for the scheduler too",
        );
    }
    let from_environment = |parameter: &Parameter| {
        matches!(
            parameter,
            Parameter::Secret {
                secret: SecretSource::Env(_)
            }
        )
    };
    if job.params.values().any(from_environment) {
        warnings.push(
            "a parameter is read from an environment variable; set it for the scheduler too, or the job fails",
        );
    }
    schedule::install(&store, plan).map_err(CliError::io)?;
    let mut text = format!("Scheduled '{name}' with {}.", backend.describe());
    if let Some(first) = next.first() {
        text.push_str(&format!(" Next: {}.", first.format("%Y-%m-%d %H:%M UTC")));
    }
    for warning in &warnings {
        text.push_str(&format!("\nwarning: {warning}"));
    }
    Ok((
        json!({
            "job": name,
            "installed": true,
            "backend": backend.describe(),
            "next": next,
            "warnings": warnings,
        }),
        text,
    ))
}

fn unschedule(name: &str, given: &FileArg) -> Answered {
    // Not `open`: this must also work when the file is broken or gone.
    let store = store()?;
    let path = jobs_path(given, &store)?;
    if !schedule::remove(&store, &path, name).map_err(CliError::io)? {
        return Err(CliError::not_found(format!(
            "job '{name}' of {} is not scheduled on this computer",
            path.display()
        )));
    }
    Ok((
        json!({ "job": name, "installed": false }),
        format!("'{name}' no longer runs on a schedule."),
    ))
}

fn history(name: &str, given: &FileArg, limit: usize) -> Answered {
    let store = store()?;
    let path = jobs_path(given, &store)?;
    let mut records = store.history(&job_id(&path, name)).map_err(CliError::io)?;
    records.reverse();
    records.truncate(limit);
    let text = if records.is_empty() {
        format!("'{name}' has not run yet.")
    } else {
        records.iter().map(describe).collect::<Vec<_>>().join("\n")
    };
    Ok((json!({ "job": name, "runs": records }), text))
}

/// Read from standard input only: a command line can be read by others.
fn read_secret(kind: Option<&str>) -> Result<String, CliError> {
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        eprintln!("Paste the secret and end the input (Ctrl-D, on Windows Ctrl-Z and Enter).");
    }
    let mut text = String::new();
    std::io::stdin()
        .lock()
        .read_to_string(&mut text)
        .map_err(|e| CliError::io(format!("the secret could not be read: {e}")))?;
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(usage("the secret is empty"));
    }
    if let Some(kind) = kind {
        secret::check(kind, &text).map_err(usage)?;
    }
    Ok(text)
}

async fn channel(action: ChannelAction) -> Answered {
    match action {
        ChannelAction::Add {
            name,
            kind,
            file,
            secret: secret_name,
            to,
            secret_stdin,
        } => {
            let store = store()?;
            let path = jobs_path(&file, &store)?;
            let secret = secret_name.unwrap_or_else(|| name.clone());
            if (kind == "email") == to.is_empty() {
                return Err(usage("an email channel, and only that, needs --to"));
            }
            let channel = match kind.as_str() {
                "slack" => Channel::Slack {
                    secret: secret.clone(),
                },
                "teams" => Channel::Teams {
                    secret: secret.clone(),
                },
                "email" => Channel::Email {
                    secret: secret.clone(),
                    to,
                },
                _ => Channel::Webhook {
                    secret: secret.clone(),
                },
            };
            let before = edit::read(&path).map_err(CliError::io)?;
            let text = edit::put_channel(&before, &name, &channel).map_err(usage)?;
            if secret_stdin {
                let value = read_secret(Some(&kind))?;
                delivery::secret::store(&secret, &value).map_err(CliError::io)?;
            }
            write_edit(&store, &path, &before, &text)?;
            store.add_file(&path).map_err(CliError::io)?;
            let hint = if secret_stdin {
                String::new()
            } else {
                format!("\nSave its secret with: sqlly-cli jobs secret set {secret} --kind {kind}")
            };
            Ok((
                json!({ "channel": name, "kind": kind, "secret": secret, "file": path }),
                format!("Saved channel '{name}' in {}.{hint}", path.display()),
            ))
        }
        ChannelAction::Remove { name, file } => {
            let (_, path, _) = open(&file)?;
            let text = edit::read(&path).map_err(CliError::io)?;
            let text = edit::remove_channel(&text, &name).map_err(usage)?;
            edit::write(&path, &text).map_err(CliError::io)?;
            Ok((
                json!({ "channel": name }),
                format!("Removed channel '{name}'."),
            ))
        }
        ChannelAction::Test { name, file } => {
            let (_, _, jobs) = open(&file)?;
            let channel = jobs
                .channels
                .get(&name)
                .ok_or_else(|| CliError::not_found(format!("there is no channel '{name}'")))?;
            let message = Message {
                title: "SQLly test message".into(),
                markdown: "This channel works. Jobs that name it will send here.".into(),
                link: None,
                attachments: Vec::new(),
            };
            delivery::deliver(channel, &message)
                .await
                .map_err(|e| CliError::connection(e.to_string()))?;
            Ok((
                json!({ "channel": name, "sent": true }),
                format!("Sent a test message to '{name}'."),
            ))
        }
    }
}

fn secret_action(action: SecretAction) -> Answered {
    match action {
        SecretAction::Set { name, kind } => {
            secret::check_name(&name).map_err(usage)?;
            let value = read_secret(kind.as_deref())?;
            secret::store(&name, &value).map_err(CliError::io)?;
            Ok((
                json!({ "secret": name, "saved": true }),
                format!("Saved the secret '{name}' in the credential store."),
            ))
        }
        SecretAction::Forget { name } => {
            secret::forget(&name).map_err(CliError::io)?;
            Ok((
                json!({ "secret": name, "saved": false }),
                format!("Removed the secret '{name}'."),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use sqlly_services::jobs::store::Sent;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        args: Args,
    }

    fn added(words: &[&str]) -> Result<Job, String> {
        let words = ["jobs", "add", "late"].iter().chain(words);
        let parsed = Command::try_parse_from(words).map_err(|e| e.to_string())?;
        match parsed.args.action {
            Action::Add(args) => job_from(*args).map_err(|e| e.body.message),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_job_is_built_from_its_options() {
        let job = added(&[
            "--connection",
            "Dev",
            "--sql",
            "select 1",
            "--export",
            "parquet",
            "--output",
            "{job}.parquet",
            "--param",
            "region=007",
            "--secret-param",
            "pin=env:PIN",
            "--cron",
            "@daily",
            "--when",
            "total > 5",
            "--chart",
            "bar:day:total",
        ])
        .unwrap();
        assert!(matches!(
            job.task,
            Task::Export {
                format: ExportFormat::Parquet,
                ..
            }
        ));
        assert_eq!(job.params["region"], Parameter::Plain(json!("007")));
        assert_eq!(job.chart.unwrap().y, ["total"]);
        assert!(job.condition.is_some() && job.schedule.is_some());
        let command = added(&["--connection", "Dev", "--", "sync", "a", "--yes"]).unwrap();
        assert_eq!(
            command.task,
            Task::Command {
                args: vec!["sync".into(), "a".into(), "--yes".into()]
            }
        );
    }

    #[test]
    fn work_that_makes_no_sense_is_refused() {
        for words in [
            &[][..],
            &["--sql", "select 1", "--dump", "--output", "x"],
            &["--script", "a.sql", "--output", "x"],
            &["--sql", "select 1", "--option=--sqlcmd"],
        ] {
            assert!(added(words).is_err(), "{words:?}");
        }
    }

    #[test]
    fn a_secret_given_in_place_of_its_source_is_not_repeated() {
        let error = added(&["--sql", "select 1", "--secret-param", "pin=hunter2"]).unwrap_err();
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn a_yes_covers_only_what_was_shown() {
        let plan = || Plan {
            file: "sqlly-jobs.toml".into(),
            store: Store::at("data"),
            text: String::new(),
            data: json!({ "sha256": "ab" }),
        };
        assert!(as_shown(plan(), None).is_ok());
        assert!(as_shown(plan(), Some("ab".into())).is_ok());
        assert!(as_shown(plan(), Some("cd".into())).is_err());
    }

    #[test]
    fn removing_a_job_forgets_that_it_was_paused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("data"));
        let file = dir.path().join(FILE_NAME);
        std::fs::write(
            &file,
            "version = 1\n[jobs.late]\nconnection = \"Dev\"\ntask = { kind = \"query\", sql = \"select 1\" }\n",
        )
        .unwrap();
        let id = job_id(&file, "late");
        let mut state = store.state(&id).unwrap();
        state.paused = true;
        store.save_state(&id, &state).unwrap();
        let plan = Plan {
            file,
            store,
            text: String::new(),
            data: Value::Null,
        };
        remove("late", &plan).unwrap();
        assert!(!plan.store.state(&id).unwrap().paused);
    }

    #[test]
    fn one_damaged_state_does_not_hide_the_other_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("data"));
        let path = dir.path().join(FILE_NAME);
        let job = |name: &str| {
            format!(
                "[jobs.{name}]\nconnection = \"Dev\"\ntask = {{ kind = \"query\", sql = \"select 1\" }}\n"
            )
        };
        std::fs::write(&path, format!("version = 1\n{}{}", job("bad"), job("good"))).unwrap();
        let state = dir.path().join("data").join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(format!("{}.json", job_id(&path, "bad"))), "{").unwrap();
        let (data, text) = list_in(&store, FileArg { file: Some(path) }).unwrap();
        assert_eq!(data["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(data["jobs"][0]["name"], "good");
        let error = data["problems"][0]["error"].as_str().unwrap();
        assert!(
            error.contains("'bad'") && error.contains("damaged"),
            "{error}"
        );
        assert!(text.contains(error));
    }

    #[test]
    fn exit_codes_say_what_happened() {
        let record = |outcome, sent: &[&str]| Record {
            id: "r".into(),
            job: "late".into(),
            trigger: Trigger::Manual,
            started: Utc::now(),
            finished: Utc::now(),
            outcome,
            detail: None,
            rows: None,
            output: None,
            attempts: 1,
            missed: 0,
            after_interruption: false,
            deliveries: sent
                .iter()
                .map(|result| Sent {
                    channel: "ops".into(),
                    result: (*result).into(),
                    detail: None,
                })
                .collect(),
        };
        let code = |outcome, sent: &[&str], fail_on| {
            exit_code(&record(outcome, sent), Trigger::Manual, fail_on)
        };
        assert_eq!(code(Outcome::ConditionTrue, &["sent"], false), ExitCode::Ok);
        assert_eq!(
            code(Outcome::ConditionTrue, &["sent"], true),
            ExitCode::AssertionFailed
        );
        assert_eq!(
            code(Outcome::ConditionTrue, &["unknown"], true),
            ExitCode::Error
        );
        assert_eq!(
            code(Outcome::Unknown, &["sent"], false),
            ExitCode::NotProven
        );
        assert_eq!(code(Outcome::Refused, &[], false), ExitCode::PolicyRefused);
        assert_eq!(code(Outcome::SkippedOverlap, &[], false), ExitCode::Error);
    }
}
