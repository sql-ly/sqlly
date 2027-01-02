//! What a job really does: reads through the shared tool read, everything
//! else through this program's own commands.

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use serde_json::Value;
use sqlly_core::ConnectionProfile;
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry};
use sqlly_services::delivery::{self, Channel, DeliveryError, Message};
use sqlly_services::jobs::run::{Host, Order, Trouble, Work, actor};
use sqlly_services::jobs::{Task, consent, export, params, report};
use sqlly_services::masking::{
    MaskingRules, columns_for_ai_of, mask_error_values, mask_error_values_on,
};
use sqlly_services::tool_read::{ReadError, read_table};
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{
    StoreFile, apply_database_override, inherited_safety, load_store, refuse_unknown_group,
    resolve_connection, store_path,
};
use crate::agent::query::apply_policy_gate;
use crate::agent::{CliError, ExitCode};

/// Rows a condition or message can look at.
const QUERY_ROWS: usize = 100_000;

pub struct CliHost;

fn trouble(error: CliError) -> Trouble {
    if error.exit == ExitCode::PolicyRefused {
        Trouble::Refused(error.body.message)
    } else {
        Trouble::Failed(error.body.message)
    }
}

/// The app's masking rules. A file that cannot be read stops the job: its
/// rules may hide what is about to be sent.
pub(crate) fn masking_rules() -> Result<MaskingRules, String> {
    let folder = match std::env::var_os("SQLLY_MCP_SETTINGS_DIR") {
        Some(folder) => std::path::PathBuf::from(folder),
        None => dirs::data_dir()
            .ok_or("this account has no data folder")?
            .join("SQLLY"),
    };
    let path = folder.join("masking-rules.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("the masking rules in {} are damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(MaskingRules::default()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// The first production connection a changing job touches: its own, or one
/// its command names.
pub fn production_named(
    store: &StoreFile,
    connection: Option<&str>,
    task: &Task,
) -> Option<String> {
    let words: &[String] = match task {
        Task::Command { args } => args,
        _ => &[],
    };
    let named = words.iter().flat_map(|word| {
        let value = word.split_once('=').map(|(_, value)| value);
        std::iter::once(word.as_str()).chain(value)
    });
    connection.into_iter().chain(named).find_map(|name| {
        // Every profile the name could mean, so an ambiguous one counts.
        store
            .profiles
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case(name) || p.id.0.to_string() == name)
            .find(|p| inherited_safety(store, p).0)
            .map(|p| p.name.clone())
    })
}

/// `task` as it will start, with its parameters filled in. A parameter is
/// a value: the permission was given, and the job was judged, for the options
/// and files that were written there.
fn filled(task: &Task, params: &params::Resolved, folder: &Path) -> Result<Task, Trouble> {
    let Task::Command { args } = task else {
        return Ok(task.clone());
    };
    let option = |word: &str| {
        (word.starts_with('-') && word.parse::<f64>().is_err())
            .then(|| word.split('=').next().unwrap_or(word).to_string())
    };
    let mut words = Vec::new();
    for (at, word) in args.iter().enumerate() {
        let full = params.fill(word).map_err(Trouble::Failed)?;
        if full != *word {
            if at == 0 || option(&full) != option(word) {
                return Err(Trouble::Refused(format!(
                    "a parameter cannot choose the command or one of its options ('{word}')"
                )));
            }
            let value = full.split_once('=').map_or(full.as_str(), |(_, v)| v);
            if task.changes() && !value.is_empty() && folder.join(value).is_file() {
                return Err(Trouble::Refused(format!(
                    "a parameter names a file ('{word}'), and what is in it was not part of what was allowed"
                )));
            }
        }
        words.push(full);
    }
    Ok(Task::Command { args: words })
}

fn text_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

/// The command line of a job that is not a read.
fn command_line(order: &Order<'_>, task: &Task) -> Result<Vec<String>, String> {
    let connection = order.job.connection.clone().unwrap_or_default();
    let database = order.job.database.clone();
    let mut args = text_args(&["--json"]);
    match task {
        Task::Dump { options, .. } => {
            args.push("dump-database".into());
            args.extend(options.iter().cloned());
            let output = order.output.as_ref().ok_or("the dump has no output")?;
            args.extend([
                "--".into(),
                connection,
                database.ok_or("a dump needs a database")?,
                output.display().to_string(),
            ]);
        }
        Task::SqlFile { file, options } => {
            args.push("run-file".into());
            args.push(format!("--file={}", order.folder.join(file).display()));
            args.extend(database.map(|name| format!("--database={name}")));
            args.extend(options.iter().cloned());
            args.extend(
                order
                    .job
                    .params
                    .keys()
                    .map(|name| format!("--var-from-env={name}={}", params::env_name(name))),
            );
            args.extend(["--".into(), connection]);
        }
        Task::Command { args: words } => args.extend(words.iter().cloned()),
        Task::Query { .. } | Task::Export { .. } => {
            return Err("a read does not start a command".into());
        }
    }
    Ok(args)
}

async fn run_command(
    order: &Order<'_>,
    task: &Task,
    cancel: &CancellationToken,
) -> Result<Work, Trouble> {
    let rules = masking_rules().map_err(Trouble::Failed)?;
    let args = command_line(order, task).map_err(Trouble::Failed)?;
    let program =
        std::env::current_exe().map_err(|e| Trouble::Failed(format!("cannot start: {e}")))?;
    let child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(order.folder)
        .envs(order.params.environment())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Trouble::Failed(format!("cannot start: {e}")))?;
    let output = tokio::select! {
        output = child.wait_with_output() => {
            output.map_err(|e| Trouble::Failed(e.to_string()))?
        }
        // Dropping the child ends it.
        () = cancel.cancelled() => return Err(Trouble::Cancelled),
    };
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    let code = output.status.code();
    if output.status.success() {
        return Ok(Work {
            rows: answer["data"]["rows_written"].as_u64(),
            output: order.output.clone(),
            ..Work::default()
        });
    }
    // The message may quote stored values: with `*` every one of them goes.
    let why = answer["error"]["message"].as_str().map_or_else(
        || "it gave no reason".to_string(),
        |message| mask_error_values(&rules, &Default::default(), "SELECT * FROM t", message),
    );
    let ended = code.map_or_else(|| "a signal".into(), |code| format!("exit code {code}"));
    let message = format!("the command ended with {ended}: {why}");
    Err(command_trouble(code, message))
}

fn command_trouble(code: Option<i32>, message: String) -> Trouble {
    if code == Some(ExitCode::PolicyRefused as i32) {
        Trouble::Refused(message)
    } else if code == Some(ExitCode::NotProven as i32) {
        Trouble::Unknown(message)
    } else {
        Trouble::Failed(message)
    }
}

fn sql_text(sql: Option<&String>, file: Option<&Path>, folder: &Path) -> Result<String, String> {
    match (sql, file) {
        (Some(sql), _) => Ok(sql.clone()),
        (None, Some(file)) => {
            let path = folder.join(file);
            std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))
        }
        (None, None) => Err("the task needs either sql or file".into()),
    }
}

