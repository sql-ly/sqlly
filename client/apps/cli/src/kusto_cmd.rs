//! `sqlly-cli kusto`: query, inspect, check and format against Azure Data
//! Explorer and Fabric Eventhouse from a shell or a pipeline.
//!
//! Exit codes: 0 done, 1 failed, 2 bad arguments, 3 refused by a safety rule,
//! 4 a check failed (`lint`, `format --check`, `health`), 5 the cluster did not
//! say whether it is healthy (`health`).

use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_core::{ConnectionProfile, ServerStatistics};
use sqlly_intel::kql::{
    KqlColumn, KqlDiagnostic, KqlEntityKind, KqlSchema, KqlSeverity, KqlTable, KqlType,
    diagnostics, query_ranges,
};
use sqlly_kusto::text::entity;
use sqlly_lang::kql::format::{FormatError, format_kql};
use sqlly_services::Services;
use sqlly_services::kusto_agent::{self, Commands};

use crate::agent::connections::{
    StoreFile, apply_database_override, effective_database, load_store, resolve_connection,
    store_path, summary,
};
use crate::agent::format::{self, OutputFormat, ResultSet};
use crate::agent::query::{apply_policy_gate, cell_to_text, drain_events};
use crate::agent::{CliError, ErrorBody, ExitCode, emit, emit_incomplete};

