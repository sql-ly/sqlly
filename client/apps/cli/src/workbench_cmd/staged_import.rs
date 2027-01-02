//! `sqlly-cli staged-import`: check a file in a staging area, then load the
//! rows that pass. Without `--yes` it prints the plan and changes nothing.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_core::{ConnectionProfile, ConnectionRoute};
use sqlly_services::audit_trail::AuditAction;
use sqlly_services::staged_import::load::{
    LoadOptions, LoadReport, Whereabouts, blocked, load, whereabouts,
};
use sqlly_services::staged_import::source::Overrides;
use sqlly_services::staged_import::stage::{
    ConnectionRef, RowRange, RowState, discard, list, stage_dir,
};
use sqlly_services::staged_import::target::{self, TargetShape};
use sqlly_services::staged_import::template::{Drift, Template, find_saved};
use sqlly_services::staged_import::{
    DateOrder, ImportError, NumberStyle, Settings, Stage, TargetTable, Totals, ValueType, inspect,
    record_in_audit_trail, stage_file,
};
use sqlly_services::transfer::sink::open_sink;
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{
    StoreFile, apply_database_override, inherited_approved_changes, inherited_rollback,
    inherited_safety, load_store, refuse_unknown_group, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode, emit, emit_incomplete};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show how a file would be read: format, columns, types and the evidence.
    Inspect(InspectArgs),
    /// Check a file and load the rows that pass. Prints the plan without --yes.
    Run(Box<RunArgs>),
    /// Go on with an import that was interrupted or has rows left.
    Resume(ResumeArgs),
    /// List the imports kept on this computer.
    List,
    /// Delete the staging copy of an import. The table is not touched.
    Discard {
        /// Import id from `list`.
        id: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum YesNo {
    Yes,
    No,
}

impl YesNo {
    fn yes(self) -> bool {
        matches!(self, Self::Yes)
    }
}

#[derive(Debug, clap::Args)]
struct ReadArgs {
    /// Column separator: one character, or `tab`.
    #[arg(long)]
    delimiter: Option<String>,
    /// Text encoding, such as utf-8 or windows-1252.
    #[arg(long)]
    encoding: Option<String>,
    /// Excel sheet name. The first sheet when left out.
    #[arg(long)]
    sheet: Option<String>,
    /// Whether the first row names the columns.
    #[arg(long, value_enum)]
    header: Option<YesNo>,
    /// Lines to leave out above the table.
    #[arg(long)]
    skip_rows: Option<u32>,
}

#[derive(Debug, clap::Args)]
struct InspectArgs {
    file: PathBuf,
    #[command(flatten)]
    read: ReadArgs,
}

#[derive(Debug, clap::Args)]
struct RunArgs {
    file: PathBuf,
    /// Saved connection name or id.
    #[arg(long)]
    connection: String,
    #[arg(long)]
    database: Option<String>,
    /// Target table, as `table` or `schema.table`.
    #[arg(long, required_unless_present = "template")]
    table: Option<String>,
    /// Create the table. It must not exist yet.
    #[arg(long)]
    create: bool,
    /// Saved template name, or a template JSON file.
    #[arg(long)]
    template: Option<String>,
    #[command(flatten)]
    read: ReadArgs,
    /// Send a file column to a table column, or leave it out with `-`.
    #[arg(long = "map", value_name = "COLUMN=TARGET")]
    maps: Vec<String>,
    /// Type of a column in a new table: text, int, decimal, float, bool,
    /// date, datetime, datetimetz or uuid.
    #[arg(long = "type", value_name = "COLUMN=TYPE")]
    types: Vec<String>,
    /// Read dates like 03/04/2024 `day-first` or `month-first`. Use `*` for
    /// every date column.
    #[arg(long = "date-order", value_name = "COLUMN=ORDER")]
    date_orders: Vec<String>,
    /// Decimal mark of a number column: `point` or `comma`.
    #[arg(long = "number", value_name = "COLUMN=MARK")]
    numbers: Vec<String>,
    /// Read plain numbers in a date column as Excel dates: `yes` or `no`.
    #[arg(long = "serial-dates", value_name = "COLUMN=ANSWER")]
    serial_dates: Vec<String>,
    /// One more unquoted text that means NULL.
    #[arg(long = "null", value_name = "TEXT")]
    nulls: Vec<String>,
    /// Keep empty cells as empty text in text columns instead of NULL.
    #[arg(long)]
    keep_empty: bool,
    /// Take rows that are too short, with NULL for what is missing.
    #[arg(long)]
    fill_short_rows: bool,
    /// Read Excel error cells as NULL.
    #[arg(long)]
    errors_as_null: bool,
    #[command(flatten)]
    load: LoadArgs,
}

#[derive(Debug, clap::Args)]
struct LoadArgs {
    /// Rows in one transaction.
    #[arg(long, default_value_t = 1000)]
    chunk_rows: usize,
    /// Do not keep a receipt table during the load. An interrupted chunk may
    /// then stay uncertain.
    #[arg(long)]
    no_receipts: bool,
    /// Write the quarantined rows and their reasons to this new CSV file.
    #[arg(long)]
    quarantine: Option<PathBuf>,
    /// Exit with code 4 when rows are quarantined.
    #[arg(long)]
    fail_on_quarantine: bool,
    /// Do it. Without this only the plan is printed.
    #[arg(long)]
    yes: bool,
}

#[derive(Debug, clap::Args)]
struct ResumeArgs {
    /// Import id from `list`.
    id: String,
    /// Settle the rows nobody is sure about, after you looked in the table:
    /// `yes` if they are there, `no` to send them again.
    #[arg(long, value_enum)]
    unsure_are_in_table: Option<YesNo>,
    /// Try the rows again that the database refused.
    #[arg(long)]
    retry_refused: bool,
    #[command(flatten)]
    load: LoadArgs,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let cancel = CancellationToken::new();
    let on_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_signal.cancel();
        }
    });
    match args.command {
        Command::Inspect(args) => finish(json, run_inspect(args).await),
        Command::List => finish(json, run_list()),
        Command::Discard { id } => finish(json, run_discard(&id)),
        Command::Run(args) => match run_file(*args, &cancel).await {
            Ok(outcome) => outcome.emit(json),
            Err(error) => emit(json, None, Err(error)),
        },
        Command::Resume(args) => match run_resume(args, &cancel).await {
            Ok(outcome) => outcome.emit(json),
            Err(error) => emit(json, None, Err(error)),
        },
    }
}

