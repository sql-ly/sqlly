use crate::agent::connections::{
    apply_database_override, is_production, load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode};
use serde_json::{Value, json};
use sqlly_lang::sqlcmd::{self, SqlcmdOptions};
use sqlly_lang::sqlmodel::{ConnectionKind, Dialect};
use sqlly_services::mysql_definer::DefinerMode;
use sqlly_services::{
    ChunkReader, OnError, ScriptCancel, ScriptOutcome, ScriptProgress, ScriptRunOptions,
    SqlcmdFiles, TransactionMode, run_script,
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct RunFileArgs {
    pub connection: String,
    pub database: Option<String>,
    pub file: PathBuf,
    pub on_error: String,
    pub transaction: String,
    pub coalesce_inserts: bool,
    pub definer: String,
    /// Expand SQLCMD commands (`:setvar`, `$(Name)`, `:r`, `GO n`, `:on error`) first.
    pub sqlcmd: bool,
    /// `NAME=VALUE` values for `$(NAME)`.
    pub variables: Vec<String>,
    /// `NAME=ENV_VAR`: values read from the environment, for secrets.
    pub variables_from_env: Vec<String>,
}

pub async fn run(args: RunFileArgs, json: bool) -> ExitCode {
    match run_inner(args).await {
        Ok(outcome) => finish_outcome(json, outcome),
        Err(err) => crate::agent::emit(json, None, Err(err)),
    }
}

fn finish_outcome(json: bool, outcome: ScriptOutcome) -> ExitCode {
    let data = outcome_to_json(&outcome);
    if outcome.cancelled || outcome.stopped_on_error {
        if json {
            print_json(&json!({
                "ok": false,
                "data": data,
                "error": {
                    "code": if outcome.cancelled { "cancelled" } else { "stopped_on_error" },
                    "message": if outcome.cancelled {
                        "script run cancelled"
                    } else {
                        "script run stopped on error"
                    },
                },
            }));
        } else {
            print_json(&data);
        }
        return ExitCode::Error;
    }
    if outcome.units_failed > 0 {
        if json {
            print_json(&json!({
                "ok": false,
                "data": data,
                "error": {
                    "code": "unit_failures",
                    "message": format!("{} statement(s) failed", outcome.units_failed),
                },
            }));
        } else {
            print_json(&data);
        }
        return ExitCode::Error;
    }
    crate::agent::emit(json, None, Ok(data))
}

async fn run_inner(args: RunFileArgs) -> Result<ScriptOutcome, CliError> {
    let store = load_store(&store_path())?;
    let mut profile = resolve_connection(&store, &args.connection)?;
    profile = apply_database_override(profile, args.database.clone())?;

    super::connections::refuse_unknown_group(&store, &profile)?;
    if is_production(&store, &profile) {
        return Err(CliError::policy(
            "running SQL scripts is refused on production connections from the CLI",
            Some(
                "use the app's production unlock, or run against a non-production connection"
                    .into(),
            ),
        ));
    }

    // Statements that only read still run; the driver refuses the others.
    if super::connections::inherits_select_only(&store, &profile) {
        eprintln!(
            "note: {}",
            super::connections::select_only_reason(&store, &profile)
        );
    }
    super::connections::carry_select_only(&store, &mut profile);
    if !profile.auto_wrap_rollback
        && profile.database_type.connection_kind() == ConnectionKind::ClickHouseHttp
        && super::connections::inherited_rollback(&store, &profile)
    {
        return Err(CliError::policy(
            "this connection inherits \"always roll back\", but ClickHouse has no transactions to roll back",
            Some("change the rule in the app, or use another connection".into()),
        ));
    }
    super::connections::carry_rollback(&store, &mut profile);

    let on_error = parse_on_error(&args.on_error)?;
    let transaction = parse_transaction(&args.transaction)?;
    validate_transaction_for_engine(transaction, profile.database_type)?;
    let dialect = profile.database_type.family();
    let definer = parse_definer(&args.definer, dialect)?;
    let session_key = format!("run-file:{}", uuid::Uuid::new_v4());

    if !args.sqlcmd && (!args.variables.is_empty() || !args.variables_from_env.is_empty()) {
        return Err(CliError::usage("--var and --var-from-env need --sqlcmd"));
    }
    let sqlcmd = if args.sqlcmd {
        if dialect != Dialect::SqlServer {
            return Err(CliError::usage(
                "--sqlcmd is for SQL Server and Azure SQL connections",
            ));
        }
        Some(expand_sqlcmd(&args, &profile)?)
    } else {
        None
    };
    let (reader, total_bytes): (ChunkReader<Box<dyn std::io::Read + Send>>, u64) = match &sqlcmd {
        Some(expanded) => (
            ChunkReader::new(Box::new(std::io::Cursor::new(
                expanded.text.clone().into_bytes(),
            ))),
            expanded.text.len() as u64,
        ),
        None => {
            let open = |path: &std::path::Path| -> std::io::Result<(std::fs::File, u64)> {
                let file = std::fs::File::open(path)?;
                let total = file.metadata()?.len();
                Ok((file, total))
            };
            let (file, total) = open(&args.file).map_err(|err| {
                CliError::io(format!("could not open {}: {err}", args.file.display()))
            })?;
            (
                ChunkReader::new(Box::new(file) as Box<dyn std::io::Read + Send>),
                total,
            )
        }
    };
    // `:on error exit` batches stop the run whatever --on-error says.
    let stops = sqlcmd
        .map(|expanded| Arc::new(expanded.stops))
        .unwrap_or_default();

    sqlly_services::cloud_auth::warehouse::refuse_to_wake(&profile)
        .await
        .map_err(CliError::from)?;

    let services = sqlly_services::Services::new();
    let (progress_tx, mut progress_rx) = mpsc::channel::<ScriptProgress>(32);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_for_signal = cancel_flag.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_for_signal.store(true, Ordering::Relaxed);
        }
    });
    let cancel = ScriptCancel::new();
    let cancel_for_poll = cancel.clone();
    let cancel_flag_poll = cancel_flag.clone();
    tokio::spawn(async move {
        loop {
            if cancel_flag_poll.load(Ordering::Relaxed) {
                cancel_for_poll.cancel();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });

    let progress_task = tokio::spawn(async move {
        let mut last = Instant::now() - Duration::from_secs(1);
        while let Some(progress) = progress_rx.recv().await {
            let now = Instant::now();
            if progress.terminal || now.duration_since(last) >= Duration::from_millis(250) {
                eprintln!("{}", format_progress(&progress));
                last = now;
            }
        }
    });

    let policy = on_error;
    let options = ScriptRunOptions {
        dialect,
        on_error: if stops.is_empty() {
            on_error
        } else {
            OnError::Ask
        },
        transaction,
        coalesce_inserts: args.coalesce_inserts && dialect != Dialect::SqlServer,
        session_key,
        coalesce_max_rows: 500,
        coalesce_max_bytes: 1024 * 1024,
        definer,
    };

    let outcome = run_script(
        services.queries.as_ref(),
        &profile,
        reader,
        total_bytes,
        &options,
        progress_tx,
        cancel,
        move |failure| {
            let decision = decide_sqlcmd(&stops, policy, failure.start_line);
            Box::pin(async move { decision })
        },
    )
    .await
    .map_err(CliError::from)?;

    progress_task.abort();
    Ok(outcome)
}

struct ExpandedScript {
    text: String,
    /// Per line of `text`: whether a failure there ends the run.
    stops: Vec<bool>,
}

/// Expands a SQLCMD-mode script on this computer; the server sees T-SQL only.
fn expand_sqlcmd(
    args: &RunFileArgs,
    profile: &sqlly_core::ConnectionProfile,
) -> Result<ExpandedScript, CliError> {
    let bytes = std::fs::read(&args.file)
        .map_err(|err| CliError::io(format!("could not open {}: {err}", args.file.display())))?;
    let text = sqlly_services::script_runner::sqlcmd_files::decode(&bytes).ok_or_else(|| {
        CliError::io(format!(
            "{} is not UTF-8 or UTF-16 text",
            args.file.display()
        ))
    })?;
    let mut options = SqlcmdOptions::default();
    options
        .variables
        .insert("SQLCMDSERVER".into(), profile.server.clone());
    if let Some(database) = profile.database.clone().filter(|d| !d.is_empty()) {
        options.variables.insert("SQLCMDDBNAME".into(), database);
    }
    for (name, value) in pairs(&args.variables, "--var")? {
        options.variables.insert(name, value);
    }
    for (name, variable) in pairs(&args.variables_from_env, "--var-from-env")? {
        let value = std::env::var(&variable).map_err(|_| {
            CliError::usage(format!(
                "--var-from-env {name}: the environment variable {variable} is not set"
            ))
        })?;
        options.variables.insert(name, value);
    }
    let main = args
        .file
        .canonicalize()
        .unwrap_or_else(|_| args.file.clone());
    let mut includes = SqlcmdFiles::new(Some(&main));
    let script = sqlcmd::expand(
        &text,
        Some(&main.display().to_string()),
        &options,
        &mut includes,
    )
    .map_err(|error| {
        let file = if error.file.is_empty() {
            args.file.display().to_string()
        } else {
            error.file.clone()
        };
        CliError::usage(format!(
            "{file}, line {}: {}",
            error.line + 1,
            crate::agent::dacpac::english(&error.message)
        ))
    })?;
    if script.batches.is_empty() {
        return Err(CliError::usage(
            "the script has only SQLCMD commands and no SQL to run",
        ));
    }
    let (text, _) = script.to_sql();
    Ok(ExpandedScript {
        stops: stop_lines(&text),
        text,
    })
}

/// Marks every line of a batch that starts with the stop-on-error mark.
fn stop_lines(text: &str) -> Vec<bool> {
    let mut stops = Vec::new();
    let mut stopping = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == sqlcmd::STOP_ON_ERROR_MARK {
            stopping = true;
        }
        if trimmed.eq_ignore_ascii_case("GO") {
            stopping = false;
        }
        stops.push(stopping);
    }
    stops
}

