//! `sqlly-cli sync`: write a plan, try it out, run it, and check the result.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use sqlly_core::{DatabaseType, DisplayMessage};
use sqlly_services::Services;
use sqlly_services::datacompare::proof::doubt::connection_key;
use sqlly_services::datacompare::proof::plan::Endpoint;
use sqlly_services::datacompare::proof::reader::Side;
use sqlly_services::datacompare::proof::rules::Tolerances;
use sqlly_services::datacompare::proof::types::Dialect;
use sqlly_services::mcp::rules::{FileRules, RulesSource as _};
use sqlly_services::sync_job::go::{Consent, go};
use sqlly_services::sync_job::guard::{Light, Safety, guard};
use sqlly_services::sync_job::lock::{others_wait, unfit};
use sqlly_services::sync_job::plan::{
    Casing, Commit, Mask, Mode, SYNC_PLAN_VERSION, SyncPlan, SyncTable,
};
use sqlly_services::sync_job::profiles;
use sqlly_services::sync_job::prove::check_again;
use sqlly_services::sync_job::receipt::{Judged, Receipt, State};
use sqlly_services::sync_job::resolve::{End, candidates, others_changes};
use sqlly_services::sync_job::run::{
    Action, Ends, Found, OnStep, Phase, Preview, SyncError, look, preview,
};
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{
    StoreFile, apply_database_override, effective_database, inherited_approved_changes,
    inherited_rollback, inherited_safety, load_store, refuse_unknown_group, resolve_connection,
    store_path,
};
use crate::agent::{CliError, ExitCode, emit, print_json};

const PRODUCED_BY: &str = concat!("sqlly-cli ", env!("CARGO_PKG_VERSION"));

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: SyncAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum How {
    /// Add and update rows. Rows only the target has stay.
    Merge,
    /// Also remove rows the source does not have.
    Mirror,
    /// Remove every row, then copy.
    Replace,
}

#[derive(Debug, clap::Subcommand)]
enum SyncAction {
    /// Write a plan file for two saved connections, to review and edit.
    Plan(Box<PlanArgs>),
    /// Read both sides and show what a run would change. Writes nothing.
    Preview {
        /// Plan file, or the name of a saved sync profile.
        plan: String,
    },
    /// Run a plan, then compare both sides. Exit code: 0 matched, 1 stopped, 4 different, 5 not everything compared, 130 cancelled.
    Run {
        /// Plan file, or the name of a saved sync profile.
        plan: String,
        /// Write to the target. Without it the plan is only printed.
        #[arg(long)]
        yes: bool,
        /// Lock the target tables for this run, whatever the plan says. Everybody else who writes to them waits until it ends.
        #[arg(long)]
        lock_target: bool,
        /// Most rows the run may remove. One more and nothing is saved.
        #[arg(long, value_name = "ROWS", default_value_t = 0)]
        allow_deletes: u64,
        /// The target connection's name, needed when it is not marked as a test or development connection.
        #[arg(long, value_name = "NAME", default_value = "")]
        confirm_target: String,
        /// File to write the receipt to. One is always kept with the app's settings.
        #[arg(long, value_name = "FILE")]
        receipt: Option<PathBuf>,
        /// Exit with 0 when everything compared matched, though some columns were masked or left out.
        #[arg(long)]
        allow_uncompared: bool,
    },
    /// Compare the tables of a receipt again, as they are now. Only reads. Exit codes as for `run`.
    Verify {
        /// Receipt file.
        receipt: PathBuf,
        /// File to write the new receipt to.
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Exit with 0 when everything compared matched, though some columns were masked or left out.
        #[arg(long)]
        allow_uncompared: bool,
    },
    /// Show a receipt.
    Receipt {
        /// Receipt file.
        receipt: PathBuf,
    },
    /// List saved sync profiles.
    Profiles,
}