fn finish(json: bool, result: Result<(String, Value), CliError>) -> ExitCode {
    match result {
        Ok((text, data)) => emit(json, Some(text), Ok(data)),
        Err(error) => emit(json, None, Err(error)),
    }
}

/// Text and data, with an error when the command did not do all of its work.
struct Outcome {
    text: String,
    data: Value,
    error: Option<CliError>,
}

impl Outcome {
    fn emit(self, json: bool) -> ExitCode {
        match self.error {
            Some(error) => emit_incomplete(json, &self.text, self.data, error),
            None => emit(json, Some(self.text), Ok(self.data)),
        }
    }
}

fn cancelled() -> CliError {
    let mut error = CliError::cancelled("stopped at your request");
    error.exit = ExitCode::Cancelled;
    error
}

fn failed(error: ImportError) -> CliError {
    if error.is_cancelled() {
        cancelled()
    } else {
        CliError::io(error.to_string())
    }
}

/// Run file and SQLite work away from the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ImportError> + Send + 'static,
) -> Result<T, CliError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CliError::internal(error.to_string()))?
        .map_err(failed)
}

fn overrides(read: &ReadArgs) -> Result<Overrides, CliError> {
    let delimiter = match read.delimiter.as_deref() {
        None => None,
        Some("tab" | "\\t") => Some('\t'),
        Some(text) => {
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(one), None) => Some(one),
                _ => return Err(CliError::usage("--delimiter takes one character, or tab")),
            }
        }
    };
    Ok(Overrides {
        encoding: read.encoding.clone(),
        delimiter,
        has_header: read.header.map(YesNo::yes),
        skip_rows: read.skip_rows,
        sheet: read.sheet.clone(),
    })
}

/// `other` where `first` says nothing.
fn merged(first: Overrides, other: Overrides) -> Overrides {
    Overrides {
        encoding: first.encoding.or(other.encoding),
        delimiter: first.delimiter.or(other.delimiter),
        has_header: first.has_header.or(other.has_header),
        skip_rows: first.skip_rows.or(other.skip_rows),
        sheet: first.sheet.or(other.sheet),
    }
}

async fn run_inspect(args: InspectArgs) -> Result<(String, Value), CliError> {
    let overrides = overrides(&args.read)?;
    let file = args.file;
    let found = blocking(move || inspect(&file, &overrides)).await?;
    let evidence: Vec<String> = found.evidence.iter().map(ToString::to_string).collect();
    let mut text = String::new();
    for line in &evidence {
        let _ = writeln!(text, "{line}");
    }
    let _ = writeln!(text, "Columns: {}", found.columns.join(", "));
    if found.sheets.len() > 1 {
        let _ = writeln!(text, "Sheets: {}", found.sheets.join(", "));
    }
    if found.unsure {
        let _ = writeln!(text, "Part of this is a guess. Check it before you load.");
    }
    let preview: Vec<Value> = found
        .preview
        .iter()
        .take(20)
        .map(|row| {
            json!({
                "line": row.line,
                "cells": row.cells.iter().map(|cell| cell.shown()).collect::<Vec<_>>(),
                "fault": row.fault.as_ref().map(|fault| fault.message().to_string()),
            })
        })
        .collect();
    let data = json!({
        "format": found.format,
        "columns": found.columns,
        "sheets": found.sheets,
        "evidence": evidence,
        "unsure": found.unsure,
        "preview": preview,
    });
    Ok((text.trim_end().to_string(), data))
}