async fn read(
    order: &Order<'_>,
    mut profile: ConnectionProfile,
    store: &StoreFile,
    cancel: &CancellationToken,
) -> Result<Work, Trouble> {
    let (sql, file, format) = match &order.job.task {
        Task::Query { sql, file } => (sql, file, None),
        Task::Export {
            sql, file, format, ..
        } => (sql, file, Some(*format)),
        _ => return Err(Trouble::Failed("this task reads nothing".into())),
    };
    let rules = masking_rules().map_err(Trouble::Failed)?;
    if let Some(path) = &order.output {
        export::check_free(path).map_err(Trouble::Failed)?;
    }
    let sql = sql_text(sql.as_ref(), file.as_deref(), order.folder).map_err(Trouble::Failed)?;
    let sql = if order.job.params.is_empty() {
        sql
    } else {
        order
            .params
            .bind(profile.database_type, &sql)
            .map_err(Trouble::Failed)?
    };
    apply_policy_gate(store, &mut profile, &sql, false).map_err(trouble)?;
    sqlly_services::cloud_auth::warehouse::refuse_to_wake(&profile)
        .await
        .map_err(|e| trouble(CliError::from(e)))?;
    let cap = if format.is_some() {
        export::MAX_ROWS
    } else {
        QUERY_ROWS
    };
    let services = sqlly_services::Services::new();
    let table = read_table(services.queries.clone(), &profile, &sql, cap, cancel)
        .await
        .map_err(|error| match error {
            ReadError::Cancelled => Trouble::Cancelled,
            ReadError::NotARead(_) => Trouble::Refused(error.to_string()),
            ReadError::EndedEarly => Trouble::Failed(error.to_string()),
            ReadError::Failed(message) => {
                let (engine, own) = (profile.database_type, &profile.masking);
                Trouble::Failed(mask_error_values_on(engine, &rules, own, &sql, &message))
            }
        })?;
    let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let engine = Some(profile.database_type);
    let hidden = columns_for_ai_of(engine, &rules, &profile.masking, &sql, &names).hide(true);
    let rows = Some(table.rows.len() as u64);
    if let (Some(format), Some(path)) = (format, &order.output) {
        if table.truncated {
            return Err(Trouble::Failed(format!(
                "the result has more than {} rows; nothing was written",
                export::MAX_ROWS
            )));
        }
        let mut masked = table.clone();
        report::mask(&mut masked, &hidden);
        export::write(format, masked, path, cancel)
            .await
            .map_err(Trouble::Failed)?;
        record(AuditEntry {
            at: chrono::Utc::now(),
            action: AuditAction::Export,
            actor: actor(),
            connection_id: Some(profile.id.0),
            connection_name: Some(profile.name.clone()),
            database: profile.database.clone(),
            sql_sha256: Some(consent::sql_hash(&sql)),
            sql_redacted: None,
            rows,
            subject: Some(format!("job {} to {}", order.name, path.display())),
            reason: None,
        });
    }
    Ok(Work {
        table: Some(table),
        hidden,
        rows,
        output: order.output.clone(),
    })
}