#[derive(Debug, clap::Args)]
struct PlanArgs {
    /// Saved connection to copy from.
    source: String,
    /// Saved connection to copy to.
    target: String,
    /// Plan file to write.
    #[arg(long, short)]
    output: PathBuf,
    /// Table to copy, as `schema.table` or its name alone; repeat for more.
    #[arg(long, value_name = "TABLE")]
    table: Vec<String>,
    /// Copy every table of the source.
    #[arg(long, conflicts_with_all = ["table", "query"])]
    all_tables: bool,
    /// Copy the rows of this SELECT into the table given with --into.
    #[arg(long, requires = "into", conflicts_with = "table")]
    query: Option<String>,
    /// Target table for --query, as `schema.table`.
    #[arg(long, value_name = "TABLE", requires = "query")]
    into: Option<String>,
    #[arg(long, value_enum, default_value_t = How::Merge)]
    mode: How,
    /// Create tables the target does not have.
    #[arg(long)]
    create: bool,
    /// Mask a column: `table.column=null`, `=hash`, or `=real` to copy what a masking rule would hide. Repeat for more.
    #[arg(long, value_name = "COLUMN=HOW")]
    mask: Vec<String>,
    /// Save each table on its own instead of all in one transaction.
    #[arg(long)]
    commit_per_table: bool,
    /// Lock the target tables while a run lasts. Everybody else who writes to them waits until it ends.
    #[arg(long, conflicts_with = "commit_per_table")]
    lock_target: bool,
    /// Confirm that both connections lead to different databases, where the servers do not say.
    #[arg(long)]
    different_databases: bool,
    #[arg(long)]
    source_database: Option<String>,
    #[arg(long)]
    target_database: Option<String>,
    /// Source schema to include; repeat for more.
    #[arg(long)]
    source_schema: Vec<String>,
    /// Target schema to include; repeat for more.
    #[arg(long)]
    target_schema: Vec<String>,
    /// Name of the plan. Default: the file's name.
    #[arg(long)]
    name: Option<String>,
    /// Also save it as a profile, to open in the app or run by name.
    #[arg(long)]
    save: bool,
    /// Replace an existing plan file.
    #[arg(long)]
    force: bool,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let result = match args.action {
        SyncAction::Plan(args) => draft(&args).await,
        SyncAction::Preview { plan } => try_out(&plan, json).await,
        SyncAction::Run {
            plan,
            yes,
            lock_target,
            allow_deletes,
            confirm_target,
            receipt,
            allow_uncompared,
        } => {
            let consent = Consent {
                typed_name: confirm_target,
                removals: allow_deletes,
            };
            let ran = match load_plan(&plan) {
                Ok(mut plan) => {
                    plan.lock_target |= lock_target;
                    execute(&plan, yes, &consent, receipt.as_deref(), json).await
                }
                Err(error) => Err(error),
            };
            return finish(ran, allow_uncompared, json);
        }
        SyncAction::Verify {
            receipt,
            output,
            allow_uncompared,
        } => {
            let checked = verify(&receipt, output.as_deref(), json).await;
            return finish(checked, allow_uncompared, json);
        }
        SyncAction::Receipt { receipt } => {
            load_receipt(&receipt).map(|receipt| (receipt.text(), json!(receipt.sealed())))
        }
        SyncAction::Profiles => list_profiles(),
    };
    match result {
        Ok((text, data)) => emit(json, Some(text), Ok(data)),
        Err(error) => emit(json, None, Err(error)),
    }
}

type Answer = Result<(String, serde_json::Value), CliError>;

fn finish(result: Result<Receipt, CliError>, allow_uncompared: bool, json: bool) -> ExitCode {
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(error) => return emit(json, None, Err(error)),
    };
    let exit = exit_code(&receipt, allow_uncompared);
    if json {
        print_json(&json!({"ok": exit == ExitCode::Ok, "data": receipt.sealed()}));
    } else {
        println!("{}", receipt.text());
    }
    exit
}

