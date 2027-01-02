use crate::agent::connections::{
    StoreFile, apply_database_override, effective_database, inherited_safety, is_production,
    load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode};
use serde_json::{Value, json};
use sqlly_services::audit_trail::rules::Rules;
use sqlly_services::audit_trail::{AuditAction, AuditEntry, AuditError};
use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow, PrimaryKeyRow};
use sqlly_services::transfer::plan::{
    NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable, chosen_parents,
};
use sqlly_services::transfer::run::{
    TransferCancel, TransferOutcome, TransferProgress, run_transfer,
};
use sqlly_services::transfer::sink::{TransferSink, open_sink};
use std::collections::HashMap;
use std::io::{IsTerminal, Write};

#[derive(clap::Args, Debug, Clone)]
pub struct TransferArgs {
    /// Saved source connection name or id (see `connections list`).
    pub connection: String,
    #[arg(long)]
    pub database: Option<String>,
    /// Saved target connection name or id.
    #[arg(long)]
    pub target_profile: String,
    #[arg(long)]
    pub target_database: Option<String>,
    #[arg(long)]
    pub target_schema: Option<String>,
    #[arg(long, value_parser = ["create", "append", "truncate", "upsert"])]
    pub mode: String,
    #[arg(long, default_value = "as-is", value_parser = ["as-is", "lower", "upper"])]
    pub casing: String,
    /// Table to copy (`schema.name` or bare name; default schema `dbo`). Repeat for multiple tables.
    #[arg(long = "table", value_name = "TABLE", required = true)]
    pub tables: Vec<String>,
}

pub async fn run(args: TransferArgs, json: bool) -> ExitCode {
    match run_inner(args).await {
        Ok(outcome) => finish_outcome(json, outcome),
        Err(err) => crate::agent::emit(json, None, Err(err)),
    }
}

fn finish_outcome(json: bool, outcome: TransferOutcome) -> ExitCode {
    let data = outcome_to_json(&outcome);
    if outcome.cancelled {
        if json {
            print_json(&json!({
                "ok": false,
                "data": data,
                "error": {
                    "code": "cancelled",
                    "message": "transfer cancelled",
                },
            }));
        } else {
            print_json(&data);
        }
        return ExitCode::Cancelled;
    }
    if outcome.error.is_some() {
        if json {
            print_json(&json!({
                "ok": false,
                "data": data,
                "error": {
                    "code": "transfer",
                    "message": outcome.error.as_ref().map(ToString::to_string),
                },
            }));
        } else {
            print_json(&data);
        }
        return ExitCode::Error;
    }
    crate::agent::emit(json, None, Ok(data))
}

async fn run_inner(args: TransferArgs) -> Result<TransferOutcome, CliError> {
    let store = load_store(&store_path())?;
    let mut source_profile = resolve_connection(&store, &args.connection)?;
    source_profile = apply_database_override(source_profile, args.database)?;
    let source_db = effective_database(&source_profile)?;

    let mut target_profile = resolve_connection(&store, &args.target_profile)?;
    target_profile = apply_database_override(target_profile, args.target_database)?;

    super::connections::ensure_direct_writes(&store, &target_profile)?;
    if is_production(&store, &target_profile) {
        return Err(CliError::policy(
            "writes are refused on production connections from the CLI",
            Some(
                "use the app's production unlock, or run against a non-production connection"
                    .into(),
            ),
        ));
    }

    let mode = parse_mode(&args.mode)?;
    let casing = parse_casing(&args.casing)?;
    let parsed_tables = parse_tables(&args.tables)?;

    admit_source(
        &Rules::load(),
        counts_as_production(&store, &source_profile),
        &source_profile,
        &args.tables,
        sqlly_services::audit_trail::record,
    )?;
    // There the database is where the rows go, so it has to be known.
    let typed = args
        .target_schema
        .filter(|schema| !schema.trim().is_empty());
    let (target_db, target_schema) =
        if typed.is_none() && sqlly_services::schema_is_database(target_profile.database_type) {
            let database = effective_database(&target_profile)?;
            (database.clone(), Some(database))
        } else {
            (target_profile.database.clone().unwrap_or_default(), typed)
        };

    let services = sqlly_services::Services::new();
    let plan = build_plan(
        &services,
        &source_profile,
        &source_db,
        &parsed_tables,
        &target_profile,
        target_schema,
        mode,
        casing,
    )
    .await?;

    for table in &plan.tables {
        eprintln!(
            "transfer: {}",
            sqlly_services::route_label(&plan, table, &target_db)
        );
    }

    let mut sink = open_sink(&target_profile).await.map_err(CliError::from)?;

    let cancel = TransferCancel::default();
    let cancel_for_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_for_signal.request();
        }
    });

    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(64);
    let progress_task = tokio::spawn(async move {
        while let Some(event) = progress_rx.recv().await {
            eprintln!("{}", format_progress(&event));
            if matches!(event, TransferProgress::Finished(_)) {
                break;
            }
        }
    });

    let outcome = run_transfer(
        &services,
        &source_profile,
        &mut sink as &mut dyn TransferSink,
        &plan,
        progress_tx,
        cancel,
    )
    .await;

    let _ = progress_task.await;
    Ok(outcome)
}

