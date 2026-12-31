//! `sqlly-cli fabric schema`: warehouse scripting, schema compare, data
//! checks and migration checks. Works from script files, the sample, or a
//! warehouse read with a SQL token. Nothing here changes a warehouse: every
//! command prints text.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_engines::tds::{SqlServerTransport, TiberiusTransport};
use sqlly_fabric::ResourceKey;
use sqlly_fabric::schema::catalog::{CATALOG_ROW_CAP, Catalog, CatalogPart, UnreadProblem};
use sqlly_fabric::schema::checks::{self, Outcome, outcome};
use sqlly_fabric::schema::compare::{Effect, compare, deploy_script, likely_renames};
use sqlly_fabric::schema::depends::dependencies;
use sqlly_fabric::schema::migrate::{Level, Origin, analyze, copy_steps};
use sqlly_fabric::schema::movement::{FileType, copy_into, create_table_as, export_script};
use sqlly_fabric::schema::parse::{decode_script, parse_script};
use sqlly_fabric::schema::relations::{mermaid, relations};
use sqlly_fabric::schema::script::{
    TableRows, data_query, may_be_cut, script_catalog, unscripted_keys,
};
use sqlly_fabric::schema::{project, samples};
use sqlly_intel::fabric_tsql::{FabricSqlMode, lint_fabric_tsql};

use super::{CmdContext, OutputFormat, csv_field};

/// Where the SQL token comes from. A flag would end up in shell history.
const SQL_TOKEN_VAR: &str = "FABRIC_SQL_TOKEN";

#[derive(Args, Debug)]
pub struct SchemaArgs {
    #[command(subcommand)]
    pub command: SchemaCommand,
}