fn exit_code(receipt: &Receipt, allow_uncompared: bool) -> ExitCode {
    if receipt.cancelled {
        return ExitCode::Cancelled;
    }
    if receipt.state != State::Saved && !receipt.is_compared() {
        return ExitCode::Error;
    }
    match receipt.judge() {
        Judged::Matches => ExitCode::Ok,
        Judged::MatchesExcept { uncompared, .. } if uncompared.is_empty() || allow_uncompared => {
            ExitCode::Ok
        }
        Judged::Different { .. } => ExitCode::AssertionFailed,
        Judged::MatchesExcept { .. } | Judged::NotProven => ExitCode::NotProven,
    }
}

fn read(path: &Path) -> Result<String, CliError> {
    std::fs::read_to_string(path)
        .map_err(|error| CliError::io(format!("could not read {}: {error}", path.display())))
}

fn write(path: &Path, text: &str) -> Result<(), CliError> {
    profiles::write_whole(path, text)
        .map_err(|error| CliError::io(format!("could not write {}: {error}", path.display())))
}

fn load_receipt(path: &Path) -> Result<Receipt, CliError> {
    Receipt::from_json(&read(path)?).map_err(|error| CliError::usage(error.to_string()))
}

/// A file if there is one, else a saved profile.
fn load_plan(named: &str) -> Result<SyncPlan, CliError> {
    let path = Path::new(named);
    if path.is_file() {
        return SyncPlan::from_json(&read(path)?)
            .map_err(|error| CliError::usage(error.to_string()));
    }
    profiles::profile_dir()
        .and_then(|dir| profiles::find(&dir, named))
        .ok_or_else(|| {
            CliError::usage(format!(
                "there is no plan file and no readable sync profile named {named}"
            ))
        })
}

fn sync_error(error: SyncError) -> CliError {
    if error.is_cancelled() {
        let mut error = CliError::cancelled("stopped before anything was written");
        error.exit = ExitCode::Cancelled;
        return error;
    }
    let text = error.to_string();
    match error {
        SyncError::Read(_) => CliError::connection(text),
        SyncError::Refused(_) | SyncError::Data(_) => CliError::usage(text),
        SyncError::Write(_) => CliError::sql(text),
    }
}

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

/// Progress on standard error, at most one line per 100,000 rows.
fn steps(json: bool) -> OnStep {
    if json {
        return Arc::new(|_| {});
    }
    let last = AtomicU64::new(u64::MAX);
    Arc::new(move |step| {
        let mark = (step.rows / 100_000) * 8 + step.phase as u64;
        if last.swap(mark, Ordering::Relaxed) == mark {
            return;
        }
        let what = match step.phase {
            Phase::Locking => "locking",
            Phase::Reading => "reading",
            Phase::Writing => "writing",
            Phase::Removing => "removing",
            Phase::Saving => "saving",
            Phase::Proving => "comparing",
        };
        eprintln!("{what} {} ({} rows)", step.table, step.rows);
    })
}

fn side(
    store: &StoreFile,
    services: &Services,
    connection: &str,
    database: Option<String>,
) -> Result<(Side, String), CliError> {
    let profile = apply_database_override(resolve_connection(store, connection)?, database)?;
    let database = effective_database(&profile)?;
    let profile = apply_database_override(profile, Some(database.clone()))?;
    let engine = profile.database_type.display_name();
    let side =
        Side::new(profile, services.queries.clone(), FileRules.masking()).ok_or_else(|| {
            CliError::usage(format!(
                "{engine} is not supported by sync; use SQL Server, PostgreSQL, MySQL, MariaDB, Oracle or SQLite"
            ))
        })?;
    Ok((side, database))
}

struct Opened {
    ends: Ends,
    safety: Safety,
}