fn run_list() -> Result<(String, Value), CliError> {
    let dir = stage_dir().map_err(failed)?;
    let imports = list(&dir).map_err(failed)?;
    let mut text = String::new();
    if imports.is_empty() {
        text.push_str("No staged imports on this computer.");
    }
    let mut data = Vec::new();
    for import in &imports {
        let _ = writeln!(
            text,
            "{}  {}  {} -> {}  {}",
            import.id,
            import.created,
            import.file,
            import.target,
            if import.complete {
                totals_text(&import.totals)
            } else {
                "reading was interrupted, discard it".to_string()
            }
        );
        data.push(json!({
            "id": import.id,
            "created": import.created,
            "file": import.file,
            "target": import.target,
            "connection": import.connection.name,
            "complete": import.complete,
            "totals": import.totals,
        }));
    }
    Ok((text.trim_end().to_string(), json!({ "imports": data })))
}

fn run_discard(id: &str) -> Result<(String, Value), CliError> {
    let dir = stage_dir().map_err(failed)?;
    discard(&dir, id).map_err(failed)?;
    Ok((format!("Discarded {id}."), json!({ "discarded": id })))
}

/// The connection to load into, or why the command line may not write there.
fn writable(store: &StoreFile, profile: &ConnectionProfile) -> Result<(), CliError> {
    refuse_unknown_group(store, profile)?;
    let (production, select_only) = inherited_safety(store, profile);
    if production {
        return Err(CliError::policy(
            "writes are refused on production connections from the CLI",
            Some(
                "use the app's production unlock, or run against a non-production connection"
                    .into(),
            ),
        ));
    }
    if select_only {
        return Err(CliError::policy(
            "this connection only allows SELECT",
            Some("change the setting in the app, or pick another connection".into()),
        ));
    }
    if inherited_approved_changes(store, profile) {
        return Err(CliError::policy(
            sqlly_intel::query::safety::APPROVED_CHANGES_REFUSAL,
            Some("prepare the change as a request with `sqlly-cli change`".into()),
        ));
    }
    if inherited_rollback(store, profile) {
        return Err(CliError::policy(
            "this connection rolls everything back, so nothing would be loaded",
            None,
        ));
    }
    if matches!(profile.route, ConnectionRoute::ViaRelay { .. }) {
        return Err(CliError::policy(
            "staged import needs a direct connection, and this one goes through a relay",
            None,
        ));
    }
    if !target::supports(profile.database_type) {
        return Err(CliError::usage(format!(
            "staged import cannot load into {} yet",
            profile.database_type.display_name()
        )));
    }
    Ok(())
}

fn split_table(text: &str, profile: &ConnectionProfile) -> Result<TargetTable, CliError> {
    let (schema, table) = match text.trim().rsplit_once('.') {
        Some((schema, table)) => (schema.to_string(), table.to_string()),
        None => (target::default_schema(profile), text.trim().to_string()),
    };
    if table.is_empty() {
        return Err(CliError::usage("--table needs a table name"));
    }
    Ok(TargetTable {
        schema,
        table,
        create: false,
    })
}

fn load_template(name: &str) -> Result<Template, CliError> {
    let path = Path::new(name);
    if path.is_file() {
        let text = std::fs::read_to_string(path).map_err(|e| CliError::io(e.to_string()))?;
        return serde_json::from_str(&text)
            .map_err(|e| CliError::usage(format!("{name} is not a template: {e}")));
    }
    let saved = dirs::data_dir()
        .map(|dir| dir.join("SQLLY").join("import-profiles.json"))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .ok_or_else(|| CliError::not_found("no templates are saved on this computer"))?;
    find_saved(&saved, name)
        .map_err(|e| CliError::io(format!("the saved templates could not be read: {e}")))?
        .ok_or_else(|| CliError::not_found(format!("there is no template named {name}")))
}