#[derive(Debug, Subcommand)]
pub enum KustoAction {
    /// Run one read-only KQL query and report what it cost the cluster.
    ///
    /// Refused: commands that change anything, callout plugins, externaldata,
    /// and other clusters or databases. `sqlly-cli query` has fewer limits.
    Query {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        source: Source,
        #[arg(long, value_enum, default_value_t)]
        format: OutputFormat,
        /// Maximum rows to print (0 = no limit).
        #[arg(long, default_value_t = 500)]
        limit: usize,
        /// Seconds before the query is cancelled (0 = the cluster's own limit).
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// List tables, views and functions with columns and docstrings.
    Schema {
        #[command(flatten)]
        target: Target,
        /// Only the table, view or function with this name.
        #[arg(long)]
        name: Option<String>,
        /// Print the commands that recreate the database instead.
        #[arg(long, conflicts_with = "name")]
        as_script: bool,
    },
    /// Run a .kql file: each query or command is one request, in order. An `.execute` script is one too.
    Script {
        #[command(flatten)]
        target: Target,
        file: PathBuf,
        /// Allow commands that change the cluster (never on production).
        #[arg(long)]
        allow_writes: bool,
        /// List the blocks and what each would need, without running any.
        #[arg(long)]
        dry_run: bool,
        /// Keep going after a block fails.
        #[arg(long)]
        keep_going: bool,
        /// Maximum rows to print for each block (0 = no limit).
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Seconds before each block is cancelled (0 = the cluster's own limit).
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Check KQL for mistakes and costly patterns without running it.
    Lint {
        #[command(flatten)]
        source: Source,
        /// Also check table and column names against this connection.
        #[arg(long)]
        connection: Option<String>,
        #[arg(long, requires = "connection")]
        database: Option<String>,
        /// The mildest finding that fails the check.
        #[arg(long, value_enum, default_value_t)]
        fail_on: FailOn,
    },
    /// Lay KQL out in SQLLY's standard format.
    Format {
        #[command(flatten)]
        source: Source,
        /// Fail when the text is not already formatted, and print nothing.
        #[arg(long)]
        check: bool,
        /// Write the result back to --file.
        #[arg(long, requires = "file", conflicts_with = "check")]
        write: bool,
    },
    /// Report what the cluster says about its own health.
    Health {
        #[command(flatten)]
        target: Target,
    },
}

#[derive(Debug, Args)]
pub struct Target {
    /// Connection name or id.
    pub connection: String,
    /// Database to use instead of the connection's own.
    #[arg(long)]
    pub database: Option<String>,
}

#[derive(Debug, Args)]
pub struct Source {
    /// KQL text; `-` reads standard input.
    #[arg(long, conflicts_with = "file", allow_hyphen_values = true)]
    pub kql: Option<String>,
    /// File that holds the KQL.
    #[arg(long)]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    #[default]
    Error,
    Warning,
    Info,
}

impl FailOn {
    fn covers(self, severity: KqlSeverity) -> bool {
        match self {
            Self::Error => severity == KqlSeverity::Error,
            Self::Warning => severity != KqlSeverity::Info,
            Self::Info => true,
        }
    }
}

/// What a subcommand has to say: text for people, data for `--json`.
struct Report {
    text: String,
    data: Value,
    /// Set when the work was done but its answer is a failure.
    failed: Option<CliError>,
}

impl Report {
    fn done(text: String, data: Value) -> Self {
        Self {
            text,
            data,
            failed: None,
        }
    }
}

pub async fn run(action: KustoAction, json: bool) -> ExitCode {
    let result = match action {
        KustoAction::Query {
            target,
            source,
            format,
            limit,
            timeout,
        } => query(target, source, format, limit, timeout).await,
        KustoAction::Schema {
            target,
            name,
            as_script,
        } => schema(target, name, as_script).await,
        KustoAction::Script {
            target,
            file,
            allow_writes,
            dry_run,
            keep_going,
            limit,
            timeout,
        } => {
            let options = ScriptOptions {
                allow_writes,
                dry_run,
                keep_going,
                limit,
                timeout,
            };
            script(target, file, options).await
        }
        KustoAction::Lint {
            source,
            connection,
            database,
            fail_on,
        } => lint(source, connection, database, fail_on).await,
        KustoAction::Format {
            source,
            check,
            write,
        } => format_text(source, check, write),
        KustoAction::Health { target } => health(target).await,
    };
    match result {
        Ok(report) => match report.failed {
            Some(error) if !json && report.text.is_empty() => emit(json, None, Err(error)),
            Some(error) => emit_incomplete(json, &report.text, report.data, error),
            None => {
                let text = (!report.text.is_empty()).then_some(report.text);
                emit(json, text, Ok(report.data))
            }
        },
        Err(error) => emit(json, None, Err(error)),
    }
}

fn check_failed(code: &'static str, message: String) -> CliError {
    CliError {
        exit: ExitCode::AssertionFailed,
        body: ErrorBody {
            code,
            message,
            hint: None,
        },
    }
}

fn read_source(source: &Source) -> Result<String, CliError> {
    let stdin = || -> Result<String, CliError> {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| CliError::io(error.to_string()))?;
        Ok(text)
    };
    let text = match (&source.kql, &source.file) {
        (Some(kql), _) if kql == "-" => stdin()?,
        (Some(kql), _) => kql.clone(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|error| CliError::io(format!("{}: {error}", path.display())))?,
        (None, None) if !std::io::stdin().is_terminal() => stdin()?,
        (None, None) => {
            return Err(CliError::usage(
                "provide --kql, --file, or pipe KQL on standard input",
            ));
        }
    };
    if text.trim().is_empty() {
        return Err(CliError::usage("the KQL is empty"));
    }
    Ok(text)
}

fn open(target: &Target) -> Result<(StoreFile, ConnectionProfile), CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, &target.connection)?;
    let profile = apply_database_override(profile, target.database.clone())?;
    if !profile.database_type.is_kql() {
        return Err(CliError::usage(format!(
            "`{}` is not an Azure Data Explorer or Fabric Eventhouse connection",
            profile.name
        )));
    }
    Ok((store, profile))
}

struct Answer {
    sets: Vec<ResultSet>,
    elapsed_ms: u128,
    messages: Vec<String>,
    statistics: Option<ServerStatistics>,
}

/// Runs text that the policy gate already let through.
async fn run_text(
    services: &Services,
    profile: &ConnectionProfile,
    kql: &str,
    limit: usize,
    timeout: u64,
) -> Result<Answer, CliError> {
    let mut profile = profile.clone();
    if timeout > 0 {
        profile.statement_timeout_seconds = Some(
            profile
                .statement_timeout_seconds
                .map_or(timeout, |own| own.min(timeout)),
        );
    }
    let handle = services
        .queries
        .execute_full_values(&profile, None, kql, 256)
        .await
        .map_err(CliError::from)?;
    let (sets, elapsed_ms, messages, statistics) =
        drain_events(services, handle, limit, timeout).await?;
    Ok(Answer {
        sets,
        elapsed_ms,
        messages,
        statistics,
    })
}

