//! `sqlly-cli dictionary`: the data dictionary in a repository, how much its
//! tables are used, and what breaks when one changes.
//!
//! Nothing here changes a database. `build` shows its plan and writes files
//! with `--yes`; `script` prints statements for somebody to review and run.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_services::Services;
use sqlly_services::dictionary::DictionaryError;
use sqlly_services::dictionary::catalog::{self, Catalog};
use sqlly_services::dictionary::impact::{self, Evidence, Impact, Outside};
use sqlly_services::dictionary::merge::{Outcome, Side};
use sqlly_services::dictionary::project::{
    self, ChangeKind, Folder, Options, Plan, Settings, TextState,
};
use sqlly_services::dictionary::sources::data_dir;
use sqlly_services::dictionary::usage::{self, HistoryState, ServerCounters, UsageReport};
use sqlly_services::tool_read::ReadError;
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{
    apply_database_override, effective_database, load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode, emit, emit_incomplete};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Create or update the files. Shows the plan unless --yes.
    Build {
        #[command(flatten)]
        from: Connect,
        /// Folder of the dictionary, for example docs/database.
        #[arg(long)]
        to: PathBuf,
        /// Write nothing. Exit with 4 when the files no longer match the database.
        #[arg(long, conflicts_with_all = ["yes", "title", "schemas", "usage", "prefer", "replace"])]
        check: bool,
        /// Write the files.
        #[arg(long)]
        yes: bool,
        /// Which text wins where the file and the database both changed.
        #[arg(long, value_enum)]
        prefer: Option<Prefer>,
        /// Title of the start page. Remembered in the folder.
        #[arg(long)]
        title: Option<String>,
        /// Only this schema. Can be repeated. Remembered in the folder.
        #[arg(long = "schema", value_name = "SCHEMA")]
        schemas: Option<Vec<String>>,
        /// Add a page with rounded usage counts. Remembered in the folder.
        #[arg(long, value_enum)]
        usage: Option<Switch>,
        /// Go on when no documented table is in this database.
        #[arg(long)]
        replace: bool,
    },
    /// Print the statements that carry newer descriptions from the files into the database.
    Script {
        #[command(flatten)]
        from: Connect,
        /// Folder of the dictionary.
        #[arg(long)]
        to: PathBuf,
    },
    /// How much each table is used, from query history and the server's counters.
    Usage {
        #[command(flatten)]
        from: Connect,
        /// Show the columns of this table.
        #[arg(long)]
        table: Option<String>,
    },
    /// What uses a table or column, and how sure that is.
    Impact {
        #[command(flatten)]
        from: Connect,
        /// `orders`, `sales.orders` or `sales.orders.total`.
        target: String,
        /// Also search the notebooks and SQL files in this folder.
        #[arg(long)]
        folder: Option<PathBuf>,
    },
}

#[derive(Debug, clap::Args)]
struct Connect {
    /// Saved connection name or id (see `connections list`).
    connection: String,
    /// Database to read. Default: the connection's.
    #[arg(long)]
    database: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Prefer {
    File,
    Database,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Switch {
    On,
    Off,
}

/// Text for people, data for `--json`, and the error that sets the exit code
/// when the command ran but its answer is "no".
struct Answer {
    text: String,
    data: Value,
    failed: Option<CliError>,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let cancel = CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    let watcher = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let result = answer(args.action, &cancel).await;
    watcher.abort();
    match result {
        Ok(Answer {
            text,
            data,
            failed: None,
        }) => emit(json, Some(text), Ok(data)),
        Ok(Answer {
            text,
            data,
            failed: Some(error),
        }) => emit_incomplete(json, &text, data, error),
        Err(error) => emit(json, None, Err(error)),
    }
}

fn failure(error: DictionaryError) -> CliError {
    let text = error.to_string();
    match error {
        DictionaryError::Read(ReadError::Cancelled) => CliError {
            exit: ExitCode::Cancelled,
            ..CliError::cancelled("cancelled")
        },
        DictionaryError::Read(_) | DictionaryError::TooLarge(_) => CliError::sql(text),
        DictionaryError::File { .. }
        | DictionaryError::ChangedMeanwhile(_)
        | DictionaryError::MergeMarkers(_)
        | DictionaryError::Audit(_) => CliError::io(text),
        DictionaryError::OtherDatabase(_) => {
            CliError::usage(format!("{text}; pass --replace to go on"))
        }
        DictionaryError::NoTables(_)
        | DictionaryError::NotOurs(_)
        | DictionaryError::AmbiguousTarget { .. } => CliError::usage(text),
        DictionaryError::UnknownTarget(_) => CliError::not_found(text),
    }
}

fn open(from: Connect) -> Result<ConnectionProfile, CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, &from.connection)?;
    let profile = apply_database_override(profile, from.database)?;
    effective_database(&profile)?;
    Ok(profile)
}