/// The columns `name` stands for: one by name, or all with `*`.
fn columns_named(settings: &Settings, name: &str) -> Result<Vec<usize>, CliError> {
    if name == "*" {
        return Ok((0..settings.columns.len()).collect());
    }
    settings
        .columns
        .iter()
        .position(|plan| plan.source.eq_ignore_ascii_case(name))
        .map(|at| vec![at])
        .ok_or_else(|| {
            let known: Vec<&str> = settings.columns.iter().map(|c| c.source.as_str()).collect();
            CliError::usage(format!(
                "the file has no column {name}. It has: {}",
                known.join(", ")
            ))
        })
}

fn pair<'a>(flag: &str, text: &'a str) -> Result<(&'a str, &'a str), CliError> {
    text.rsplit_once('=')
        .map(|(column, value)| (column.trim(), value.trim()))
        .filter(|(column, value)| !column.is_empty() && !value.is_empty())
        .ok_or_else(|| CliError::usage(format!("--{flag} takes COLUMN=VALUE, not {text}")))
}

fn apply_flags(
    args: &RunArgs,
    settings: &mut Settings,
    stage: &Stage,
    shape: &TargetShape,
    profile: &ConnectionProfile,
) -> Result<(), CliError> {
    for text in &args.types {
        if !settings.target.create {
            return Err(CliError::usage(
                "--type only works with --create: an existing table already has its types",
            ));
        }
        let (column, value) = pair("type", text)?;
        let ty = ValueType::from_id(value)
            .ok_or_else(|| CliError::usage(format!("there is no column type {value}")))?;
        for at in columns_named(settings, column)? {
            stage.profiles()[at].retype(&mut settings.columns[at], ty);
        }
    }
    for text in &args.maps {
        let (column, value) = pair("map", text)?;
        for at in columns_named(settings, column)? {
            let plan = &mut settings.columns[at];
            if value == "-" {
                plan.target = None;
            } else if settings.target.create {
                plan.target = Some(value.to_string());
            } else {
                let found = shape
                    .columns
                    .iter()
                    .find(|known| known.name.eq_ignore_ascii_case(value))
                    .ok_or_else(|| CliError::usage(format!("the table has no column {value}")))?;
                target::fit_to(plan, found, &stage.profiles()[at], profile.database_type);
            }
        }
    }
    for text in &args.date_orders {
        let (column, value) = pair("date-order", text)?;
        let order = match value {
            "day-first" => DateOrder::DayFirst,
            "month-first" => DateOrder::MonthFirst,
            _ => {
                return Err(CliError::usage(
                    "--date-order takes day-first or month-first",
                ));
            }
        };
        for at in columns_named(settings, column)? {
            if settings.columns[at].ty.is_date() {
                settings.columns[at].date_order = Some(order);
            }
        }
    }
    for text in &args.numbers {
        let (column, value) = pair("number", text)?;
        let style = match value {
            "point" => NumberStyle::Point,
            "comma" => NumberStyle::Comma,
            _ => return Err(CliError::usage("--number takes point or comma")),
        };
        for at in columns_named(settings, column)? {
            if settings.columns[at].ty.is_number() {
                settings.columns[at].number = Some(style);
            }
        }
    }
    for text in &args.serial_dates {
        let (column, value) = pair("serial-dates", text)?;
        let answer = match value {
            "yes" => true,
            "no" => false,
            _ => return Err(CliError::usage("--serial-dates takes yes or no")),
        };
        for at in columns_named(settings, column)? {
            if settings.columns[at].ty.is_date() {
                settings.columns[at].serial_dates = Some(answer);
            }
        }
    }
    Ok(())
}