/// A job that did its work is not undone by a trail that cannot be written,
/// but it does not stay silent about it either.
pub fn record(entry: AuditEntry) {
    if let Err(e) = audit_trail::record(entry) {
        eprintln!("warning: the audit trail was not written: {e}");
    }
}

#[async_trait]
impl Host for CliHost {
    async fn work(&self, order: &Order<'_>, cancel: &CancellationToken) -> Result<Work, Trouble> {
        let store = load_store(&store_path()).map_err(trouble)?;
        let task = &filled(&order.job.task, order.params, order.folder)?;
        let connection = order.job.connection.as_deref();
        let profile = connection
            .map(|name| resolve_connection(&store, name))
            .transpose()
            .map_err(trouble)?;
        if task.changes()
            && let Some(profile) = &profile
        {
            refuse_unknown_group(&store, profile).map_err(trouble)?;
        }
        if task.changes()
            && let Some(name) = production_named(&store, connection, task)
        {
            return Err(Trouble::Refused(format!(
                "a job that changes data does not run on a production connection ({name})"
            )));
        }
        match (task, profile) {
            (Task::Query { .. } | Task::Export { .. }, Some(profile)) => {
                let profile = apply_database_override(profile, order.job.database.clone())
                    .map_err(trouble)?;
                read(order, profile, &store, cancel).await
            }
            (Task::Query { .. } | Task::Export { .. }, None) => {
                Err(Trouble::Failed("the job needs a connection".into()))
            }
            (Task::Dump { .. }, _) => {
                if let Some(path) = &order.output {
                    export::check_free(path).map_err(Trouble::Failed)?;
                }
                run_command(order, task, cancel).await
            }
            (Task::SqlFile { .. } | Task::Command { .. }, _) => {
                run_command(order, task, cancel).await
            }
        }
    }

    async fn deliver(&self, channel: &Channel, message: &Message) -> Result<(), DeliveryError> {
        delivery::deliver(channel, message).await
    }