/// `start_line` is 1-based.
fn decide_sqlcmd(
    stops: &[bool],
    policy: OnError,
    start_line: u32,
) -> sqlly_services::ErrorDecision {
    let line = (start_line as usize).saturating_sub(1);
    let marked = stops.get(line).copied().unwrap_or(false)
        // The splitter may count the batch from the line after the mark.
        || line.checked_sub(1).and_then(|l| stops.get(l)).copied().unwrap_or(false);
    if marked || policy == OnError::Stop {
        sqlly_services::ErrorDecision::Stop
    } else {
        sqlly_services::ErrorDecision::Skip
    }
}

fn pairs(values: &[String], flag: &str) -> Result<Vec<(String, String)>, CliError> {
    values
        .iter()
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if !name.trim().is_empty() => {
                Ok((name.trim().to_string(), value.to_string()))
            }
            _ => Err(CliError::usage(format!(
                "{flag} {pair:?}: expected NAME=VALUE"
            ))),
        })
        .collect()
}

fn parse_on_error(value: &str) -> Result<OnError, CliError> {
    match value.to_ascii_lowercase().as_str() {
        "stop" => Ok(OnError::Stop),
        "continue" => Ok(OnError::Continue),
        other => Err(CliError::usage(format!(
            "invalid --on-error {other:?}: expected stop or continue"
        ))),
    }
}