/// Whether the Production rules treat `source` as production.
fn counts_as_production(store: &StoreFile, source: &sqlly_core::ConnectionProfile) -> bool {
    is_production(store, source) || inherited_safety(store, source).0
}

/// Put on record that whole tables leave `source`, or that they may not.
/// Where the rules ask for a record nothing leaves without one; elsewhere a
/// warning is enough.
fn admit_source(
    rules: &Rules,
    production: bool,
    source: &sqlly_core::ConnectionProfile,
    tables: &[String],
    record: impl FnOnce(AuditEntry) -> Result<(), AuditError>,
) -> Result<(), CliError> {
    let refused = rules.blocks_table_export(production);
    let action = if refused {
        AuditAction::Refusal
    } else {
        AuditAction::Export
    };
    let entry = AuditEntry::new(action)
        .on(source)
        .subject(format!("transfer: {}", tables.join(", ")));
    let recorded = record(entry);
    if refused {
        return Err(CliError::policy(
            "the Production rules block copying whole tables out of a production connection",
            Some("change that in the app, under Audit Trail".into()),
        ));
    }
    match recorded {
        Err(e) if rules.records_statements(production) => {
            Err(CliError::io(format!("not run, it cannot be recorded: {e}")))
        }
        Err(e) => {
            eprintln!("warning: this transfer is missing from the audit log: {e}");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn build_plan(
    services: &sqlly_services::Services,
    source_profile: &sqlly_core::ConnectionProfile,
    source_db: &str,
    parsed_tables: &[(Option<String>, String)],
    target_profile: &sqlly_core::ConnectionProfile,
    target_schema: Option<String>,
    mode: TransferMode,
    casing: NameCasing,
) -> Result<TransferPlan, CliError> {
    let columns = services
        .metadata
        .list_full_columns(source_profile, source_db)
        .await?;
    let primary_keys = services
        .metadata
        .list_primary_keys(source_profile, source_db)
        .await?;
    let foreign_keys = services
        .metadata
        .list_foreign_keys(source_profile, source_db)
        .await?;

    // As the server spells them, so that every check sees the real name.
    let mut chosen: Vec<(String, String)> = Vec::new();
    for (schema, name) in parsed_tables {
        let schema_label = schema.as_deref().unwrap_or("dbo");
        let fits = |row: &&BulkColumnRow| {
            row.schema.eq_ignore_ascii_case(schema_label) && row.object.eq_ignore_ascii_case(name)
        };
        let rows: Vec<_> = columns.iter().filter(fits).collect();
        let Some(found) = found_table(&rows, schema_label, name)? else {
            return Err(CliError::not_found(format!(
                "table not found: {}",
                display_table(schema, name)
            )));
        };
        if !chosen.contains(&found) {
            chosen.push(found);
        }
    }
    let tables = chosen_tables(&chosen, &columns, &primary_keys, &foreign_keys);

    Ok(TransferPlan {
        source: source_profile.database_type,
        target: target_profile.database_type,
        target_schema,
        mode,
        casing,
        tables,
    })
}

fn chosen_tables(
    chosen: &[(String, String)],
    columns: &[BulkColumnRow],
    primary_keys: &[PrimaryKeyRow],
    foreign_keys: &[ForeignKeyRow],
) -> Vec<TransferTable> {
    let names: Vec<(&str, &str)> = chosen
        .iter()
        .map(|(schema, name)| (schema.as_str(), name.as_str()))
        .collect();
    let table = |&(schema, name): &(&str, &str)| {
        let pk_ordinals: HashMap<&str, i64> = primary_keys
            .iter()
            .filter(|row| row.schema == schema && row.table == name)
            .map(|row| (row.column.as_str(), row.key_ordinal))
            .collect();
        let columns = columns
            .iter()
            .filter(|row| row.schema == schema && row.object == name)
            .map(|row| TransferColumn {
                name: row.column.clone(),
                source_type: row.type_name.clone().unwrap_or_else(|| "varchar".into()),
                nullable: row.nullable.unwrap_or(true),
                is_identity: row.is_identity,
                pk_ordinal: pk_ordinals.get(row.column.as_str()).copied(),
            })
            .collect();
        TransferTable {
            schema: Some(schema.to_string()),
            name: name.to_string(),
            columns,
            depends_on: chosen_parents((schema, name), &names, foreign_keys),
        }
    };
    names.iter().map(table).collect()
}

/// Schema and name as the server spells them. A name that fits several tables
/// has to be typed exactly.
fn found_table(
    rows: &[&BulkColumnRow],
    schema: &str,
    name: &str,
) -> Result<Option<(String, String)>, CliError> {
    let found: std::collections::BTreeSet<(&str, &str)> = rows
        .iter()
        .map(|row| (row.schema.as_str(), row.object.as_str()))
        .collect();
    let exact = found.get(&(schema, name)).copied();
    if exact.is_none() && found.len() > 1 {
        let names: Vec<String> = found.iter().map(|(s, n)| format!("{s}.{n}")).collect();
        return Err(CliError::usage(format!(
            "{schema}.{name} fits several tables; type one of them exactly: {}",
            names.join(", ")
        )));
    }
    let found = exact.or_else(|| found.first().copied());
    Ok(found.map(|(schema, name)| (schema.to_string(), name.to_string())))
}

fn parse_tables(names: &[String]) -> Result<Vec<(Option<String>, String)>, CliError> {
    names.iter().map(|name| parse_table(name)).collect()
}

pub fn parse_table(name: &str) -> Result<(Option<String>, String), CliError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("table name must not be empty"));
    }
    if let Some((schema, table)) = trimmed.rsplit_once('.') {
        if schema.is_empty() || table.is_empty() {
            return Err(CliError::usage(
                "table must be schema.name or name (default schema dbo)",
            ));
        }
        return Ok((Some(schema.to_string()), table.to_string()));
    }
    Ok((Some("dbo".to_string()), trimmed.to_string()))
}