async fn run_file(args: RunArgs, cancel: &CancellationToken) -> Result<Outcome, CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, &args.connection)?;
    let profile = apply_database_override(profile, args.database.clone())?;
    writable(&store, &profile)?;
    refuse_existing_file(&args.load)?;
    let template = args.template.as_deref().map(load_template).transpose()?;

    let read = merged(
        overrides(&args.read)?,
        template
            .as_ref()
            .map(|t| Overrides::from_format(&t.format))
            .unwrap_or_default(),
    );
    let dir = stage_dir().map_err(failed)?;
    let file = args.file.clone();
    let stop = cancel.clone();
    let (stage, evidence) = blocking(move || {
        let found = inspect(&file, &read)?;
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut stage = Stage::create(&dir, &name, &found.format)?;
        let result = stage_file(&file, &found.format, &mut stage, &stop, &mut |rows| {
            if rows % 100_000 == 0 && rows > 0 {
                eprintln!("staged-import: {rows} rows read");
            }
        })
        .and_then(|()| stage.prepare(found.epoch_1904, &stop));
        if let Err(error) = result {
            throw_away(stage);
            return Err(error);
        }
        Ok((stage, found.evidence))
    })
    .await?;

    let mut stage = stage;
    let planned = plan(&args, &mut stage, &profile, template.as_ref(), cancel).await;
    let (shape, drift) = match planned {
        Ok(planned) => planned,
        Err(error) => {
            throw_away(stage);
            return Err(error);
        }
    };

    let mut text = String::new();
    for line in &evidence {
        let _ = writeln!(text, "{line}");
    }
    let (plan_text, mut data) = describe_plan(&stage, &profile, &drift)?;
    text.push_str(&plan_text);
    data["evidence"] = json!(evidence.iter().map(ToString::to_string).collect::<Vec<_>>());

    let questions: Vec<String> = stage
        .questions()
        .iter()
        .map(|question| question.text.to_string())
        .collect();
    if !args.load.yes {
        let _ = write!(text, "Nothing was loaded. Add --yes to load.");
        throw_away(stage);
        return Ok(Outcome {
            text,
            data,
            error: None,
        });
    }
    if !questions.is_empty() {
        throw_away(stage);
        return Ok(Outcome {
            text,
            data,
            error: Some(CliError::usage(format!(
                "nothing was loaded; answer these with --date-order, --number or --serial-dates: {}",
                questions.join(" ")
            ))),
        });
    }
    eprintln!("{text}");
    run_load(stage, &profile, &args.load, &shape, cancel).await
}

/// Drop a staging area that will not be used again.
fn throw_away(stage: Stage) {
    let id = stage.id().to_string();
    let dir = stage.path().parent().map(Path::to_path_buf);
    drop(stage);
    if let Some(dir) = dir
        && let Err(error) = discard(&dir, &id)
    {
        eprintln!("staged-import: the staging copy {id} could not be deleted: {error}");
    }
}

fn refuse_existing_file(args: &LoadArgs) -> Result<(), CliError> {
    match &args.quarantine {
        Some(path) if path.exists() => Err(CliError::usage(format!(
            "{} already exists",
            path.display()
        ))),
        _ => Ok(()),
    }
}

/// Settle where every column goes. Reads the target's columns, changes
/// nothing in the database.
async fn plan(
    args: &RunArgs,
    stage: &mut Stage,
    profile: &ConnectionProfile,
    template: Option<&Template>,
    cancel: &CancellationToken,
) -> Result<(TargetShape, Drift), CliError> {
    let db = profile.database_type;
    // Rules first: they decide what the columns hold.
    let mut settings = stage.settings().clone();
    let epoch_1904 = settings.rules.epoch_1904;
    if let Some(template) = template {
        settings.rules = template.settings.rules.clone();
        settings.rules.epoch_1904 = epoch_1904;
    }
    for token in &args.nulls {
        if !settings.rules.null_tokens.contains(token) {
            settings.rules.null_tokens.push(token.clone());
        }
    }
    settings.rules.empty_is_null &= !args.keep_empty;
    settings.rules.fill_short_rows |= args.fill_short_rows;
    settings.rules.errors_as_null |= args.errors_as_null;
    let rules = settings.rules.clone();
    if rules != stage.settings().rules {
        stage.apply(settings, cancel).map_err(failed)?;
    }

    let (mut settings, drift) = match template {
        Some(template) => template.apply(stage.profiles(), epoch_1904),
        None => {
            let mut settings = stage.settings().clone();
            settings.columns = stage.profiles().iter().map(|p| p.suggest()).collect();
            (settings, Drift::default())
        }
    };
    settings.rules = rules;
    if let Some(table) = &args.table {
        settings.target = split_table(table, profile)?;
    }

    let services = sqlly_services::Services::new();
    let shape = target::describe(services.queries.clone(), profile, &settings.target, cancel)
        .await
        .map_err(failed)?;
    if args.create && shape.exists() {
        return Err(CliError::usage(format!(
            "{} already exists. Leave out --create to load into it.",
            settings.target.label()
        )));
    }
    // A template that created the table once loads into it from then on.
    settings.target.create =
        !shape.exists() && (args.create || template.is_some_and(|t| t.settings.target.create));
    if !shape.exists() && !settings.target.create {
        return Err(CliError::not_found(format!(
            "there is no table {}. Add --create to create it.",
            settings.target.label()
        )));
    }
    if settings.target.create {
        for plan in &mut settings.columns {
            plan.native = None;
        }
    } else if template.is_some() {
        let missing = target::refit(&mut settings, stage.profiles(), &shape, db);
        if !missing.is_empty() {
            return Err(CliError::usage(format!(
                "the template uses columns the table does not have: {}",
                missing.join(", ")
            )));
        }
    } else {
        target::map_to_existing(&mut settings, stage.profiles(), &shape, db);
    }
    apply_flags(args, &mut settings, stage, &shape, profile)?;
    if let Some(problem) = settings.problem() {
        return Err(CliError::usage(problem.to_string()));
    }
    if !settings.target.create {
        let unfilled = target::unfilled(&settings, &shape);
        if !unfilled.is_empty() {
            return Err(CliError::usage(format!(
                "the table needs a value for {} and nothing in the file goes there. Use --map.",
                unfilled.join(", ")
            )));
        }
    }
    stage.apply(settings, cancel).map_err(failed)?;
    stage
        .set_connection(&ConnectionRef {
            id: profile.id.0.to_string(),
            name: profile.name.clone(),
            database: profile.database.clone(),
        })
        .map_err(failed)?;
    Ok((shape, drift))
}