fn open(plan: &SyncPlan) -> Result<Opened, CliError> {
    let store = load_store(&store_path())?;
    let services = Services::new();
    let one = |end: &Endpoint| side(&store, &services, &end.connection, end.database.clone());
    let ends = Ends {
        source: one(&plan.source)?.0,
        target: one(&plan.target)?.0,
    };
    if let Err(refusal) = refuse_unknown_group(&store, &ends.target.profile) {
        // Looking at the differences is still possible.
        eprintln!("note: {}", refusal.body.message);
    }
    let (production, select_only) = inherited_safety(&store, &ends.target.profile);
    let safety = Safety {
        production,
        select_only: select_only || inherited_approved_changes(&store, &ends.target.profile),
        rolls_back: inherited_rollback(&store, &ends.target.profile),
    };
    Ok(Opened { ends, safety })
}

async fn see(plan: &SyncPlan, ends: &Ends, cancel: &CancellationToken) -> Result<Found, CliError> {
    let schemas = (&plan.source.schemas[..], &plan.target.schemas[..]);
    look(ends, schemas, plan.query.as_deref(), cancel)
        .await
        .map_err(sync_error)
}

/// `schema.table` or a bare name; a name with dots of its own wins over a
/// split.
fn named<'a>(tables: &'a [SyncTable], name: &str) -> Result<&'a SyncTable, CliError> {
    let whole = |t: &&SyncTable| t.source.to_string() == name;
    let bare = |t: &&SyncTable| t.source.table == name;
    let loose = |t: &&SyncTable| {
        t.source.to_string().eq_ignore_ascii_case(name) || t.source.table.eq_ignore_ascii_case(name)
    };
    for found in [
        tables.iter().filter(whole).collect::<Vec<_>>(),
        tables.iter().filter(bare).collect(),
        tables.iter().filter(loose).collect(),
    ] {
        match found[..] {
            [] => {}
            [one] => return Ok(one),
            _ => {
                return Err(CliError::usage(format!(
                    "{name} fits more than one source table; write it as schema.table"
                )));
            }
        }
    }
    Err(CliError::usage(format!("{name} is not on the source")))
}

fn mask_named(tables: &mut [SyncTable], spelled: &str) -> Result<(), CliError> {
    let wrong = || {
        CliError::usage(format!(
            "{spelled} is not table.column=null, table.column=hash or table.column=real"
        ))
    };
    let (column, how) = spelled.rsplit_once('=').ok_or_else(wrong)?;
    let mask = match how {
        "null" => Mask::Null,
        "hash" => Mask::Hash,
        "real" => Mask::Real,
        _ => return Err(wrong()),
    };
    let (table, column) = column.rsplit_once('.').ok_or_else(wrong)?;
    let source = named(tables, table)?.source.clone();
    for table in tables.iter_mut().filter(|t| t.source == source) {
        table.set_mask(column, Some(mask.clone()));
    }
    Ok(())
}