async fn answer(action: Action, cancel: &CancellationToken) -> Result<Answer, CliError> {
    let services = Services::new();
    match action {
        Action::Build {
            from,
            to,
            check,
            yes,
            prefer,
            title,
            schemas,
            usage,
            replace,
        } => {
            // A wrong folder is found before the database is asked.
            let folder = Folder::open(&to).map_err(failure)?;
            if check && folder.is_new() {
                return Err(CliError::not_found(format!(
                    "{} has no data dictionary yet; create it with --yes",
                    to.display()
                )));
            }
            let profile = open(from)?;
            let settings = folder.settings.clone().with(
                title,
                schemas,
                usage.map(|s| matches!(s, Switch::On)),
            );
            let catalog = catalog::load(&services, &profile, cancel)
                .await
                .map_err(failure)?;
            let page = if settings.include_usage && !check {
                let report = measure(&services, &profile, &catalog, cancel).await?;
                Some(usage::render(&report))
            } else {
                None
            };
            let options = Options {
                prefer: prefer.map(|p| match p {
                    Prefer::File => Side::File,
                    Prefer::Database => Side::Database,
                }),
                replace,
            };
            let plan =
                project::plan(&folder, &settings, &catalog, page, &options).map_err(failure)?;
            if yes {
                plan.write(&profile).map_err(failure)?;
            }
            Ok(built(&plan, check, yes))
        }
        Action::Script { from, to } => {
            let folder = Folder::open(&to).map_err(failure)?;
            if folder.is_new() {
                return Err(CliError::not_found(format!(
                    "{} has no data dictionary",
                    to.display()
                )));
            }
            let profile = open(from)?;
            let catalog = catalog::load(&services, &profile, cancel)
                .await
                .map_err(failure)?;
            script(&services, &profile, &folder, &catalog, cancel).await
        }
        Action::Usage { from, table } => {
            let profile = open(from)?;
            let catalog = catalog::load(&services, &profile, cancel)
                .await
                .map_err(failure)?;
            let table = table
                .map(|name| catalog.find(&name))
                .transpose()
                .map_err(failure)?
                .map(|(id, _)| id);
            let report = measure(&services, &profile, &catalog, cancel).await?;
            Ok(used(&report, table.as_ref()))
        }
        Action::Impact {
            from,
            target,
            folder,
        } => {
            let profile = open(from)?;
            let catalog = catalog::load(&services, &profile, cancel)
                .await
                .map_err(failure)?;
            let (id, column) = catalog.find(&target).map_err(failure)?;
            let outside = Outside {
                data_dir: data_dir(),
                folder,
            };
            let impact = impact::find(
                &services,
                &profile,
                &catalog,
                &id,
                column.as_deref(),
                &outside,
                cancel,
            )
            .await
            .map_err(failure)?;
            Ok(affected(&impact))
        }
    }
}

async fn measure(
    services: &Services,
    profile: &ConnectionProfile,
    catalog: &Catalog,
    cancel: &CancellationToken,
) -> Result<UsageReport, CliError> {
    usage::measure(services, profile, catalog, data_dir().as_deref(), cancel)
        .await
        .map_err(failure)
}