    fn audit(&self, entry: AuditEntry) {
        record(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{ConnectionEnvironment, SecretProvider, SecretRef};

    fn store() -> StoreFile {
        let profile = |name: &str, environment| {
            let secret = SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            };
            let mut profile = ConnectionProfile::sql_login(name, "localhost", "sa", secret);
            profile.environment = environment;
            profile
        };
        StoreFile {
            version: 1,
            profiles: vec![
                profile("Live", ConnectionEnvironment::Production),
                profile("Dev", ConnectionEnvironment::Dev),
            ],
            environments: Vec::new(),
            clients: Vec::new(),
            projects: Vec::new(),
            tunnel_profiles: Vec::new(),
            groups_checked: false,
        }
    }

    fn command(args: &[&str]) -> Task {
        Task::Command {
            args: text_args(args),
        }
    }

    #[test]
    fn a_parameter_cannot_turn_a_read_into_a_change_or_hide_production() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.sql"), "drop table x").unwrap();
        let fill = |args: &[&str], value: &str| {
            let value = params::Parameter::Plain(serde_json::json!(value));
            let given = std::collections::BTreeMap::from([("x".to_string(), value)]);
            let now = chrono::NaiveDateTime::default();
            let params = params::resolve(&given, &[], dir.path(), now).unwrap();
            filled(&command(args), &params, dir.path())
        };
        let refused = |args: &[&str], value: &str| {
            assert!(
                matches!(fill(args, value), Err(Trouble::Refused(_))),
                "{args:?}"
            );
        };
        refused(
            &["query", "Live", "--sql", "drop table x", "{x}"],
            "--allow-writes",
        );
        refused(&["query", "Live", "--{x}"], "allow-writes");
        refused(&["{x}", "run", "other"], "jobs");
        refused(&["run-file", "Dev", "--file={x}"], "b.sql");
        assert!(fill(&["query", "Dev", "--limit", "{x}"], "-5").is_ok());
        let sync = fill(&["sync", "Dev", "{x}"], "Live").unwrap();
        assert!(production_named(&store(), Some("Dev"), &sync).is_some());
    }

    #[test]
    fn a_command_that_could_not_tell_did_not_fail() {
        let ended = |code: ExitCode| command_trouble(Some(code as i32), "why".into());
        assert!(matches!(ended(ExitCode::NotProven), Trouble::Unknown(_)));
        assert!(matches!(
            ended(ExitCode::PolicyRefused),
            Trouble::Refused(_)
        ));
        assert!(matches!(
            ended(ExitCode::AssertionFailed),
            Trouble::Failed(_)
        ));
        assert!(matches!(
            command_trouble(None, "why".into()),
            Trouble::Failed(_)
        ));
    }

    #[test]
    fn a_production_connection_is_found_however_it_is_named() {
        let store = store();
        let id = store.profiles[0].id.0.to_string();
        for args in [
            &["sync", "Dev", "live"][..],
            &["sync", "--to=Live"],
            &["sync", id.as_str()],
        ] {
            assert!(
                production_named(&store, Some("Dev"), &command(args)).is_some(),
                "{args:?}"
            );
        }
        assert!(production_named(&store, Some("LIVE"), &command(&["x"])).is_some());
        assert!(production_named(&store, Some("Dev"), &command(&["sync", "Dev"])).is_none());
    }

    /// Real DuckDB answers. The statements put the marker together themselves,
    /// so it does not count as text of the job.
    #[tokio::test]
    async fn a_job_marks_masked_columns_and_quotes_no_value_of_one() {
        use sqlly_lang::sqlmodel::DatabaseType;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlly-jobs.toml");
        let text = r#"
version = 1

[jobs.rows]
connection = "Dev"
task = { kind = "query", sql = """SELECT password, city FROM (SELECT 'hunt' || 'er2' AS password, 'Oslo' AS city) s""" }

[jobs.error]
connection = "Dev"
task = { kind = "query", sql = """SELECT CAST(password AS INTEGER) AS n FROM (SELECT 'hunt' || 'er2' AS password) s""" }
"#;
        std::fs::write(&path, text).unwrap();
        let file = sqlly_services::jobs::file::JobsFile::load(&path).unwrap();
        let mut store = store();
        let profile = &mut store.profiles[1];
        profile.database_type = DatabaseType::DuckDb;
        profile.server = dir.path().join("shop.duckdb").to_string_lossy().into();
        let profile = profile.clone();
        let params = params::Resolved::default();
        let cancel = CancellationToken::new();
        let run = async |name: &str| {
            let order = Order {
                name,
                job: &file.jobs[name],
                params: &params,
                folder: dir.path(),
                output: None,
            };
            read(&order, profile.clone(), &store, &cancel).await
        };

        let work = run("rows").await.unwrap();
        assert_eq!(work.hidden, [true, false]);
        let Err(Trouble::Failed(said)) = run("error").await else {
            panic!("the text is no number");
        };
        assert!(said.contains("convert"), "not from the server: {said}");
        assert!(!said.contains("hunter2"), "{said}");
    }
}