async fn draft(args: &PlanArgs) -> Answer {
    if args.output.exists() && !args.force {
        return Err(CliError::usage(format!(
            "{} already exists; pass --force to replace it",
            args.output.display()
        )));
    }
    if args.table.is_empty() && !args.all_tables && args.query.is_none() {
        return Err(CliError::usage(
            "name what to copy with --table, --all-tables or --query",
        ));
    }
    let store = load_store(&store_path())?;
    let services = Services::new();
    let (source, source_database) = side(
        &store,
        &services,
        &args.source,
        args.source_database.clone(),
    )?;
    let (target, target_database) = side(
        &store,
        &services,
        &args.target,
        args.target_database.clone(),
    )?;
    let file_stem = || {
        let stem = args.output.file_stem().unwrap_or_default();
        stem.to_string_lossy().into_owned()
    };
    let mut plan = SyncPlan {
        version: SYNC_PLAN_VERSION,
        name: args.name.clone().unwrap_or_else(file_stem),
        source: Endpoint {
            connection: args.source.clone(),
            database: Some(source_database),
            schemas: args.source_schema.clone(),
        },
        target: Endpoint {
            connection: args.target.clone(),
            database: Some(target_database),
            schemas: args.target_schema.clone(),
        },
        source_key: connection_key(&source.profile),
        target_key: connection_key(&target.profile),
        query: args.query.clone(),
        tables: Vec::new(),
        casing: Casing::usual(target.profile.database_type),
        commit: if args.commit_per_table {
            Commit::PerTable
        } else {
            Commit::Whole
        },
        lock_target: args.lock_target,
        tolerances: Tolerances::default(),
        different_databases: args.different_databases,
    };
    let ends = Ends { source, target };
    let cancel = cancel_on_ctrl_c();
    let found = see(&plan, &ends, &cancel).await?;
    let mode = match args.mode {
        How::Merge => Mode::Merge,
        How::Mirror => Mode::Mirror,
        How::Replace => Mode::Replace,
    };
    let mut tables = if let Some(into) = &args.into {
        vec![found.query_target(ends.target.dialect, into)]
    } else {
        let all = candidates(
            End {
                side: &ends.source,
                catalog: &found.source,
            },
            End {
                side: &ends.target,
                catalog: &found.target,
            },
            &plan,
        );
        if args.all_tables {
            all
        } else {
            let mut picked: Vec<SyncTable> = Vec::new();
            for name in &args.table {
                let table = named(&all, name)?;
                if !picked.contains(table) {
                    picked.push(table.clone());
                }
            }
            picked
        }
    };
    for table in &mut tables {
        table.mode = mode;
        // Only a table that is missing and may be made is marked to be made.
        table.create = table.create && args.create;
    }
    for mask in &args.mask {
        mask_named(&mut tables, mask)?;
    }
    plan.tables = tables;
    plan.validate()
        .map_err(|error| CliError::usage(error.to_string()))?;
    let resolution = found.resolve(&plan, &ends, &[]);
    write(&args.output, &plan.to_json())?;
    if args.save {
        let dir = profiles::profile_dir()
            .ok_or_else(|| CliError::io("there is no settings folder on this computer"))?;
        profiles::save(&dir, &plan)
            .map_err(|error| CliError::io(format!("could not save the profile: {error}")))?;
    }
    let shown = args.output.display();
    let mut lines = vec![format!("Wrote {shown}: {} tables.", plan.tables.len())];
    lines.extend(
        resolution
            .blockers
            .iter()
            .map(|b| format!("To settle: {b}")),
    );
    lines.extend(resolution.warnings.iter().map(|w| format!("Note: {w}")));
    lines.push(format!(
        "Review it, then run: sqlly-cli sync preview {shown}"
    ));
    let data = json!({
        "plan": args.output,
        "tables": plan.tables.len(),
        "to_settle": strings(&resolution.blockers),
        "notes": strings(&resolution.warnings),
    });
    Ok((lines.join("\n"), data))
}

fn strings(messages: &[DisplayMessage]) -> Vec<String> {
    messages.iter().map(ToString::to_string).collect()
}

/// What a run means for everybody else who writes to the target.
fn about_others(plan: &SyncPlan, target: DatabaseType) -> Option<DisplayMessage> {
    if plan.lock_target {
        let waits = Dialect::for_database(target).map(others_wait);
        return unfit(target, plan.commit).or(waits);
    }
    // Nobody else writes to a table that the run makes itself.
    let there = plan.tables.iter().any(|table| !table.create);
    there.then(others_changes)
}

/// What a run of the plan does, and to what.
fn describe<'a>(plan: &SyncPlan, notes: impl IntoIterator<Item = &'a DisplayMessage>) -> String {
    let place = |end: &Endpoint| match &end.database {
        Some(database) => format!("{} / {database}", end.connection),
        None => end.connection.clone(),
    };
    let mut lines = vec![
        format!("From: {}", place(&plan.source)),
        format!("To:   {}", place(&plan.target)),
    ];
    for table in &plan.tables {
        let what = match table.mode {
            Mode::Merge => "add and update rows",
            Mode::Mirror => "add, update and remove rows",
            Mode::Replace => "remove every row, then copy",
        };
        let made = if table.create {
            ", created if it is not there"
        } else {
            ""
        };
        lines.push(format!(
            "  {} -> {}: {what}{made}",
            table.source, table.target
        ));
    }
    lines.extend(notes.into_iter().map(|note| format!("Note: {note}")));
    lines.join("\n")
}