fn totals_text(totals: &Totals) -> String {
    let mut text = format!(
        "{} read = {} loaded + {} quarantined + {} skipped",
        totals.read, totals.loaded, totals.quarantined, totals.skipped
    );
    if totals.waiting > 0 {
        let _ = write!(text, " + {} waiting", totals.waiting);
    }
    if totals.unsure > 0 {
        let _ = write!(text, " + {} not certain", totals.unsure);
    }
    text
}

fn describe_plan(
    stage: &Stage,
    profile: &ConnectionProfile,
    drift: &Drift,
) -> Result<(String, Value), CliError> {
    let settings = stage.settings();
    let db = profile.database_type;
    let totals = stage.totals().map_err(failed)?;
    let mut text = String::new();
    let mut columns = Vec::new();
    let _ = writeln!(
        text,
        "Target: {} on {}{}",
        settings.target.label(),
        profile.name,
        if settings.target.create {
            ", a new table"
        } else {
            ""
        }
    );
    for (plan, profile) in settings.columns.iter().zip(stage.profiles()) {
        let evidence: Vec<String> = profile
            .evidence(plan)
            .iter()
            .map(ToString::to_string)
            .collect();
        match &plan.target {
            Some(target) => {
                let native = target::native_type(plan, db);
                let _ = writeln!(
                    text,
                    "  {} -> {target} {native}. {}",
                    plan.source,
                    evidence.join(" ")
                );
                columns.push(json!({
                    "source": plan.source, "target": target, "type": plan.ty.id(),
                    "native": native, "evidence": evidence,
                }));
            }
            None => {
                let _ = writeln!(text, "  {} is left out", plan.source);
                columns.push(json!({ "source": plan.source, "target": null }));
            }
        }
    }
    for name in &drift.missing {
        let _ = writeln!(
            text,
            "The template expects a column {name}, which the file lacks."
        );
    }
    for name in &drift.new {
        let _ = writeln!(text, "The template does not know the column {name}.");
    }
    let caveats: Vec<String> = target::caveats(settings, stage.profiles(), db)
        .iter()
        .chain(&stage.lists().map_err(failed)?.message())
        .map(ToString::to_string)
        .collect();
    for caveat in &caveats {
        let _ = writeln!(text, "{caveat}");
    }
    let questions: Vec<String> = stage
        .questions()
        .iter()
        .map(|question| question.text.to_string())
        .collect();
    for question in &questions {
        let _ = writeln!(text, "Open question: {question}");
    }
    let mut reasons = Vec::new();
    for (column, reason, rows) in stage.reason_counts(20).map_err(failed)? {
        let column = column.and_then(|at| stage.columns().get(at));
        let _ = writeln!(
            text,
            "  {rows} rows: {}{}",
            column.map(|c| format!("{c}: ")).unwrap_or_default(),
            reason.message()
        );
        reasons.push(json!({
            "column": column, "reason": reason.message().to_string(), "rows": rows,
        }));
    }
    let _ = writeln!(text, "{}", totals_text(&totals));
    let create = settings
        .target
        .create
        .then(|| target::create_sql(settings, db));
    if let Some(ddl) = &create {
        let _ = writeln!(text, "{ddl}");
    }
    let data = json!({
        "id": stage.id(),
        "target": settings.target.label(),
        "create_sql": create,
        "columns": columns,
        "template_missing": drift.missing,
        "template_new": drift.new,
        "caveats": caveats,
        "questions": questions,
        "reasons": reasons,
        "totals": totals,
    });
    Ok((text, data))
}