fn parse_mode(mode: &str) -> Result<TransferMode, CliError> {
    match mode {
        "create" => Ok(TransferMode::CreateTable),
        "append" => Ok(TransferMode::Append),
        "truncate" => Ok(TransferMode::TruncateThenInsert),
        "upsert" => Ok(TransferMode::UpsertOnPrimaryKey),
        other => Err(CliError::usage(format!(
            "invalid mode '{other}'; expected create, append, truncate, or upsert"
        ))),
    }
}

fn parse_casing(casing: &str) -> Result<NameCasing, CliError> {
    match casing {
        "as-is" => Ok(NameCasing::AsIs),
        "lower" => Ok(NameCasing::Lower),
        "upper" => Ok(NameCasing::Upper),
        other => Err(CliError::usage(format!(
            "invalid casing '{other}'; expected as-is, lower, or upper"
        ))),
    }
}

fn display_table(schema: &Option<String>, name: &str) -> String {
    match schema {
        Some(schema) if !schema.is_empty() => format!("{schema}.{name}"),
        _ => name.to_string(),
    }
}

fn format_progress(event: &TransferProgress) -> String {
    match event {
        TransferProgress::TableStarted {
            table,
            index,
            total,
        } => format!("transfer: table {table} started ({index}/{total})"),
        TransferProgress::Rows { table, copied } => {
            format!("transfer: {table} copied {copied} rows")
        }
        TransferProgress::TableFinished { table, copied } => {
            format!("transfer: table {table} finished ({copied} rows)")
        }
        TransferProgress::Warning(message) => format!("transfer: warning: {message}"),
        TransferProgress::Finished(outcome) => {
            format!(
                "transfer: finished ({} tables, cancelled={})",
                outcome.tables.len(),
                outcome.cancelled
            )
        }
    }
}

fn outcome_to_json(outcome: &TransferOutcome) -> Value {
    json!({
        "tables": outcome
            .tables
            .iter()
            .map(|(table, rows)| json!({ "table": table, "rows": rows }))
            .collect::<Vec<_>>(),
        "warnings": outcome.warnings.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "error": outcome.error.as_ref().map(ToString::to_string),
        "cancelled": outcome.cancelled,
    })
}