async fn query(
    target: Target,
    source: Source,
    format: OutputFormat,
    limit: usize,
    timeout: u64,
) -> Result<Report, CliError> {
    let kql = read_source(&source)?;
    let (store, mut profile) = open(&target)?;
    kusto_agent::check(&kql, profile.database.as_deref(), Commands::Show)
        .map_err(|reason| CliError::policy(reason, None))?;
    apply_policy_gate(&store, &mut profile, &kql, false)?;
    let answer = run_text(&Services::new(), &profile, &kql, limit, timeout).await?;
    let text = format::render(format, &answer.sets);
    if answer.sets.iter().any(|set| set.truncated) {
        eprintln!("stopped at {limit} rows; use --limit to change that");
    }
    let mut data = json!({
        "connection": summary(&profile),
        "elapsed_ms": answer.elapsed_ms,
        "messages": answer.messages,
        "result_sets": format::render_json_value(&answer.sets),
    });
    if let Some(statistics) = answer.statistics {
        data["statistics"] = statistics_json(&statistics);
    }
    Ok(Report::done(text, data))
}

/// The figures the cluster gave; one it left out is absent, not zero.
fn statistics_json(statistics: &ServerStatistics) -> Value {
    let mut value = serde_json::to_value(statistics).unwrap_or(Value::Null);
    if let Some(fields) = value.as_object_mut() {
        fields.remove("raw_json");
        fields.retain(|_, value| !value.is_null());
    }
    value
}

/// One table, view or function of `.show database … schema as json`.
#[derive(Debug, PartialEq)]
struct Entity {
    kind: KqlEntityKind,
    name: String,
    folder: String,
    doc: String,
    /// Name, type, docstring.
    columns: Vec<(String, String, String)>,
}

/// Reads the answer of `.show database … schema as json`. Its text holds
/// more than this, function bodies among it, and only these parts are kept.
fn read_schema(text: &str, database: &str) -> Result<Vec<Entity>, CliError> {
    let unreadable = || CliError::internal("the cluster's schema could not be read");
    let whole: Value = serde_json::from_str(text).map_err(|_| unreadable())?;
    let databases = whole["Databases"].as_object().ok_or_else(unreadable)?;
    let own = databases
        .get(database)
        .or_else(|| {
            databases
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(database))
                .map(|(_, own)| own)
        })
        .ok_or_else(|| CliError::not_found(format!("no schema came back for `{database}`")))?;
    let text_of = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let mut entities = Vec::new();
    for (section, kind) in [
        ("Tables", KqlEntityKind::Table),
        ("MaterializedViews", KqlEntityKind::MaterializedView),
        ("ExternalTables", KqlEntityKind::ExternalTable),
        ("Functions", KqlEntityKind::Function),
    ] {
        for (name, entry) in own[section].as_object().into_iter().flatten() {
            let columns = entry["OrderedColumns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|column| {
                    let kind = column["CslType"]
                        .as_str()
                        .or_else(|| column["Type"].as_str())
                        .unwrap_or_default();
                    let known = KqlType::parse(kind);
                    let kind = if known == KqlType::Unknown {
                        kind
                    } else {
                        known.name()
                    };
                    Some((
                        column["Name"].as_str()?.to_string(),
                        kind.to_string(),
                        text_of(&column["DocString"]),
                    ))
                })
                .collect();
            entities.push(Entity {
                kind,
                name: name.clone(),
                folder: text_of(&entry["Folder"]),
                doc: text_of(&entry["DocString"]),
                columns,
            });
        }
    }
    Ok(entities)
}