fn place(state: &TextState) -> String {
    match &state.column {
        Some(column) => format!("{}.{column}", state.object.label()),
        None => state.object.label(),
    }
}

fn outcome_id(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Same => "same",
        Outcome::FromDatabase => "from_database",
        Outcome::FileIsNewer => "file_is_newer",
        Outcome::Restored => "restored",
        Outcome::Conflict => "conflict",
    }
}

fn built(plan: &Plan, check: bool, written: bool) -> Answer {
    let mut text = String::new();
    for change in &plan.changes {
        let mark = match change.kind {
            ChangeKind::Added => "add   ",
            ChangeKind::Changed => "change",
            ChangeKind::Removed => "remove",
        };
        let _ = writeln!(text, "{mark}  {}", change.path);
    }
    if plan.pages_removed() > 0 {
        let _ = writeln!(
            text,
            "\nTable pages to remove: {}. A table this login may no longer see looks the same as a dropped one. Texts people wrote move to retired.md.",
            plan.pages_removed()
        );
    }
    let list = |text: &mut String, title: &str, outcome: Outcome| {
        let found: Vec<&TextState> = plan.texts.iter().filter(|t| t.outcome == outcome).collect();
        if !found.is_empty() {
            let _ = writeln!(text, "\n{title}");
            for state in found {
                let _ = writeln!(text, "  {}", place(state));
            }
        }
    };
    list(
        &mut text,
        "Descriptions taken from the database:",
        Outcome::FromDatabase,
    );
    list(
        &mut text,
        "Descriptions the database lacks (see `dictionary script`):",
        Outcome::FileIsNewer,
    );
    list(
        &mut text,
        "Descriptions put back, because the database still has them:",
        Outcome::Restored,
    );
    list(
        &mut text,
        "Descriptions changed on both sides (choose with --prefer, or make both the same):",
        Outcome::Conflict,
    );
    let _ = writeln!(
        text,
        "\n{} tables and views. {} descriptions, {} missing.",
        plan.tables, plan.described, plan.undescribed
    );
    let failed = (check && !plan.is_current()).then(|| {
        let mut error = CliError::usage("the data dictionary no longer matches the database");
        error.exit = ExitCode::AssertionFailed;
        error.body.code = "out_of_date";
        error
    });
    if check {
        if failed.is_none() {
            text.push_str("The files match the database.");
        }
    } else if written {
        let _ = write!(text, "Written to {}.", plan.root().display());
    } else if plan.changes.is_empty() {
        text.push_str("Nothing to write.");
    } else {
        text.push_str("Nothing was written. Pass --yes to write.");
    }
    let texts: Vec<Value> = plan
        .texts
        .iter()
        .map(|t| {
            json!({
                "object": t.object.label(),
                "column": t.column,
                "state": outcome_id(t.outcome),
                "file": t.file,
                "database": t.database,
            })
        })
        .collect();
    Answer {
        text: text.trim_start().to_string(),
        data: json!({
            "folder": plan.root().display().to_string(),
            "current": plan.is_current(),
            "written": written,
            "changes": plan.changes,
            "descriptions": texts,
            "tables": plan.tables,
            "described": plan.described,
            "undescribed": plan.undescribed,
        }),
        failed,
    }
}

async fn script(
    services: &Services,
    profile: &ConnectionProfile,
    folder: &Folder,
    catalog: &Catalog,
    cancel: &CancellationToken,
) -> Result<Answer, CliError> {
    let settings: &Settings = &folder.settings;
    let plan =
        project::plan(folder, settings, catalog, None, &Options::default()).map_err(failure)?;
    let needed = plan.needs_ddl(catalog);
    let ddl = if needed.is_empty() {
        BTreeMap::new()
    } else {
        project::read_table_ddl(services, profile, &needed, cancel)
            .await
            .map_err(failure)?
    };
    let script = plan.comment_script(catalog, &ddl);
    let mut text = if script.statements == 0 {
        "-- No description in the files is newer than the database.".to_string()
    } else {
        script.sql.trim_end().to_string()
    };
    for (name, why) in &script.left_out {
        let line = format!("{name}: {why}").replace(['\n', '\r'], " ");
        let _ = write!(text, "\n-- Left out: {line}");
    }
    let left_out: Vec<Value> = script
        .left_out
        .iter()
        .map(|(name, why)| json!({ "name": name, "reason": why }))
        .collect();
    Ok(Answer {
        text,
        data: json!({
            "sql": script.sql,
            "statements": script.statements,
            "left_out": left_out,
        }),
        failed: None,
    })
}