/// `--definer`: keep the clauses (default), strip them, or remap them to
/// CURRENT_USER. Only MySQL-family scripts have DEFINER clauses, so anything
/// but `keep` is refused elsewhere rather than silently ignored.
fn parse_definer(value: &str, dialect: Dialect) -> Result<Option<DefinerMode>, CliError> {
    let mode = match value.to_ascii_lowercase().as_str() {
        "keep" => return Ok(None),
        "strip" => DefinerMode::Strip,
        "current-user" => DefinerMode::CurrentUser,
        other => {
            return Err(CliError::usage(format!(
                "invalid --definer {other:?}: expected keep, strip or current-user"
            )));
        }
    };
    if dialect != Dialect::MySql {
        return Err(CliError::usage(
            "--definer strip/current-user applies only to MySQL and MariaDB connections",
        ));
    }
    Ok(Some(mode))
}

fn parse_transaction(value: &str) -> Result<TransactionMode, CliError> {
    match value.to_ascii_lowercase().as_str() {
        "none" => Ok(TransactionMode::None),
        "single" => Ok(TransactionMode::Single),
        other => Err(CliError::usage(format!(
            "invalid --transaction {other:?}: expected none or single"
        ))),
    }
}

/// Stateless HTTP warehouses (Snowflake, BigQuery, Databricks) do not hold an
/// open multi-statement transaction across separate HTTP requests; refuse
/// `--transaction single` early before opening the file or waking compute.
fn validate_transaction_for_engine(
    transaction: TransactionMode,
    engine: sqlly_lang::sqlmodel::DatabaseType,
) -> Result<(), CliError> {
    if transaction != TransactionMode::None && engine.is_http_warehouse() {
        let name = engine.display_name();
        return Err(CliError::usage(format!(
            "--transaction single is not supported on {name} connections because {name} is a stateless HTTP warehouse; re-run with --transaction none (or omit --transaction)"
        )));
    }
    if transaction != TransactionMode::None && !sqlly_services::supports_single_transaction(engine)
    {
        let name = engine.display_name();
        return Err(CliError::usage(format!(
            "--transaction single is not supported on {name} connections because {name} cannot roll back what a script has already done; re-run with --transaction none (or omit --transaction)"
        )));
    }
    Ok(())
}