async fn try_out(named: &str, json: bool) -> Answer {
    let plan = load_plan(named)?;
    let ends = open(&plan)?.ends;
    let cancel = cancel_on_ctrl_c();
    let found = see(&plan, &ends, &cancel).await?;
    let notes = found.resolve(&plan, &ends, &[]).warnings;
    let seen = preview(&found, &plan, &ends, &cancel, &steps(json))
        .await
        .map_err(sync_error)?;
    let text = format!("{}\n{}", describe(&plan, &notes), preview_text(&seen));
    let tables: Vec<_> = seen
        .tables
        .iter()
        .map(|t| json!({"table": t.target, "creates": t.creates, "counts": t.counts}))
        .collect();
    let data = json!({"tables": tables, "removals": seen.removals(), "notes": strings(&notes)});
    Ok((text, data))
}

fn preview_text(seen: &Preview) -> String {
    let mut lines = vec!["Nothing was written. A run would do this:".to_string()];
    for table in &seen.tables {
        let c = &table.counts;
        let made = if table.creates { " (new table)" } else { "" };
        lines.push(format!(
            "  {}{made}: add {}, change {}, remove {}, leave {} as they are, keep {} only the target has",
            table.target, c.added, c.changed, c.removed, c.unchanged, c.kept
        ));
        let removed: Vec<String> = table
            .samples
            .iter()
            .filter(|s| s.action == Action::Remove)
            .map(|s| s.key.join(", "))
            .collect();
        if !removed.is_empty() {
            let more = if (removed.len() as u64) < c.removed {
                ", and more"
            } else {
                ""
            };
            lines.push(format!("    removes: {}{more}", removed.join("; ")));
        }
    }
    if seen.removals() > 0 {
        lines.push(format!(
            "To allow the removals, run with --allow-deletes {}",
            seen.removals()
        ));
    }
    lines.join("\n")
}

async fn execute(
    plan: &SyncPlan,
    yes: bool,
    consent: &Consent,
    keep: Option<&Path>,
    json: bool,
) -> Result<Receipt, CliError> {
    let Opened { ends, safety } = open(plan)?;
    let target = &ends.target.profile;
    let light = guard(target, safety);
    if !light.is_open(target, &consent.typed_name) {
        let hint = (light.light == Light::Unmarked)
            .then(|| "pass --confirm-target with the connection's name".to_string());
        return Err(CliError::policy(light.why.to_string(), hint));
    }
    let effect = describe(plan, &about_others(plan, target.database_type));
    if !yes {
        return Err(CliError::usage(format!(
            "{effect}\nNothing was written. Pass --yes to run it, or try it with `sync preview` first."
        )));
    }
    if !json {
        eprintln!("{effect}");
    }
    let dir = profiles::receipt_dir();
    let went = go(
        plan,
        &ends,
        safety,
        consent,
        (PRODUCED_BY, dir.as_deref()),
        &cancel_on_ctrl_c(),
        &steps(json),
    )
    .await
    .map_err(sync_error)?;
    for warning in &went.warnings {
        eprintln!("warning: {warning}");
    }
    // The rows are written: a receipt that cannot be saved is still shown.
    if let Some(path) = keep
        && let Err(error) = write(path, &went.receipt.to_json())
    {
        eprintln!("warning: {}", error.body.message);
    }
    Ok(went.receipt)
}