#[derive(Args, Debug, Default)]
pub struct Input {
    /// A script with the CREATE statements to work on.
    #[arg(long, conflicts_with_all = ["server", "database"])]
    pub file: Option<PathBuf>,
    /// SQL connection string host of the warehouse, read with the token in FABRIC_SQL_TOKEN (audience https://database.windows.net).
    #[arg(long, requires = "database")]
    pub server: Option<String>,
    /// Warehouse name on that host.
    #[arg(long, requires = "server")]
    pub database: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum SchemaCommand {
    /// Script every table, key, view, function and procedure as CREATE statements.
    Script {
        #[command(flatten)]
        input: Input,
        /// Also script up to this many rows of every table (reads the tables).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        rows: Option<u32>,
    },
    /// Compare two schemas and say what each change does to the data.
    Compare {
        #[command(flatten)]
        input: Input,
        /// The script to bring up to the source.
        #[arg(long, conflicts_with_all = ["target_server", "target_database"])]
        target_file: Option<PathBuf>,
        /// Host of the warehouse to bring up to the source.
        #[arg(long, requires = "target_database")]
        target_server: Option<String>,
        #[arg(long, requires = "target_server")]
        target_database: Option<String>,
        /// Print the deploy script instead of the list of changes.
        #[arg(long)]
        deploy_script: bool,
        /// Write drops as statements rather than comments.
        #[arg(long)]
        include_drops: bool,
        /// Exit non-zero when a change loses data.
        #[arg(long)]
        fail_on_data_loss: bool,
    },
    /// What uses what, read from the code and the declared foreign keys.
    Deps {
        #[command(flatten)]
        input: Input,
    },
    /// Table relations as a list, or a Mermaid ER diagram with `--format mermaid`.
    Diagram {
        #[command(flatten)]
        input: Input,
    },
    /// Checks for keys the warehouse does not enforce. Prints the plan, or counts bad rows with `--run`.
    Checks {
        #[command(flatten)]
        input: Input,
        /// Run the counting queries (reads the tables).
        #[arg(long)]
        run: bool,
        /// Exit non-zero when a check finds bad rows or could not run.
        #[arg(long, requires = "run")]
        fail_on_bad_rows: bool,
    },
    /// Print COPY INTO and CREATE TABLE AS SELECT statements for one table.
    Load {
        #[command(flatten)]
        input: Input,
        /// `schema.table`
        #[arg(long)]
        table: String,
        /// Address of the files in Azure storage or OneLake.
        #[arg(long)]
        address: Option<String>,
        #[arg(long, value_enum)]
        file_type: Option<FileTypeArg>,
    },
    /// Print a DuckDB script that writes one table from OneLake to a local file.
    Export {
        #[command(flatten)]
        input: Input,
        /// `schema.table`
        #[arg(long)]
        table: String,
        #[arg(long)]
        workspace_id: String,
        /// ID of the warehouse.
        #[arg(long)]
        item_id: String,
        /// Folder the file goes to.
        #[arg(long)]
        folder: String,
        #[arg(long, value_enum, default_value = "parquet")]
        file_type: FileTypeArg,
    },
    /// Write a SQL database project (SDK style) for the warehouse into a new folder.
    Project {
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        name: String,
        /// Folder to create. Must not exist.
        #[arg(long)]
        out: PathBuf,
    },
    /// Check a SQL Server, Azure SQL or Synapse script against Fabric Data Warehouse.
    Migrate {
        /// Script with the source's CREATE statements.
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "sql-server2022")]
        origin: OriginArg,
        /// What to print.
        #[arg(long, value_enum, default_value = "findings")]
        show: MigrateShow,
        /// Exit non-zero when something must be fixed by hand.
        #[arg(long)]
        fail_on_fixes: bool,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum FileTypeArg {
    Parquet,
    Csv,
    Jsonl,
}

impl From<FileTypeArg> for FileType {
    fn from(value: FileTypeArg) -> Self {
        match value {
            FileTypeArg::Parquet => Self::Parquet,
            FileTypeArg::Csv => Self::Csv,
            FileTypeArg::Jsonl => Self::JsonLines,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum OriginArg {
    SqlServer2022,
    SqlServerOlder,
    AzureSql,
    ManagedInstance,
    Synapse,
}

impl From<OriginArg> for Origin {
    fn from(value: OriginArg) -> Self {
        match value {
            OriginArg::SqlServer2022 => Self::SqlServer2022,
            OriginArg::SqlServerOlder => Self::SqlServerOlder,
            OriginArg::AzureSql => Self::AzureSqlDatabase,
            OriginArg::ManagedInstance => Self::ManagedInstance,
            OriginArg::Synapse => Self::Synapse,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum MigrateShow {
    /// Every finding.
    Findings,
    /// The schema as Fabric takes it.
    Script,
    /// How to copy the data, table by table.
    CopySteps,
}

/// A list to print in the chosen format.
struct Report {
    json: Value,
    notes: Vec<String>,
    headers: Vec<&'static str>,
    rows: Vec<Vec<String>>,
}

impl Report {
    fn print(self, format: OutputFormat) -> Result<String, String> {
        match format {
            OutputFormat::Json => {
                serde_json::to_string_pretty(&self.json).map_err(|e| e.to_string())
            }
            OutputFormat::Csv => {
                // Notes go to stderr so the CSV stays a CSV.
                for note in &self.notes {
                    eprintln!("{note}");
                }
                let line = |cells: Vec<String>| {
                    let cells: Vec<String> = cells.iter().map(|c| csv_field(c)).collect();
                    cells.join(",")
                };
                let mut out = vec![line(self.headers.iter().map(|h| h.to_string()).collect())];
                out.extend(self.rows.into_iter().map(line));
                Ok(out.join("\n"))
            }
            OutputFormat::Markdown => {
                let cell = |c: &str| c.replace('|', "\\|").replace(['\r', '\n'], " ");
                let mut out: Vec<String> = self.notes.iter().map(|n| format!("> {n}\n")).collect();
                out.push(format!("| {} |", self.headers.join(" | ")));
                out.push(format!("|{}", " --- |".repeat(self.headers.len())));
                out.extend(self.rows.iter().map(|row| {
                    let cells: Vec<String> = row.iter().map(|c| cell(c)).collect();
                    format!("| {} |", cells.join(" | "))
                }));
                Ok(out.join("\n"))
            }
            _ => Err("this command prints json, csv or markdown".into()),
        }
    }
}

/// A warehouse to query, and the token to do it with.
struct Server(sqlly_core::ConnectionProfile);

impl Server {
    fn new(host: &str, database: &str) -> Result<Self, String> {
        // The token opens every SQL server the account can reach, so it only
        // goes to a Fabric host.
        if !sqlly_services::fabric_host::is_warehouse_host(host) {
            return Err(format!(
                "{host} is not a Fabric warehouse host (*.datawarehouse.fabric.microsoft.com)"
            ));
        }
        let token = std::env::var(SQL_TOKEN_VAR)
            .ok()
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "set {SQL_TOKEN_VAR} to an Entra token for https://database.windows.net to read a warehouse"
                )
            })?;
        let mut profile =
            sqlly_core::ConnectionProfile::azure_sql_entra_browser(database, host, database);
        profile.runtime_entra_access_token = Some(token.trim().to_string());
        Ok(Self(profile))
    }

    /// The first result set of `sql`, as text.
    async fn rows(&self, sql: &str, cap: usize) -> Result<Vec<Vec<Option<String>>>, String> {
        let events = sqlly_core::EventBus::new(1024);
        let _listener = events.subscribe();
        let (tx, mut rx) = sqlly_core::row_channel(8);
        let run = async {
            let result = TiberiusTransport
                .execute_query(&self.0, sql, &events, Some(&tx))
                .await;
            // Ends the reader below.
            drop(tx);
            result
        };
        let read = async {
            let mut rows = Vec::new();
            while let Some(batch) = rx.recv().await {
                if batch.result_set_index == 0 {
                    let room = cap.saturating_sub(rows.len());
                    rows.extend(batch.rows.into_iter().take(room));
                }
            }
            rows
        };
        let (result, rows) = tokio::join!(run, read);
        result.map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| row.into_iter().map(cell_text).collect())
            .collect())
    }

    async fn catalog(&self) -> Result<Catalog, String> {
        let mut catalog = Catalog::default();
        for part in CatalogPart::ALL {
            let rows = self.rows(&part.sql(), CATALOG_ROW_CAP).await;
            if part == CatalogPart::Columns
                && let Err(error) = &rows
            {
                return Err(error.clone());
            }
            catalog.apply(part, rows);
        }
        Ok(catalog)
    }
}

fn cell_text(cell: sqlly_core::CellValue) -> Option<String> {
    use sqlly_core::CellValue;
    match cell {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(if b { "1" } else { "0" }.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(n) => Some(n.to_string()),
        CellValue::String(text) => Some(text),
        // Binary columns are asked for as text, so none come back.
        CellValue::Bytes(_) => Some(String::new()),
    }
}

fn read_script(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    decode_script(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// A schema, the server it came from, and what is missing from it.
struct Loaded {
    catalog: Catalog,
    server: Option<Server>,
    notes: Vec<String>,
    /// Some tables or columns are missing, so finding nothing proves nothing.
    tables_missing: bool,
}

async fn load(
    file: Option<&Path>,
    server: Option<&str>,
    database: Option<&str>,
    sample: Option<fn() -> Catalog>,
) -> Result<Loaded, String> {
    let mut tables_missing = false;
    let (catalog, server, mut notes) = if let Some(sample) = sample {
        (sample(), None, Vec::new())
    } else if let Some(path) = file {
        let parsed = parse_script(&read_script(path)?);
        tables_missing = parsed.catalog.skipped_tables;
        let notes = parsed
            .skipped
            .iter()
            .map(|s| format!("Not read from {}: {s}", path.display()))
            .collect();
        (parsed.catalog, None, notes)
    } else if let (Some(host), Some(database)) = (server, database) {
        let server = Server::new(host, database)?;
        (server.catalog().await?, Some(server), Vec::new())
    } else {
        return Err("give --file, --server with --database, or --sample".into());
    };
    notes.extend(catalog.unread.iter().map(|u| match &u.problem {
        UnreadProblem::Failed(error) => format!("Could not read the {}: {error}", u.part.label()),
        UnreadProblem::CutOff => format!("Too many {} to read them all", u.part.label()),
    }));
    let hidden = catalog
        .modules
        .iter()
        .filter(|m| m.definition.is_none())
        .count();
    if hidden > 0 {
        notes.push(format!(
            "{hidden} views, functions or procedures have no readable definition"
        ));
    }
    // Scripts leave these out, so say it here too.
    notes.extend(unscripted_keys(&catalog).iter().map(|k| k.message()));
    notes.extend(catalog.protections.iter().map(|p| p.message()));
    if catalog.tables.is_empty() {
        notes.push("No tables were found, or this account cannot see any".into());
    }
    tables_missing |= catalog.is_unread(CatalogPart::Columns);
    Ok(Loaded {
        catalog,
        server,
        notes,
        tables_missing,
    })
}

async fn load_input(input: &Input, ctx: &CmdContext) -> Result<Loaded, String> {
    load(
        input.file.as_deref(),
        input.server.as_deref(),
        input.database.as_deref(),
        ctx.sample.then_some(samples::dev as fn() -> Catalog),
    )
    .await
}

fn find<'a>(
    catalog: &'a Catalog,
    name: &str,
) -> Result<&'a sqlly_fabric::schema::catalog::Table, String> {
    let (schema, table) = name.split_once('.').unwrap_or(("dbo", name));
    catalog
        .table(schema, table)
        .ok_or_else(|| format!("there is no table {schema}.{table}"))
}

/// The word serde writes for a plain enum.
fn word(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

/// `script` with the notes above it as comments, so it still runs.
fn with_notes(notes: &[String], script: String) -> String {
    let mut out = String::new();
    for note in notes {
        out.push_str("-- ");
        out.push_str(&sqlly_fabric::schema::token::comment(note));
        out.push('\n');
    }
    out + &script
}

pub(crate) async fn run(args: SchemaArgs, ctx: &CmdContext) -> Result<String, String> {
    match args.command {
        SchemaCommand::Script { input, rows } => script(&input, rows, ctx).await,
        SchemaCommand::Compare {
            input,
            target_file,
            target_server,
            target_database,
            deploy_script: as_script,
            include_drops,
            fail_on_data_loss,
        } => {
            let source = load_input(&input, ctx).await?;
            let target = load(
                target_file.as_deref(),
                target_server.as_deref(),
                target_database.as_deref(),
                ctx.sample.then_some(samples::test as fn() -> Catalog),
            )
            .await
            .map_err(|e| format!("target: {e}"))?;
            compare_report(
                source,
                target,
                as_script,
                include_drops,
                fail_on_data_loss,
                ctx,
            )
        }
        SchemaCommand::Deps { input } => {
            let loaded = load_input(&input, ctx).await?;
            let (found, incomplete) = dependencies(&loaded.catalog);
            let mut notes = loaded.notes;
            notes.push(
                "Parsed from the code. Dynamic SQL and other databases' code are not seen.".into(),
            );
            if !incomplete.is_empty() {
                notes.push(format!("Not read in full: {}", incomplete.join(", ")));
            }
            Report {
                json: json!({ "dependencies": found, "incomplete": incomplete, "notes": notes }),
                headers: vec!["object", "use", "uses", "found by", "in this schema"],
                rows: found
                    .iter()
                    .map(|d| {
                        vec![
                            d.from.clone(),
                            word(&d.how),
                            d.to.clone(),
                            word(&d.source),
                            d.found.to_string(),
                        ]
                    })
                    .collect(),
                notes,
            }
            .print(ctx.format)
        }
        SchemaCommand::Diagram { input } => {
            let loaded = load_input(&input, ctx).await?;
            if ctx.format == OutputFormat::Mermaid {
                return Ok(mermaid(&loaded.catalog));
            }
            let found = relations(&loaded.catalog);
            Report {
                json: json!({ "relations": found, "notes": loaded.notes }),
                headers: vec!["table", "columns", "parent", "parent columns", "guessed"],
                rows: found
                    .iter()
                    .map(|r| {
                        vec![
                            r.child.clone(),
                            r.child_columns.join(", "),
                            r.parent.clone(),
                            r.parent_columns.join(", "),
                            r.guessed.to_string(),
                        ]
                    })
                    .collect(),
                notes: loaded.notes,
            }
            .print(ctx.format)
        }
        SchemaCommand::Checks {
            input,
            run,
            fail_on_bad_rows,
        } => check_report(load_input(&input, ctx).await?, run, fail_on_bad_rows, ctx).await,
        SchemaCommand::Load {
            input,
            table,
            address,
            file_type,
        } => {
            let loaded = load_input(&input, ctx).await?;
            let table = find(&loaded.catalog, &table)?;
            let copy = match address {
                Some(address) => {
                    let file = file_type
                        .map(FileType::from)
                        .or_else(|| FileType::from_address(&address))
                        .ok_or("give --file-type: the address does not show it")?;
                    let sql = copy_into(table, &address, file)
                        .map_err(|p| format!("the address cannot be used: {}", word(&p)))?;
                    format!("{sql}\n\n")
                }
                None => String::new(),
            };
            let select = create_table_as(table, &format!("{}_copy", table.name));
            Ok(with_notes(&loaded.notes, format!("{copy}{select}")))
        }
        SchemaCommand::Export {
            input,
            table,
            workspace_id,
            item_id,
            folder,
            file_type,
        } => {
            let loaded = load_input(&input, ctx).await?;
            let item = ResourceKey {
                workspace_id,
                item_id,
            };
            export_script(
                &item,
                find(&loaded.catalog, &table)?,
                file_type.into(),
                &folder,
            )
        }
        SchemaCommand::Project { input, name, out } => {
            let loaded = load_input(&input, ctx).await?;
            write_project(&name, &out, &loaded, &input)
        }
        SchemaCommand::Migrate {
            file,
            origin,
            show,
            fail_on_fixes,
        } => {
            let sql = match (&file, ctx.sample) {
                (Some(path), _) => read_script(path)?,
                (None, true) => samples::SQL_SERVER.to_string(),
                (None, false) => return Err("give --file or --sample".into()),
            };
            migrate_report(&sql, origin.into(), show, fail_on_fixes, ctx.format)
        }
    }
}

async fn script(input: &Input, rows: Option<u32>, ctx: &CmdContext) -> Result<String, String> {
    let loaded = load_input(input, ctx).await?;
    let mut data: Vec<TableRows> = Vec::new();
    match (rows, &loaded.server) {
        (None, _) => {}
        (Some(_), None) if ctx.sample => data = samples::rows(),
        (Some(_), None) => return Err("--rows needs --server and --database".into()),
        (Some(limit), Some(server)) => {
            let limit = limit as usize;
            for table in &loaded.catalog.tables {
                let mut entry = TableRows {
                    schema: table.schema.clone(),
                    table: table.name.clone(),
                    ..TableRows::default()
                };
                match server.rows(&data_query(table, limit), limit + 1).await {
                    Ok(mut rows) => {
                        entry.cut_off = rows.len() > limit;
                        rows.truncate(limit);
                        if rows.iter().flatten().flatten().any(|c| may_be_cut(c)) {
                            entry.error =
                                Some("a value is longer than 8 KB, too long to script".into());
                        } else {
                            entry.rows = rows;
                        }
                    }
                    Err(error) => entry.error = Some(error),
                }
                data.push(entry);
            }
        }
    }
    Ok(with_notes(
        &loaded.notes,
        script_catalog(&loaded.catalog, &data).text,
    ))
}

fn compare_report(
    source: Loaded,
    target: Loaded,
    as_script: bool,
    drops: bool,
    fail_on_data_loss: bool,
    ctx: &CmdContext,
) -> Result<String, String> {
    let changes = compare(&source.catalog, &target.catalog);
    let mut notes: Vec<String> = source
        .notes
        .iter()
        .map(|n| format!("Source: {n}"))
        .collect();
    notes.extend(target.notes.iter().map(|n| format!("Target: {n}")));
    for (table, old, new, statement) in likely_renames(&source.catalog, &changes, &target.catalog) {
        notes.push(format!(
            "{table}: {old} may have been renamed to {new}. Renaming keeps the data: {statement}"
        ));
    }
    let lost = changes
        .iter()
        .filter(|c| c.effect == Effect::LosesData)
        .count();
    let text = if as_script {
        with_notes(
            &notes,
            deploy_script(&source.catalog, &target.catalog, &changes, drops),
        )
    } else {
        Report {
            json: json!({ "changes": changes, "losesData": lost, "notes": notes }),
            headers: vec![
                "effect", "object", "part", "change", "source", "target", "git sync",
            ],
            rows: changes
                .iter()
                .map(|c| {
                    vec![
                        word(&c.effect),
                        c.object.clone(),
                        c.part.clone(),
                        word(&c.what),
                        c.source.clone(),
                        c.target.clone(),
                        word(&c.git),
                    ]
                })
                .collect(),
            notes,
        }
        .print(ctx.format)?
    };
    if fail_on_data_loss && lost > 0 {
        return Err(format!("{text}\n\n{lost} changes lose data"));
    }
    if fail_on_data_loss && (source.tables_missing || target.tables_missing) {
        return Err(format!(
            "{text}\n\nNot every table could be read, so a loss of data cannot be ruled out"
        ));
    }
    Ok(text)
}

async fn check_report(
    loaded: Loaded,
    run: bool,
    fail_on_bad_rows: bool,
    ctx: &CmdContext,
) -> Result<String, String> {
    let plan = checks::plan(&loaded.catalog);
    if run && loaded.server.is_none() && !ctx.sample {
        return Err("--run needs --server and --database".into());
    }
    let mut outcomes = vec![Outcome::Waiting; plan.checks.len()];
    if run {
        for (check, slot) in plan.checks.iter().zip(&mut outcomes) {
            *slot = outcome(match &loaded.server {
                Some(server) => server
                    .rows(&check.count_sql, 1)
                    .await
                    .map(|rows| rows.into_iter().next()?.into_iter().next().flatten()),
                None => Ok(Some(samples::check_count(check).to_string())),
            });
        }
    }
    let mut rows: Vec<Vec<String>> = plan
        .checks
        .iter()
        .zip(&outcomes)
        .map(|(c, o)| {
            vec![
                match o {
                    Outcome::Waiting => "not run".into(),
                    Outcome::Passed => "passed".into(),
                    Outcome::Found(n) => format!("{n} found"),
                    Outcome::Failed(error) => format!("failed: {error}"),
                },
                word(&c.kind),
                c.table.clone(),
                c.key.clone(),
                c.columns.join(", "),
            ]
        })
        .collect();
    rows.extend(plan.skipped.iter().map(|s| {
        vec![
            "not checked".into(),
            word(&s.why),
            s.table.clone(),
            s.key.clone(),
            String::new(),
        ]
    }));
    let bad = outcomes
        .iter()
        .filter(|o| matches!(o, Outcome::Found(_) | Outcome::Failed(_)))
        .count();
    let results: Vec<Value> = plan
        .checks
        .iter()
        .zip(&outcomes)
        .map(|(check, outcome)| json!({ "check": check, "outcome": outcome }))
        .collect();
    let text = Report {
        json: json!({ "checks": results, "notChecked": plan.skipped, "notes": loaded.notes }),
        headers: vec!["result", "check", "table", "key", "columns"],
        rows,
        notes: loaded.notes,
    }
    .print(ctx.format)?;
    if fail_on_bad_rows && bad > 0 {
        return Err(format!(
            "{text}\n\n{bad} checks found bad rows or could not run"
        ));
    }
    let missing = plan.could_not_run();
    if fail_on_bad_rows && (missing > 0 || loaded.tables_missing) {
        return Err(format!(
            "{text}\n\n{missing} declared or unread keys were not checked{}",
            if loaded.tables_missing {
                ", and not every table could be read"
            } else {
                ""
            }
        ));
    }
    Ok(text)
}

fn write_project(name: &str, out: &Path, loaded: &Loaded, input: &Input) -> Result<String, String> {
    let fail = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    // Fails when the folder exists, so no file is written over.
    std::fs::create_dir(out).map_err(|e| fail(out, e))?;
    let mut lines = loaded.notes.clone();
    for file in project::files(name, &loaded.catalog) {
        let path = out.join(&file.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| fail(parent, e))?;
        }
        std::fs::write(&path, &file.text).map_err(|e| fail(&path, e))?;
        lines.push(path.display().to_string());
    }
    lines.push(String::new());
    lines.push(project::commands(
        name,
        input.server.as_deref(),
        input.database.as_deref(),
    ));
    Ok(lines.join("\n"))
}

/// Line and reason of everything a warehouse does not take in `sql`.
pub(crate) fn lint(sql: &str) -> Vec<(usize, String)> {
    lint_fabric_tsql(sql, FabricSqlMode::Warehouse)
        .into_iter()
        .map(|d| (d.line, d.message))
        .collect()
}

fn migrate_report(
    sql: &str,
    origin: Origin,
    show: MigrateShow,
    fail_on_fixes: bool,
    format: OutputFormat,
) -> Result<String, String> {
    let m = analyze(sql, &lint);
    let (fix, check, done) = m.counts();
    let text = match show {
        MigrateShow::Script => m.script(),
        MigrateShow::CopySteps => copy_steps(&m, origin)
            .into_iter()
            .map(|step| step.script)
            .collect::<Vec<_>>()
            .join("\n"),
        MigrateShow::Findings if format == OutputFormat::Markdown => m.report(),
        MigrateShow::Findings => Report {
            json: json!({
                "tables": m.source.tables.len(),
                "modules": m.source.modules.len(),
                "fix": fix,
                "check": check,
                "done": done,
                "findings": m.findings,
            }),
            notes: Vec::new(),
            headers: vec!["level", "object", "part", "from", "to", "note"],
            rows: m
                .findings
                .iter()
                .map(|f| {
                    vec![
                        word(&f.level),
                        f.object.clone(),
                        f.part.clone(),
                        f.from.clone(),
                        f.to.clone(),
                        f.issue.message().to_string(),
                    ]
                })
                .collect(),
        }
        .print(format)?,
    };
    if fail_on_fixes && m.findings.iter().any(|f| f.level == Level::Fix) {
        return Err(format!("{text}\n\n{fix} things must be fixed by hand"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(format: OutputFormat) -> CmdContext {
        CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format,
            now: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn the_sample_compare_names_the_loss_and_can_fail_a_build() {
        let compare = |fail_on_data_loss| SchemaArgs {
            command: SchemaCommand::Compare {
                input: Input::default(),
                target_file: None,
                target_server: None,
                target_database: None,
                deploy_script: false,
                include_drops: false,
                fail_on_data_loss,
            },
        };
        let ctx = ctx(OutputFormat::Csv);
        let text = run(compare(false), &ctx).await.unwrap();
        assert!(text.starts_with("effect,object"), "{text}");
        assert!(run(compare(true), &ctx).await.is_err());
    }

    async fn load_text(name: &str, sql: &str) -> Loaded {
        let file = format!("sqlly-schema-{}-{name}.sql", std::process::id());
        let path = std::env::temp_dir().join(file);
        std::fs::write(&path, sql).unwrap();
        let loaded = load(Some(&path), None, None, None).await;
        std::fs::remove_file(&path).ok();
        loaded.unwrap()
    }

    #[tokio::test]
    async fn a_table_that_was_not_read_fails_the_data_loss_gate() {
        let ctx = ctx(OutputFormat::Json);
        let whole = "CREATE TABLE a (x int);";
        let cut = "CREATE TABLE a (x int); ALTER TABLE a DROP COLUMN y;";
        let source = load_text("s1", whole).await;
        let target = load_text("t1", whole).await;
        assert!(compare_report(source, target, false, false, true, &ctx).is_ok());
        let source = load_text("s2", cut).await;
        let target = load_text("t2", whole).await;
        let error = compare_report(source, target, false, false, true, &ctx).unwrap_err();
        assert!(error.contains("cannot be ruled out"), "{error}");
    }

    #[tokio::test]
    async fn notes_above_a_script_are_comments() {
        let ctx = ctx(OutputFormat::Json);
        let source = load_text("n1", "GRANT SELECT ON a TO [r]").await;
        let target = load_text("n2", "GRANT SELECT ON a TO [r]").await;
        let sql = compare_report(source, target, true, false, false, &ctx).unwrap();
        assert!(sql.contains("-- Source: Not read from"), "{sql}");
        assert!(sql.lines().all(|l| l.starts_with("--")), "{sql}");
        assert_eq!(with_notes(&["a\nb".into()], "x".into()), "-- a b\nx");
    }

    #[tokio::test]
    async fn a_key_that_was_not_checked_fails_the_gate_and_is_named() {
        let ctx = ctx(OutputFormat::Json);
        let sql = "CREATE TABLE a (x int); ALTER TABLE a ADD CONSTRAINT FK_z FOREIGN KEY (x) REFERENCES gone (x);";
        let loaded = load_text("k1", sql).await;
        let error = check_report(loaded, true, true, &ctx).await.unwrap_err();
        assert!(error.contains("1 declared or unread keys"), "{error}");
        let sql = "CREATE TABLE a (x int); ALTER TABLE a ADD CONSTRAINT U UNIQUE;";
        let loaded = load_text("k2", sql).await;
        assert!(
            loaded.notes[0].contains("UNIQUE [U] of dbo.a"),
            "{:?}",
            loaded.notes
        );
    }

    #[test]
    fn the_token_only_goes_to_a_fabric_host() {
        let error = Server::new("example.com", "Sales").err().unwrap();
        assert!(error.contains("not a Fabric warehouse host"), "{error}");
    }

    #[test]
    fn a_project_never_writes_over_a_folder() {
        let dir = std::env::temp_dir();
        let loaded = Loaded {
            catalog: samples::dev(),
            server: None,
            notes: Vec::new(),
            tables_missing: false,
        };
        assert!(write_project("Sales", &dir, &loaded, &Input::default()).is_err());
    }

    #[test]
    fn a_migration_can_fail_a_build() {
        let show = MigrateShow::Findings;
        let origin = Origin::Synapse;
        let format = OutputFormat::Json;
        assert!(migrate_report(samples::SQL_SERVER, origin, show, false, format).is_ok());
        assert!(migrate_report(samples::SQL_SERVER, origin, show, true, format).is_err());
    }
}