fn format_progress(progress: &ScriptProgress) -> String {
    let pct = if progress.total_bytes == 0 {
        0
    } else {
        (progress.bytes_read.saturating_mul(100) / progress.total_bytes.max(1)) as u32
    };
    format!(
        "run-file: {}/{} statements, {}% bytes, line {}, {} rows affected",
        progress.units_done + progress.units_failed + progress.units_skipped,
        progress.units_done + progress.units_failed + progress.units_skipped,
        pct,
        progress.current_line,
        progress.rows_affected
    )
}

fn outcome_to_json(outcome: &ScriptOutcome) -> Value {
    serde_json::to_value(outcome).unwrap_or_else(|_| json!({}))
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into())
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed statement fails the run, also when the script went on, and the
    /// output says why.
    #[test]
    fn a_run_with_a_failed_statement_is_no_success() {
        let mut outcome = ScriptOutcome {
            units_total: 4,
            units_done: 2,
            units_failed: 2,
            units_skipped: 2,
            rows_affected: 1,
            elapsed_ms: 1,
            failures: vec![sqlly_services::ScriptUnitFailure {
                ordinal: 4,
                start_line: 4,
                message: "Nothing was committed".into(),
                decision: sqlly_services::ErrorDecision::Skip,
            }],
            messages: Vec::new(),
            notices: Vec::new(),
            cancelled: false,
            stopped_on_error: false,
            database_changed_to: None,
            transaction: sqlly_services::ScriptTransaction::None,
        };
        let shown = outcome_to_json(&outcome).to_string();
        assert!(shown.contains("Nothing was committed"), "{shown}");
        for json in [false, true] {
            assert_eq!(finish_outcome(json, outcome.clone()), ExitCode::Error);
        }
        outcome.units_failed = 0;
        assert_eq!(finish_outcome(false, outcome), ExitCode::Ok);
    }

    #[test]
    fn parse_on_error_values() {
        assert_eq!(parse_on_error("stop").unwrap(), OnError::Stop);
        assert_eq!(parse_on_error("CONTINUE").unwrap(), OnError::Continue);
        assert!(parse_on_error("ask").is_err());
    }

    #[test]
    fn parse_definer_values() {
        assert_eq!(parse_definer("keep", Dialect::Postgres).unwrap(), None);
        assert_eq!(
            parse_definer("STRIP", Dialect::MySql).unwrap(),
            Some(DefinerMode::Strip)
        );
        assert_eq!(
            parse_definer("current-user", Dialect::MySql).unwrap(),
            Some(DefinerMode::CurrentUser)
        );
        assert!(parse_definer("strip", Dialect::Postgres).is_err());
        assert!(parse_definer("drop", Dialect::MySql).is_err());
    }

    #[test]
    fn sqlcmd_scripts_expand_with_variables_and_includes() {
        let folder = std::env::temp_dir().join(format!("sqlly-run-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("parts")).expect("mkdir");
        std::fs::write(folder.join("parts/t.sql"), "SELECT '$(Env)'\n").expect("write");
        let file = folder.join("main.sql");
        std::fs::write(
            &file,
            ":on error exit\n:r parts/t.sql\nGO\n:on error ignore\nSELECT 2\n",
        )
        .expect("write");
        let args = RunFileArgs {
            connection: "x".into(),
            database: None,
            file: file.clone(),
            on_error: "continue".into(),
            transaction: "none".into(),
            coalesce_inserts: false,
            definer: "keep".into(),
            sqlcmd: true,
            variables: vec!["Env=Test".into()],
            variables_from_env: vec![],
        };
        let profile = sqlly_core::ConnectionProfile::sql_login(
            "t",
            "localhost",
            "sa",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "unit-test-secret-marker".to_string(),
            },
        );
        let expanded = expand_sqlcmd(&args, &profile).expect("expands");
        assert!(expanded.text.contains("SELECT 'Test'"), "{}", expanded.text);
        let first = expanded
            .text
            .lines()
            .position(|l| l == "SELECT 'Test'")
            .expect("line");
        let second = expanded
            .text
            .lines()
            .position(|l| l == "SELECT 2")
            .expect("line");
        // 1-based lines: the first batch stops, the second follows --on-error.
        assert_eq!(
            decide_sqlcmd(&expanded.stops, OnError::Continue, first as u32 + 1),
            sqlly_services::ErrorDecision::Stop
        );
        assert_eq!(
            decide_sqlcmd(&expanded.stops, OnError::Continue, second as u32 + 1),
            sqlly_services::ErrorDecision::Skip
        );
        assert_eq!(
            decide_sqlcmd(&expanded.stops, OnError::Stop, second as u32 + 1),
            sqlly_services::ErrorDecision::Stop
        );

        let missing = RunFileArgs {
            variables: vec![],
            ..args.clone()
        };
        let error = expand_sqlcmd(&missing, &profile)
            .err()
            .expect("Env has no value");
        assert_eq!(error.exit, ExitCode::Usage);
        assert!(
            error.body.message.contains("line 1"),
            "{}",
            error.body.message
        );
        assert!(error.body.message.contains("Env"), "{}", error.body.message);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn parse_transaction_values() {
        assert_eq!(parse_transaction("none").unwrap(), TransactionMode::None);
        assert_eq!(
            parse_transaction("single").unwrap(),
            TransactionMode::Single
        );
        assert!(parse_transaction("auto").is_err());
    }

    #[test]
    fn transaction_single_refused_early_on_http_warehouses() {
        use sqlly_lang::sqlmodel::DatabaseType;
        for engine in [
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
        ] {
            let err = validate_transaction_for_engine(TransactionMode::Single, engine)
                .expect_err("HTTP warehouse must reject --transaction single");
            assert_eq!(err.exit, ExitCode::Usage);
            assert!(
                err.body.message.contains("stateless HTTP warehouse"),
                "{engine:?}: {}",
                err.body.message
            );
            assert!(
                err.body.message.contains("--transaction none"),
                "{engine:?}: {}",
                err.body.message
            );
            // `--transaction none` is always allowed.
            validate_transaction_for_engine(TransactionMode::None, engine)
                .expect("--transaction none should be accepted");
        }
        // Engines that commit every statement on its own.
        for engine in [
            DatabaseType::ClickHouse,
            DatabaseType::Redis,
            DatabaseType::Kusto,
            DatabaseType::Lance,
        ] {
            let err = validate_transaction_for_engine(TransactionMode::Single, engine)
                .expect_err("an engine without transactions must reject --transaction single");
            assert!(err.body.message.contains("cannot roll back"));
            validate_transaction_for_engine(TransactionMode::None, engine).expect("none");
        }
        // Traditional session-based engines allow `--transaction single`.
        for engine in [
            DatabaseType::Postgres,
            DatabaseType::SqlServer,
            DatabaseType::MySql,
            DatabaseType::Sqlite,
            DatabaseType::Redshift,
            DatabaseType::DuckDb,
            DatabaseType::Oracle,
            DatabaseType::LibSql,
        ] {
            validate_transaction_for_engine(TransactionMode::Single, engine)
                .expect("session engine should allow --transaction single");
        }
    }
}