async fn load_schema(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
) -> Result<Vec<Entity>, CliError> {
    let command = format!(".show database {} schema as json", entity(database));
    let answer = run_text(services, profile, &command, 1, 60).await?;
    let text = answer
        .sets
        .first()
        .and_then(|set| set.rows.first())
        .and_then(|row| row.first())
        .map(cell_to_text)
        .unwrap_or_default();
    read_schema(&text, database)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn schema_text(entities: &[Entity]) -> String {
    let mut lines = Vec::new();
    for own in entities {
        let mut head = format!("{} {}", own.kind.label(), entity(&own.name));
        if !own.folder.is_empty() {
            head.push_str(&format!("  [{}]", one_line(&own.folder)));
        }
        if !own.doc.is_empty() {
            head.push_str(&format!("  // {}", one_line(&own.doc)));
        }
        lines.push(head);
        for (name, kind, doc) in &own.columns {
            let doc = if doc.is_empty() {
                String::new()
            } else {
                format!("  // {}", one_line(doc))
            };
            lines.push(format!("  {}: {kind}{doc}", entity(name)));
        }
    }
    if lines.is_empty() {
        lines.push("the database has no tables, views or functions you can see".to_string());
    }
    lines.join("\n")
}

fn schema_json(entities: &[Entity]) -> Value {
    entities
        .iter()
        .map(|own| {
            json!({
                "kind": own.kind.label(),
                "name": own.name,
                "folder": own.folder,
                "docstring": own.doc,
                "columns": own.columns.iter().map(|(name, kind, doc)| json!({
                    "name": name, "type": kind, "docstring": doc,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

async fn schema(target: Target, name: Option<String>, as_script: bool) -> Result<Report, CliError> {
    let (_, mut profile) = open(&target)?;
    profile.enforce_read_only = true;
    let database = effective_database(&profile)?;
    let services = Services::new();
    if as_script {
        let command = format!(".show database {} schema as csl script", entity(&database));
        let answer = run_text(&services, &profile, &command, 0, 120).await?;
        let lines: Vec<String> = answer
            .sets
            .first()
            .into_iter()
            .flat_map(|set| &set.rows)
            .filter_map(|row| row.first())
            .map(cell_to_text)
            .collect();
        let text = lines.join("\n\n");
        let data = json!({ "database": database, "script": text });
        return Ok(Report::done(text, data));
    }
    let mut entities = load_schema(&services, &profile, &database).await?;
    if let Some(name) = name {
        entities.retain(|own| own.name == name);
        if entities.is_empty() {
            return Err(CliError::not_found(format!(
                "`{database}` has no table, view or function named `{name}`"
            )));
        }
    }
    let data = json!({ "database": database, "entities": schema_json(&entities) });
    Ok(Report::done(schema_text(&entities), data))
}

struct ScriptOptions {
    allow_writes: bool,
    dry_run: bool,
    keep_going: bool,
    limit: usize,
    timeout: u64,
}

fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()
        .iter()
        .take(offset)
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

async fn script(target: Target, file: PathBuf, options: ScriptOptions) -> Result<Report, CliError> {
    let text = read_source(&Source {
        kql: None,
        file: Some(file),
    })?;
    let (store, mut profile) = open(&target)?;
    let blocks: Vec<(usize, &str)> = query_ranges(&text)
        .into_iter()
        .filter_map(|(start, end)| Some((line_of(&text, start), text.get(start..end)?)))
        .collect();
    if blocks.is_empty() {
        return Err(CliError::usage("the file has no KQL in it"));
    }
    if options.dry_run {
        // The same question the run asks before it needs `--allow-writes`.
        let listed: Vec<(usize, bool)> = blocks
            .iter()
            .map(|(line, block)| {
                let found = sqlly_intel::query::safety::kusto::first_non_read(block);
                (*line, found.is_some())
            })
            .collect();
        let text = listed
            .iter()
            .map(|(line, write)| {
                let what = if *write {
                    "changes the cluster"
                } else {
                    "reads"
                };
                format!("line {line}: {what}")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let data = listed
            .iter()
            .map(|(line, write)| json!({ "line": line, "writes": write }))
            .collect::<Vec<_>>();
        return Ok(Report::done(text, json!({ "blocks": data })));
    }
    // Every block is judged before the first one runs.
    let mut gated = profile.clone();
    for (_, block) in &blocks {
        apply_policy_gate(&store, &mut gated, block, options.allow_writes)?;
    }
    profile = gated;

    let services = Services::new();
    let mut texts = Vec::new();
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for (line, block) in &blocks {
        match run_text(&services, &profile, block, options.limit, options.timeout).await {
            Ok(answer) => {
                texts.push(format!(
                    "-- line {line}, {} ms\n{}",
                    answer.elapsed_ms,
                    format::render(OutputFormat::Table, &answer.sets)
                ));
                results.push(json!({
                    "line": line,
                    "ok": true,
                    "elapsed_ms": answer.elapsed_ms,
                    "messages": answer.messages,
                    "result_sets": format::render_json_value(&answer.sets),
                }));
            }
            Err(error) => {
                texts.push(format!("-- line {line} failed\n{}", error.body.message));
                results.push(json!({
                    "line": line,
                    "ok": false,
                    "error": error.body.message,
                }));
                failures.push(*line);
                if !options.keep_going {
                    break;
                }
            }
        }
    }
    let not_run = blocks.len() - results.len();
    let data = json!({
        "connection": summary(&profile),
        "blocks": results,
        "not_run": not_run,
    });
    let failed = (!failures.is_empty()).then(|| {
        let lines: Vec<String> = failures.iter().map(usize::to_string).collect();
        CliError::sql(format!(
            "failed at line {}; {not_run} of {} blocks were not run",
            lines.join(", "),
            blocks.len()
        ))
    });
    Ok(Report {
        text: texts.join("\n\n"),
        data,
        failed,
    })
}

fn severity_name(severity: KqlSeverity) -> &'static str {
    match severity {
        KqlSeverity::Info => "info",
        KqlSeverity::Warning => "warning",
        KqlSeverity::Error => "error",
    }
}

fn lint_report(
    kql: &str,
    findings: &[KqlDiagnostic],
    names_checked: bool,
    fail_on: FailOn,
) -> Report {
    let mut lines: Vec<String> = findings
        .iter()
        .map(|finding| {
            format!(
                "line {}: {} {}: {}",
                line_of(kql, finding.start),
                severity_name(finding.severity),
                finding.code,
                finding.message
            )
        })
        .collect();
    if findings.is_empty() {
        lines.push(
            "nothing found; this is not a full syntax check, only the cluster does that"
                .to_string(),
        );
    }
    if !names_checked {
        lines.push(
            "table and column names were not checked; use --connection to check them".to_string(),
        );
    }
    let data = json!({
        "names_checked": names_checked,
        "findings": findings.iter().map(|finding| json!({
            "line": line_of(kql, finding.start),
            "start": finding.start,
            "end": finding.end,
            "severity": severity_name(finding.severity),
            "code": finding.code,
            "message": finding.message,
        })).collect::<Vec<_>>(),
    });
    let failing = findings
        .iter()
        .filter(|finding| fail_on.covers(finding.severity))
        .count();
    Report {
        text: lines.join("\n"),
        data,
        failed: (failing > 0)
            .then(|| check_failed("lint_failed", format!("{failing} findings fail the check"))),
    }
}

fn lint_schema(database: String, entities: Vec<Entity>) -> KqlSchema {
    let tables = entities
        .into_iter()
        .map(|own| {
            let columns = own
                .columns
                .into_iter()
                .map(|(name, kind, _)| KqlColumn::new(name, KqlType::parse(&kind)))
                .collect();
            let mut table = KqlTable::new(own.name, columns);
            table.kind = own.kind;
            table
        })
        .collect();
    KqlSchema::new(database, tables)
}

async fn lint(
    source: Source,
    connection: Option<String>,
    database: Option<String>,
    fail_on: FailOn,
) -> Result<Report, CliError> {
    let kql = read_source(&source)?;
    let schema = match connection {
        Some(connection) => {
            let (_, mut profile) = open(&Target {
                connection,
                database,
            })?;
            profile.enforce_read_only = true;
            let database = effective_database(&profile)?;
            let entities = load_schema(&Services::new(), &profile, &database).await?;
            lint_schema(database, entities)
        }
        None => KqlSchema::default(),
    };
    let names_checked = !schema.is_empty();
    Ok(lint_report(
        &kql,
        &diagnostics(&kql, &schema),
        names_checked,
        fail_on,
    ))
}

fn format_text(source: Source, check: bool, write: bool) -> Result<Report, CliError> {
    let kql = read_source(&source)?;
    let formatted = format_kql(&kql).map_err(|error| {
        CliError::usage(match error {
            FormatError::UnrecognizedToken { offset } => format!(
                "line {}: this text cannot be read as KQL, so it was left alone",
                line_of(&kql, offset)
            ),
            FormatError::ManagementCommand { offset } => format!(
                "line {}: management commands are not formatted",
                line_of(&kql, offset)
            ),
            FormatError::WouldChangeMeaning => {
                "formatting would have changed what the query means, so it was left alone".into()
            }
        })
    })?;
    let changed = formatted.trim_end() != kql.trim_end();
    if check {
        return Ok(Report {
            text: String::new(),
            data: json!({ "changed": changed }),
            failed: changed
                .then(|| check_failed("not_formatted", "the KQL is not formatted".to_string())),
        });
    }
    if write && let Some(path) = &source.file {
        if changed {
            std::fs::write(path, format!("{}\n", formatted.trim_end()))
                .map_err(|error| CliError::io(format!("{}: {error}", path.display())))?;
        }
        let text = if changed { "formatted" } else { "unchanged" };
        return Ok(Report::done(
            text.to_string(),
            json!({ "changed": changed }),
        ));
    }
    Ok(Report::done(
        formatted.trim_end().to_string(),
        json!({ "changed": changed, "kql": formatted }),
    ))
}

/// What `.show diagnostics` said. Its columns differ between services, so
/// they are read by name and a verdict it does not give is not made up.
fn health_report(sets: &[ResultSet]) -> Report {
    let facts: Vec<(String, String)> = sets
        .first()
        .and_then(|set| Some((set, set.rows.first()?)))
        .map(|(set, row)| {
            set.columns
                .iter()
                .zip(row)
                .map(|(column, cell)| (column.name.clone(), cell_to_text(cell)))
                .collect()
        })
        .unwrap_or_default();
    let healthy = facts
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("IsHealthy"))
        .and_then(|(_, value)| match value.to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        });
    let failed = match healthy {
        Some(true) => None,
        Some(false) => {
            let reason = facts
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("NotHealthyReason"))
                .map(|(_, reason)| one_line(reason))
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| "it gave no reason".to_string());
            Some(check_failed(
                "not_healthy",
                format!("the cluster says it is not healthy: {reason}"),
            ))
        }
        None => Some(CliError {
            exit: ExitCode::NotProven,
            body: ErrorBody {
                code: "health_not_reported",
                message: "the cluster did not say whether it is healthy".to_string(),
                hint: None,
            },
        }),
    };
    let text = facts
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}: {}", one_line(value)))
        .collect::<Vec<_>>()
        .join("\n");
    let reported: serde_json::Map<String, Value> = facts
        .into_iter()
        .map(|(name, value)| (name, Value::String(value)))
        .collect();
    Report {
        text,
        data: json!({ "healthy": healthy, "reported": reported }),
        failed,
    }
}

async fn health(target: Target) -> Result<Report, CliError> {
    let (_, mut profile) = open(&target)?;
    profile.enforce_read_only = true;
    let answer = run_text(&Services::new(), &profile, ".show diagnostics", 1, 60).await?;
    Ok(health_report(&answer.sets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{CellValue, ResultColumn};

    fn one_row(cells: &[(&str, CellValue)]) -> Vec<ResultSet> {
        vec![ResultSet {
            columns: cells
                .iter()
                .map(|(name, _)| ResultColumn {
                    name: (*name).to_string(),
                    data_type: "string".to_string(),
                    nullable: true,
                })
                .collect(),
            rows: vec![cells.iter().map(|(_, cell)| cell.clone()).collect()],
            rows_affected: None,
            truncated: false,
        }]
    }

    #[test]
    fn health_is_only_claimed_when_the_cluster_reports_it() {
        let good = health_report(&one_row(&[("IsHealthy", CellValue::Bool(true))]));
        assert!(good.failed.is_none());
        let bad = health_report(&one_row(&[
            ("IsHealthy", CellValue::I64(0)),
            ("NotHealthyReason", CellValue::String("disk\nfull".into())),
        ]));
        let error = bad.failed.unwrap();
        assert_eq!(error.exit, ExitCode::AssertionFailed);
        assert!(error.body.message.contains("disk full"));
        for silent in [Vec::new(), one_row(&[("MachinesTotal", CellValue::I64(2))])] {
            let report = health_report(&silent);
            assert_eq!(report.failed.unwrap().exit, ExitCode::NotProven);
            assert_eq!(report.data["healthy"], Value::Null);
        }
    }

    // The answer Microsoft's `.show database schema as json` page shows,
    // with a docstring and a function added.
    const SCHEMA: &str = r#"{"Databases":{"TestDB":{"Name":"TestDB","Tables":{"My Events":{"Name":"My Events","Folder":"raw","DocString":"one\nevent","DefaultColumn":null,"OrderedColumns":[{"Name":"Name","Type":"System.String"},{"Name":"SessionId","Type":"System.Int32","CslType":"int"}]}},"PrettyName":null,"MajorVersion":1,"MinorVersion":1,"Functions":{"Top":{"Name":"Top","Body":"{ SECRETBODY }"}}}}}"#;

    #[test]
    fn a_schema_is_read_by_name_and_leaves_bodies_out() {
        let entities = read_schema(SCHEMA, "testdb").unwrap();
        assert_eq!(entities.len(), 2);
        assert_eq!(entities[0].columns[0].1, "string");
        assert_eq!(entities[0].columns[1].1, "int");
        let text = schema_text(&entities);
        assert!(text.contains("['My Events']"), "{text}");
        assert!(text.contains("// one event"), "{text}");
        assert!(!text.contains("SECRETBODY"));
        assert!(!schema_json(&entities).to_string().contains("SECRETBODY"));
    }

    #[test]
    fn a_schema_that_is_not_one_is_an_error() {
        assert!(read_schema("", "db").is_err());
        assert!(read_schema("{}", "db").is_err());
        assert!(read_schema(SCHEMA, "other").is_err());
    }

    #[test]
    fn lint_fails_only_at_the_chosen_severity() {
        let finding = |severity| KqlDiagnostic {
            start: 9,
            end: 10,
            severity,
            code: "KQL999",
            message: "odd".to_string(),
            evidence: String::new(),
            fix: None,
        };
        let warning = [finding(KqlSeverity::Warning)];
        let kql = "T\n| take 1";
        assert!(
            lint_report(kql, &warning, true, FailOn::Error)
                .failed
                .is_none()
        );
        let strict = lint_report(kql, &warning, false, FailOn::Warning);
        assert_eq!(strict.failed.unwrap().exit, ExitCode::AssertionFailed);
        assert!(strict.text.starts_with("line 2: warning KQL999: odd"));
        assert!(strict.text.contains("names were not checked"));
    }

    #[test]
    fn format_check_reports_without_printing() {
        let source = |kql: &str| Source {
            kql: Some(kql.to_string()),
            file: None,
        };
        let done = format_text(source("T|take 1"), false, false).unwrap();
        assert_eq!(done.data["changed"], true);
        assert!(
            format_text(source(&done.text), true, false)
                .unwrap()
                .failed
                .is_none()
        );
        let bad = format_text(source("T|take 1"), true, false).unwrap();
        assert_eq!(bad.failed.unwrap().exit, ExitCode::AssertionFailed);
        assert!(bad.text.is_empty());
        assert!(format_text(source(".drop table T"), false, false).is_err());
    }

    #[test]
    fn a_figure_the_cluster_left_out_is_absent() {
        let statistics = ServerStatistics {
            rows_scanned: Some(4),
            raw_json: "{}".to_string(),
            ..Default::default()
        };
        assert_eq!(statistics_json(&statistics), json!({ "rows_scanned": 4 }));
    }
}