async fn run_resume(args: ResumeArgs, cancel: &CancellationToken) -> Result<Outcome, CliError> {
    let store = load_store(&store_path())?;
    refuse_existing_file(&args.load)?;
    let dir = stage_dir().map_err(failed)?;
    let mut stage = Stage::open(&dir, &args.id).map_err(failed)?;
    let saved = stage.connection().map_err(failed)?;
    if saved.id.is_empty() {
        return Err(CliError::usage(
            "this import has no connection yet. Open it in the app.",
        ));
    }
    let profile = resolve_connection(&store, &saved.id)?;
    let profile = apply_database_override(profile, saved.database.clone())?;
    writable(&store, &profile)?;
    let services = sqlly_services::Services::new();
    let shape = target::describe(
        services.queries.clone(),
        &profile,
        &stage.settings().target,
        cancel,
    )
    .await
    .map_err(failed)?;

    if !args.load.yes {
        let (mut text, mut data) = describe_plan(&stage, &profile, &Drift::default())?;
        let places = whereabouts(&stage).map_err(failed)?;
        text.push_str(&places_text(&places));
        data["loaded_lines"] = json!(places.loaded);
        data["unsure_lines"] = json!(places.unsure);
        let _ = write!(text, "Nothing was changed. Add --yes to go on.");
        return Ok(Outcome {
            text,
            data,
            error: None,
        });
    }
    if let Some(answer) = args.unsure_are_in_table {
        stage.settle_by_hand(answer.yes()).map_err(failed)?;
    }
    if args.retry_refused {
        stage.retry_refused(cancel).map_err(failed)?;
    }
    if let Some(problem) = blocked(&stage) {
        return Err(CliError::usage(problem.to_string()));
    }
    run_load(stage, &profile, &args.load, &shape, cancel).await
}

fn range_text(range: &RowRange) -> String {
    if range.first_line == range.last_line {
        range.first_line.to_string()
    } else {
        format!("{}-{}", range.first_line, range.last_line)
    }
}

fn places_text(places: &Whereabouts) -> String {
    let mut text = String::new();
    let shown = |ranges: &[RowRange]| ranges.iter().map(range_text).collect::<Vec<_>>().join(", ");
    if !places.loaded.is_empty() {
        let _ = write!(text, "In the table, by line: {}", shown(&places.loaded));
        let more = places
            .loaded_runs
            .saturating_sub(places.loaded.len() as u64);
        if more > 0 {
            let _ = write!(text, " and {more} more ranges");
        }
        text.push('\n');
    }
    if !places.unsure.is_empty() {
        let _ = writeln!(text, "Not certain, by line: {}", shown(&places.unsure));
    }
    text
}

async fn run_load(
    mut stage: Stage,
    profile: &ConnectionProfile,
    args: &LoadArgs,
    shape: &TargetShape,
    cancel: &CancellationToken,
) -> Result<Outcome, CliError> {
    let id = stage.id().to_string();
    let kept = |error: CliError| {
        eprintln!("staged-import: the import is kept as {id}");
        error
    };
    let mut sink = open_sink(profile)
        .await
        .map_err(|error| kept(CliError::from(error)))?;
    let options = LoadOptions {
        chunk_rows: args.chunk_rows,
        receipts: !args.no_receipts,
        table_exists: shape.exists(),
    };
    let before = stage.totals().map_err(failed)?.loaded;
    let mut last = std::time::Instant::now();
    let report = load(&mut stage, &mut sink, options, cancel, &mut |totals| {
        if last.elapsed().as_secs() >= 2 {
            last = std::time::Instant::now();
            eprintln!("staged-import: {}", totals_text(&totals));
        }
    })
    .await
    .map_err(|error| kept(failed(error)))?;
    outcome(stage, profile, args, report, before)
}