fn count(value: Option<i64>) -> String {
    value.map_or_else(|| "-".to_string(), |n| n.to_string())
}

/// Left-aligned columns, two spaces apart.
fn aligned(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or_default();
    let widths: Vec<usize> = (0..columns)
        .map(|at| {
            rows.iter()
                .filter_map(|row| row.get(at))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or_default()
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (cell, &width) in row.iter().zip(&widths) {
            let _ = write!(line, "{cell:<width$}  ");
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn used(report: &UsageReport, only: Option<&catalog::ObjectId>) -> Answer {
    // A count that was not taken is a dash, not zero.
    let counted = matches!(report.history, HistoryState::Read { .. });
    let runs = |n: u64| {
        if counted {
            n.to_string()
        } else {
            "-".to_string()
        }
    };
    let mut rows = Vec::new();
    if let Some(id) = only {
        rows.push(
            ["COLUMN", "RUNS", "LAST RUN", "SERVER READS"]
                .map(String::from)
                .to_vec(),
        );
        for column in report
            .tables
            .iter()
            .filter(|t| t.id == *id)
            .flat_map(|t| &t.columns)
        {
            rows.push(vec![
                column.name.clone(),
                runs(column.runs),
                column.last.clone().unwrap_or_else(|| "-".to_string()),
                count(column.server_reads),
            ]);
        }
    } else {
        rows.push(
            ["TABLE", "RUNS", "LAST RUN", "SERVER READS", "SERVER WRITES"]
                .map(String::from)
                .to_vec(),
        );
        for table in usage::ranked(report) {
            let server = table.server.as_ref();
            rows.push(vec![
                table.id.label(),
                runs(table.runs),
                table.last.clone().unwrap_or_else(|| "-".to_string()),
                count(server.and_then(|s| s.reads)),
                count(server.and_then(|s| s.writes)),
            ]);
        }
    }
    let mut text = aligned(&rows);
    text.push('\n');
    let history = match &report.history {
        HistoryState::Read {
            statements,
            unclear,
            truncated,
        } => {
            let _ = writeln!(
                text,
                "Runs come from {statements} statements in this computer's query history; {unclear} could be read only in part."
            );
            if *truncated {
                text.push_str("Only the newest statements were read.\n");
            }
            json!({ "statements": statements, "unclear": unclear, "truncated": truncated })
        }
        HistoryState::Failed(why) => {
            let _ = writeln!(text, "Runs are missing: {why}.");
            json!({ "error": why })
        }
    };
    let server = match &report.server {
        ServerCounters::Read {
            unit,
            since,
            truncated,
        } => {
            let _ = write!(text, "{}", unit.english());
            if let Some(since) = since {
                let _ = write!(text, " Counted since {since}.");
            }
            text.push_str(
                " Counters start again when the server restarts or its statistics are cleared, so zero does not mean never used.",
            );
            if *truncated {
                text.push_str(" Only part of the counters was read.");
            }
            json!({ "unit": unit.english(), "since": since, "truncated": truncated })
        }
        ServerCounters::NotKept => {
            text.push_str("This server keeps no counters that SQLly reads.");
            Value::Null
        }
        ServerCounters::Failed(why) => {
            let _ = write!(text, "The server's counters could not be read: {why}");
            json!({ "error": why })
        }
    };
    let tables: Vec<Value> = report
        .tables
        .iter()
        .filter(|t| only.is_none_or(|id| t.id == *id))
        .map(|t| {
            let columns: Vec<Value> = t
                .columns
                .iter()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "runs": counted.then_some(c.runs),
                        "last_run": c.last,
                        "server_reads": c.server_reads,
                    })
                })
                .collect();
            json!({
                "table": t.id.label(),
                "runs": counted.then_some(t.runs),
                "last_run": t.last,
                "server_reads": t.server.as_ref().and_then(|s| s.reads),
                "server_writes": t.server.as_ref().and_then(|s| s.writes),
                "server_last_read": t.server.as_ref().and_then(|s| s.last_read.clone()),
                "columns": columns,
            })
        })
        .collect();
    Answer {
        text,
        data: json!({ "tables": tables, "history": history, "server": server }),
        failed: None,
    }
}