async fn verify(path: &Path, output: Option<&Path>, json: bool) -> Result<Receipt, CliError> {
    let receipt = load_receipt(path)?;
    let ends = open(&receipt.plan)?.ends;
    let mut again = check_again(&receipt, &ends, &cancel_on_ctrl_c(), &steps(json))
        .await
        .map_err(sync_error)?;
    if let Some(report) = &mut again.proof {
        report.produced_by = PRODUCED_BY.to_string();
    }
    if let Some(path) = output {
        write(path, &again.to_json())?;
    }
    Ok(again)
}

fn list_profiles() -> Answer {
    let dir = profiles::profile_dir()
        .ok_or_else(|| CliError::io("there is no settings folder on this computer"))?;
    let (plans, unreadable) = profiles::list(&dir);
    let mut lines: Vec<String> = plans
        .iter()
        .map(|p| {
            format!(
                "{}: {} -> {}, {} tables",
                p.name,
                p.source.connection,
                p.target.connection,
                p.tables.len()
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("There are no saved sync profiles.".into());
    }
    if unreadable > 0 {
        lines.push(format!("{unreadable} profile files could not be read."));
    }
    let names: Vec<&String> = plans.iter().map(|p| &p.name).collect();
    Ok((
        lines.join("\n"),
        json!({"profiles": names, "unreadable": unreadable}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::datacompare::proof::plan::TableName;

    fn table(schema: &str, name: &str) -> SyncTable {
        let name = TableName {
            schema: schema.into(),
            table: name.into(),
        };
        SyncTable {
            source: name.clone(),
            target: name,
            mode: Mode::Merge,
            create: false,
            masks: Vec::new(),
            leave_out: Vec::new(),
        }
    }

    #[test]
    fn a_name_that_fits_two_tables_is_refused() {
        let all = [
            table("a", "orders"),
            table("b", "orders"),
            table("b", "Tax"),
        ];
        assert!(named(&all, "orders").is_err());
        assert_eq!(named(&all, "b.orders").unwrap().source.schema, "b");
        assert_eq!(named(&all, "tax").unwrap().source.table, "Tax");
        assert!(named(&all, "missing").is_err());
    }

    #[test]
    fn what_a_run_says_first_names_the_rows_of_others() {
        let mut plan = SyncPlan {
            version: SYNC_PLAN_VERSION,
            name: "nightly".into(),
            source: Endpoint {
                connection: "shop".into(),
                database: None,
                schemas: Vec::new(),
            },
            target: Endpoint {
                connection: "copy".into(),
                database: None,
                schemas: Vec::new(),
            },
            source_key: String::new(),
            target_key: String::new(),
            query: None,
            tables: vec![table("a", "orders")],
            casing: Casing::usual(DatabaseType::Postgres),
            commit: Commit::Whole,
            lock_target: false,
            tolerances: Tolerances::default(),
            different_databases: false,
        };
        let said = |plan: &SyncPlan, db| describe(plan, &about_others(plan, db));
        let open = said(&plan, DatabaseType::Postgres);
        assert!(open.contains("not locked"), "{open}");
        plan.lock_target = true;
        let locked = said(&plan, DatabaseType::Postgres);
        assert!(locked.contains("waits until the run ends"), "{locked}");
        let refused = said(&plan, DatabaseType::CockroachDb);
        assert!(refused.contains("cannot be locked"), "{refused}");
        plan.lock_target = false;
        plan.tables[0].create = true;
        assert!(about_others(&plan, DatabaseType::Postgres).is_none());
    }

    #[test]
    fn a_mask_is_put_on_one_column_or_refused() {
        let mut all = [table("a", "people"), table("b", "other")];
        mask_named(&mut all, "a.people.name=hash").unwrap();
        assert_eq!(all[0].mask("name"), Some(&Mask::Hash));
        assert!(all[1].masks.is_empty());
        for wrong in ["name=hash", "a.people.name", "a.people.name=star"] {
            assert!(mask_named(&mut all, wrong).is_err(), "{wrong}");
        }
    }
}