fn outcome(
    stage: Stage,
    profile: &ConnectionProfile,
    args: &LoadArgs,
    report: LoadReport,
    loaded_before: u64,
) -> Result<Outcome, CliError> {
    let totals = report.totals;
    let label = stage.settings().target.label();
    let connection = stage.connection().map_err(failed)?;
    let mut warnings: Vec<String> = report.warnings.iter().map(ToString::to_string).collect();
    if let Err(error) = record_in_audit_trail(
        AuditAction::Query,
        &connection,
        label.clone(),
        totals.loaded.saturating_sub(loaded_before),
    ) {
        warnings.push(error.to_string());
    }

    let mut text = format!("{label} on {}\n{}\n", profile.name, totals_text(&totals));
    text.push_str(&places_text(&Whereabouts {
        loaded: report.loaded.clone(),
        loaded_runs: report.loaded_runs,
        unsure: report.unsure.clone(),
    }));

    let mut exported = None;
    let mut export_error = None;
    if let Some(path) = args.quarantine.as_ref().filter(|_| totals.quarantined > 0) {
        match export_quarantine(&stage, path) {
            Ok(rows) => {
                let _ = writeln!(
                    text,
                    "{rows} quarantined rows written to {}",
                    path.display()
                );
                exported = Some(path.display().to_string());
                if let Err(error) = record_in_audit_trail(
                    AuditAction::Export,
                    &connection,
                    path.display().to_string(),
                    rows,
                ) {
                    warnings.push(error.to_string());
                }
            }
            Err(error) => export_error = Some(error),
        }
    }

    let id = stage.id().to_string();
    // Kept while there is something left to do or to look up.
    let done = totals.settled()
        && report.stopped.is_none()
        && report.receipt_left.is_none()
        && (totals.quarantined == 0 || exported.is_some());
    if done {
        throw_away(stage);
    } else {
        let _ = writeln!(
            text,
            "Kept as {id}. Go on with `staged-import resume {id}`."
        );
    }
    for warning in &warnings {
        let _ = writeln!(text, "Warning: {warning}");
    }

    let cancelled_by_user = report
        .stopped
        .as_ref()
        .is_some_and(|why| ImportError(why.clone()).is_cancelled());
    let error = if cancelled_by_user {
        Some(cancelled())
    } else if let Some(why) = &report.stopped {
        Some(CliError::sql(why.to_string()))
    } else if let Some(error) = export_error {
        Some(error)
    } else if totals.unsure > 0 {
        Some(CliError::sql(format!(
            "{} rows may or may not be in the table. Look, then use `staged-import resume {id} --unsure-are-in-table yes` or `no`.",
            totals.unsure
        )))
    } else if args.fail_on_quarantine && totals.quarantined > 0 {
        let mut error = CliError::sql(format!("{} rows are quarantined", totals.quarantined));
        error.exit = ExitCode::AssertionFailed;
        Some(error)
    } else {
        None
    };
    let data = json!({
        "id": (!done).then_some(id),
        "target": label,
        "created_table": report.created_table,
        "totals": totals,
        "loaded_lines": report.loaded,
        "loaded_ranges": report.loaded_runs,
        "unsure_lines": report.unsure,
        "quarantine_file": exported,
        "receipt_table": report.receipt_left,
        "warnings": warnings,
    });
    Ok(Outcome {
        text: text.trim_end().to_string(),
        data,
        error,
    })
}

fn export_quarantine(stage: &Stage, path: &Path) -> Result<u64, CliError> {
    let file = std::fs::File::create_new(path)
        .map_err(|e| CliError::io(format!("{}: {e}", path.display())))?;
    // Finish the file even after Ctrl+C stopped the load.
    stage
        .export(
            RowState::Quarantined,
            &mut std::io::BufWriter::new(file),
            &CancellationToken::new(),
        )
        .map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn the_plan_is_the_default_and_a_table_is_needed() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["x"][..], args].concat());
        let cli = parse(&["run", "a.csv", "--connection", "c", "--table", "t"]).unwrap();
        let Command::Run(run) = cli.args.command else {
            panic!("run");
        };
        assert!(!run.load.yes);
        assert_eq!(run.load.chunk_rows, 1000);
        assert!(parse(&["run", "a.csv", "--connection", "c"]).is_err());
        assert!(parse(&["run", "a.csv", "--connection", "c", "--template", "f"]).is_ok());
    }

    #[test]
    fn column_flags_split_at_the_last_equals_sign() {
        assert_eq!(pair("type", "a=b=int").unwrap(), ("a=b", "int"));
        assert!(pair("type", "a").is_err());
        assert!(pair("type", "=int").is_err());
    }

    #[test]
    fn the_totals_line_adds_up_in_words() {
        let totals = Totals {
            read: 10,
            loaded: 6,
            quarantined: 2,
            skipped: 1,
            waiting: 0,
            unsure: 1,
        };
        assert!(totals.adds_up());
        assert_eq!(
            totals_text(&totals),
            "10 read = 6 loaded + 2 quarantined + 1 skipped + 1 not certain"
        );
    }

    #[test]
    fn a_connection_that_may_not_write_is_refused() {
        let mut profile = ConnectionProfile::sql_login(
            "c",
            "localhost",
            "sa",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        let store = StoreFile {
            version: 1,
            profiles: vec![],
            environments: vec![],
            clients: vec![],
            projects: vec![],
            tunnel_profiles: vec![],
            groups_checked: true,
        };
        assert!(writable(&store, &profile).is_ok());
        profile.client = Some("Acme".into());
        let refused = writable(&store, &profile).unwrap_err();
        assert!(refused.body.message.contains("Acme"));
        profile.client = None;
        profile.block_all_but_select = true;
        assert!(writable(&store, &profile).is_err());
        profile.block_all_but_select = false;
        profile.environment = sqlly_core::ConnectionEnvironment::Production;
        assert!(writable(&store, &profile).is_err());
    }
}