fn affected(impact: &Impact) -> Answer {
    let mut text = format!("What uses {}\n", impact.target_label());
    if impact.dependents.is_empty() {
        text.push_str("\nNothing was found.\n");
    }
    for evidence in Evidence::ALL {
        let rows: Vec<Vec<String>> = impact
            .dependents
            .iter()
            .filter(|d| d.evidence == evidence)
            .map(|d| {
                vec![
                    format!("  {}", d.kind.english()),
                    d.name.clone(),
                    d.detail.english(),
                ]
            })
            .collect();
        if !rows.is_empty() {
            let _ = write!(text, "\n{} ({})\n", evidence.english(), rows.len());
            text.push_str(&aligned(&rows));
        }
    }
    let searched = impact.searched;
    let _ = write!(
        text,
        "\nSearched: {} stored definitions with the name, {} saved queries, {} notebook cells and SQL files, {} past queries.\nNot searched:\n",
        searched.definitions, searched.saved, searched.files, searched.history
    );
    for gap in &impact.gaps {
        let _ = writeln!(text, "  {}", gap.english());
    }
    let dependents: Vec<Value> = impact
        .dependents
        .iter()
        .map(|d| {
            json!({
                "evidence": d.evidence.id(),
                "kind": d.kind.id(),
                "name": d.name,
                "detail": d.detail.english(),
            })
        })
        .collect();
    let gaps: Vec<String> = impact.gaps.iter().map(impact::Gap::english).collect();
    Answer {
        text: text.trim_end().to_string(),
        data: json!({
            "target": impact.target_label(),
            "dependents": dependents,
            "searched": {
                "definitions": searched.definitions,
                "saved_queries": searched.saved,
                "files": searched.files,
                "past_queries": searched.history,
            },
            "not_searched": gaps,
        }),
        failed: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use sqlly_services::dictionary::catalog::ObjectId;
    use sqlly_services::dictionary::impact::{Dependent, Detail, Gap, Kind, Searched};

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn a_check_can_change_neither_files_nor_settings() {
        let base = ["x", "build", "db", "--to", "docs"];
        assert!(Cli::try_parse_from(base).is_ok());
        assert!(Cli::try_parse_from(base.into_iter().chain(["--check"])).is_ok());
        for extra in [
            "--yes",
            "--replace",
            "--prefer=file",
            "--title=t",
            "--usage=on",
        ] {
            let all = base.into_iter().chain(["--check", extra]);
            assert!(Cli::try_parse_from(all).is_err(), "{extra}");
        }
    }

    #[test]
    fn the_impact_text_grades_results_and_names_gaps() {
        let impact = Impact {
            target: ObjectId::new("public", "orders"),
            column: Some("total".to_string()),
            dependents: vec![Dependent {
                evidence: Evidence::Name,
                kind: Kind::Routine,
                name: "public.close_day".to_string(),
                detail: Detail::None,
            }],
            searched: Searched::default(),
            gaps: vec![Gap::DynamicSql, Gap::ApplicationCode],
        };
        let answer = affected(&impact);
        assert!(
            answer.text.contains("Only the name matches (1)"),
            "{}",
            answer.text
        );
        assert!(!answer.text.contains("Confirmed by the server"));
        assert!(answer.text.contains("Application code"));
        assert_eq!(answer.data["dependents"][0]["evidence"], "name");
        assert_eq!(answer.data["not_searched"].as_array().unwrap().len(), 2);
    }
}