fn print_json<T: serde::Serialize>(value: &T) {
    let pretty = std::io::stdout().is_terminal();
    let text = if pretty {
        serde_json::to_string_pretty(value).expect("serialize json")
    } else {
        serde_json::to_string(value).expect("serialize json")
    };
    let _ = writeln!(std::io::stdout(), "{text}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{ConnectionEnvironment, ConnectionProfile, SecretProvider, SecretRef};
    use sqlly_services::audit_trail::rules::Scope;

    #[test]
    fn a_table_gets_the_name_the_server_uses() {
        let row = |schema: &str, object: &str| sqlly_services::metadata::BulkColumnRow {
            schema: schema.into(),
            object: object.into(),
            column: "id".into(),
            type_name: None,
            nullable: None,
            is_identity: false,
        };
        let (upper, lower) = (row("shop", "Orders"), row("shop", "orders"));
        let name = |(schema, name): (&str, &str)| Some((schema.to_string(), name.to_string()));
        let found = |rows: &[&_], typed: &str| found_table(rows, "SHOP", typed).unwrap();
        assert_eq!(found(&[&upper], "ORDERS"), name(("shop", "Orders")));
        assert_eq!(found(&[], "orders"), None);
        let both = [&upper, &lower];
        let exact = found_table(&both, "shop", "orders").unwrap();
        assert_eq!(exact, name(("shop", "orders")));
        assert!(found_table(&both, "shop", "ORDERS").is_err());
    }

    #[test]
    fn columns_and_keys_belong_to_the_exact_table() {
        let column = |object: &str, column: &str| BulkColumnRow {
            schema: "shop".into(),
            object: object.into(),
            column: column.into(),
            type_name: Some("int".into()),
            nullable: Some(false),
            is_identity: false,
        };
        let key = |table: &str, column: &str| PrimaryKeyRow {
            schema: "shop".into(),
            table: table.into(),
            column: column.into(),
            key_ordinal: 1,
        };
        let columns = [
            column("Orders", "id"),
            column("Orders", "code"),
            column("orders", "id"),
            column("orders", "code"),
        ];
        let keys = [key("Orders", "code"), key("orders", "id")];
        let chosen = ["Orders", "orders"].map(|name| ("shop".to_string(), name.to_string()));
        let tables = chosen_tables(&chosen, &columns, &keys, &[]);
        let found: Vec<_> = tables
            .iter()
            .map(|table| {
                let key = table.columns.iter().find(|c| c.pk_ordinal.is_some());
                (
                    table.name.as_str(),
                    table.columns.len(),
                    key.unwrap().name.as_str(),
                )
            })
            .collect();
        assert_eq!(found, [("Orders", 2, "code"), ("orders", 2, "id")]);
    }

    #[test]
    fn parse_table_uses_last_dot() {
        assert_eq!(
            parse_table("sales.dbo.Orders").unwrap(),
            (Some("sales.dbo".into()), "Orders".into())
        );
    }

    #[test]
    fn parse_table_defaults_schema() {
        assert_eq!(
            parse_table("Orders").unwrap(),
            (Some("dbo".into()), "Orders".into())
        );
    }

    #[test]
    fn parse_mode_and_casing() {
        assert_eq!(
            parse_mode("upsert").unwrap(),
            TransferMode::UpsertOnPrimaryKey
        );
        assert_eq!(parse_casing("lower").unwrap(), NameCasing::Lower);
    }

    #[test]
    fn production_target_refused() {
        let mut profile = ConnectionProfile::sql_login(
            "prod",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.environment = ConnectionEnvironment::Production;
        let store = crate::agent::connections::StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            groups_checked: false,
            profiles: vec![profile.clone()],
            environments: vec![],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        assert!(is_production(&store, &profile));
        assert!(counts_as_production(&store, &profile));
        profile.environment = ConnectionEnvironment::default();
        assert!(!counts_as_production(&store, &profile));
    }

    #[test]
    fn a_source_needs_its_record_where_the_rules_ask_for_one() {
        let source = ConnectionProfile::sql_login(
            "source",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        let tables = ["dbo.Orders".to_string()];
        let admit = |rules: &Rules, production, written: Result<(), AuditError>| {
            let mut action = None;
            let admitted = admit_source(rules, production, &source, &tables, |entry| {
                action = Some(entry.action);
                written
            });
            (admitted.is_ok(), action.unwrap())
        };
        let lost = || Err(AuditError::Busy);
        let usual = Rules::default();
        assert_eq!(admit(&usual, true, Ok(())), (true, AuditAction::Export));
        assert_eq!(admit(&usual, true, lost()), (false, AuditAction::Export));
        // A test database is not held up by a log that cannot be written.
        assert_eq!(admit(&usual, false, lost()), (true, AuditAction::Export));
        let everywhere = Rules {
            record_statements: Scope::Everywhere,
            ..Rules::default()
        };
        assert_eq!(
            admit(&everywhere, false, lost()),
            (false, AuditAction::Export)
        );
        // Whole tables do not leave production once that rule is on.
        let mut strict = Rules::strict();
        assert_eq!(admit(&strict, true, Ok(())), (false, AuditAction::Refusal));
        strict.block_table_export = false;
        assert_eq!(admit(&strict, true, Ok(())), (true, AuditAction::Export));
    }
}
