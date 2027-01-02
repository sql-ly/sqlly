//! `sqlly-cli drift`: save a schema baseline and compare a database with it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use sqlly_core::ConnectionProfile;
use sqlly_services::Services;
use sqlly_services::delivery::secret::check_name;
use sqlly_services::delivery::{Channel, DeliveryError, Message, deliver, desktop};
use sqlly_services::drift::baseline::{Baseline, secrets_warning};
use sqlly_services::drift::collect::{
    CollectError, Scope, collect, has_schemas, refuse_empty_schemas,
};
use sqlly_services::drift::compare::{Comparison, Outcome, compare};
use sqlly_services::drift::reconcile::{Basis, Direction, Script, script};
use sqlly_services::drift::report;
use sqlly_services::tool_read::ReadError;
use tokio_util::sync::CancellationToken;

use super::check::read_baseline;
use crate::agent::connections::{
    apply_database_override, load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode, emit, print_json};
use crate::fs_atomic::{write_bytes_atomic, write_stdout_ignoring_broken_pipe};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Text,
    Json,
    Markdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Way {
    /// Make the database look like the baseline again.
    Restore,
    /// A migration that brings other databases to what this one has.
    Adopt,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Save the schema of a database as a file to commit. Only reads.
    Baseline {
        /// Saved connection to read.
        connection: String,
        /// File to write.
        #[arg(long, short)]
        output: PathBuf,
        #[arg(long)]
        database: Option<String>,
        /// Schema to include; repeat for more. All user schemas when absent.
        #[arg(long)]
        schema: Vec<String>,
        /// Leave out objects with this name, such as public.tmp_*; repeat for more. Kept in the file.
        #[arg(long, value_name = "PATTERN")]
        ignore: Vec<String>,
        /// Replace an existing file. What --schema and --ignore do not name stays as it was there.
        #[arg(long)]
        force: bool,
    },
    /// Compare a database with a baseline. Only reads. Exit code: 0 the same, 4 drifted, 5 not everything could be compared, 1 failed.
    Check {
        /// Baseline file from `drift baseline`.
        baseline: PathBuf,
        /// Saved connection to compare.
        #[arg(long, short)]
        connection: String,
        #[arg(long)]
        database: Option<String>,
        /// Write a script that settles the difference, to review and run by hand.
        #[arg(long, value_name = "FILE")]
        script: Option<PathBuf>,
        /// Which side the script changes.
        #[arg(long, value_enum, default_value_t = Way::Restore)]
        direction: Way,
        /// Let the script drop objects and columns and narrow types. Without it these are comments.
        #[arg(long)]
        include_drops: bool,
        #[arg(long, value_enum, default_value_t = Format::Text)]
        format: Format,
        /// Tell someone about a new drift, once: desktop, slack:NAME, teams:NAME, webhook:NAME or email:NAME:ADDRESS, where NAME is a secret in the credential store. Repeat for more.
        #[arg(long, value_name = "TARGET")]
        notify: Vec<String>,
    },
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    match args.action {
        Action::Baseline {
            connection,
            output,
            database,
            schema,
            ignore,
            force,
        } => {
            let scope = Scope {
                schemas: schema,
                ignore,
            };
            match save(&connection, database, &scope, &output, force).await {
                Ok(saved) => {
                    let (text, data) = saved_answer(&output, &saved);
                    emit(json, Some(text), Ok(data))
                }
                Err(error) => emit(json, None, Err(error)),
            }
        }
        Action::Check {
            baseline,
            connection,
            database,
            script: script_file,
            direction,
            include_drops,
            format,
            notify,
        } => {
            let targets = match notify
                .iter()
                .map(|t| Target::parse(t))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(targets) => targets,
                Err(error) => return emit(json, None, Err(error)),
            };
            let (comparison, profile, basis) =
                match compare_live(&baseline, &connection, database).await {
                    Ok(found) => found,
                    Err(error) => return emit(json, None, Err(error)),
                };
            let mut notes = Vec::new();
            if let Some(file) = &script_file {
                let direction = match direction {
                    Way::Restore => Direction::Restore,
                    Way::Adopt => Direction::Adopt,
                };
                let made = script(&comparison, direction, include_drops, &basis);
                if let Err(e) = write_bytes_atomic(file, made.sql.as_bytes()) {
                    let error = CliError::io(format!("{}: {e:#}", file.display()));
                    return emit(json, None, Err(error));
                }
                notes.push(script_note(file, &made));
            }
            if !targets.is_empty() {
                let state = state_file(&baseline, &profile);
                notes.extend(notify_once(&targets, &comparison, &connection, &state).await);
            }
            let written = if json {
                print_json(&serde_json::json!({
                    "ok": comparison.outcome() == Outcome::InSync,
                    "data": report::json(&comparison),
                    "notes": notes,
                }));
                Ok(())
            } else {
                for note in &notes {
                    eprintln!("{note}");
                }
                let text = match format {
                    Format::Text => report::text(&comparison),
                    Format::Json => format!("{:#}\n", report::json(&comparison)),
                    Format::Markdown => report::markdown(&comparison),
                };
                write_stdout_ignoring_broken_pipe(text.as_bytes())
            };
            if let Err(error) = written {
                return emit(json, None, Err(CliError::io(error.to_string())));
            }
            match comparison.outcome() {
                Outcome::InSync => ExitCode::Ok,
                Outcome::Drifted => ExitCode::AssertionFailed,
                Outcome::NotProven => ExitCode::NotProven,
            }
        }
    }
}

/// What is said about a baseline that was saved, as text and as JSON.
fn saved_answer(output: &Path, saved: &Baseline) -> (String, serde_json::Value) {
    let mut text = format!(
        "Wrote {}: {} objects of {}",
        output.display(),
        saved.objects.len(),
        saved.engine.display_name()
    );
    if !saved.complete {
        text.push_str(&format!(
            "\nThis baseline may lack objects. {}",
            saved.incomplete_reason
        ));
    }
    for unseen in &saved.unseen {
        text.push_str(&format!("\n{} not read: {}", unseen.kind, unseen.reason));
    }
    let warning = secrets_warning().into_fallback();
    text.push_str(&format!("\n{warning}"));
    let data = serde_json::json!({
        "baseline": output.display().to_string(),
        "objects": saved.objects.len(),
        "complete": saved.complete && saved.unseen.is_empty(),
        "incomplete_reason": saved.incomplete_reason,
        "unseen": saved.unseen,
        "warning": warning,
    });
    (text, data)
}

fn script_note(file: &Path, made: &Script) -> String {
    format!(
        "Wrote {}: {} changes, {} left to you as comments. Migration Preflight: {} findings, {} not checked.",
        file.display(),
        made.settled,
        made.manual,
        made.preflight.open().count(),
        made.preflight.unchecked()
    )
}

fn open(connection: &str, database: Option<String>) -> Result<ConnectionProfile, CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, connection)?;
    apply_database_override(profile, database)
}

async fn read_schema(profile: &ConnectionProfile, scope: &Scope) -> Result<Baseline, CliError> {
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let watch = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let services = Services::new();
    let found = collect(Arc::clone(&services.queries), profile, scope, &cancel).await;
    watch.abort();
    found.map_err(collect_error)
}

fn collect_error(error: CollectError) -> CliError {
    match error {
        CollectError::Unsupported(_)
        | CollectError::NoDatabase
        | CollectError::EmptySchema(_)
        | CollectError::NoSchemas { .. } => CliError::usage(error.to_string()),
        CollectError::Read(ReadError::Cancelled) => CliError {
            exit: ExitCode::Cancelled,
            ..CliError::cancelled("stopped")
        },
        CollectError::Read(e) => CliError::sql(e.to_string()),
    }
}

/// What was not given stays as it is in the file that is replaced.
fn kept_scope(given: &Scope, output: &Path) -> Result<Scope, CliError> {
    let mut scope = given.clone();
    if output.exists() && (scope.schemas.is_empty() || scope.ignore.is_empty()) {
        let old = read_baseline(output)?;
        // An older file can have a filter that never chose anything.
        if scope.schemas.is_empty() && has_schemas(old.engine) {
            scope.schemas = old.schemas;
        }
        if scope.ignore.is_empty() {
            scope.ignore = old.ignore;
        }
    }
    Ok(scope)
}

async fn save(
    connection: &str,
    database: Option<String>,
    scope: &Scope,
    output: &Path,
    force: bool,
) -> Result<Baseline, CliError> {
    if output.exists() && !force {
        return Err(CliError::usage(format!(
            "{} already exists; pass --force to replace it",
            output.display()
        )));
    }
    let scope = kept_scope(scope, output)?;
    let profile = open(connection, database)?;
    let saved = read_schema(&profile, &scope).await?;
    refuse_empty_schemas(&saved).map_err(collect_error)?;
    write_bytes_atomic(output, saved.to_text().as_bytes())
        .map_err(|e| CliError::io(format!("{}: {e:#}", output.display())))?;
    Ok(saved)
}

async fn compare_live(
    file: &Path,
    connection: &str,
    database: Option<String>,
) -> Result<(Comparison, ConnectionProfile, Basis), CliError> {
    let baseline = read_baseline(file)?;
    let profile = open(connection, database)?;
    let scope = Scope {
        schemas: baseline.schemas.clone(),
        ignore: baseline.ignore.clone(),
    };
    let live = read_schema(&profile, &scope).await?;
    let basis = Basis::now(file, &profile);
    let comparison = compare(&baseline, &live).map_err(|e| CliError::usage(e.to_string()))?;
    Ok((comparison, profile, basis))
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Desktop,
    Channel(Channel),
}

impl Target {
    fn parse(text: &str) -> Result<Self, CliError> {
        // The text itself may hold an address someone pasted, so it is not
        // shown, not even as a name that cannot be used.
        let wrong = || {
            CliError::usage(
                "--notify takes desktop, slack:NAME, teams:NAME, webhook:NAME or email:NAME:ADDRESS, where NAME is a secret in the credential store",
            )
        };
        if text == "desktop" {
            return Ok(Self::Desktop);
        }
        let (kind, rest) = text.split_once(':').ok_or_else(wrong)?;
        if rest.is_empty() || rest.contains("://") {
            return Err(wrong());
        }
        let secret = rest.to_string();
        let channel = match kind {
            "slack" => Channel::Slack { secret },
            "teams" => Channel::Teams { secret },
            "webhook" => Channel::Webhook { secret },
            "email" => {
                let (secret, to) = rest.split_once(':').ok_or_else(wrong)?;
                let to: Vec<String> = to
                    .split(',')
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .collect();
                if secret.is_empty() || to.is_empty() {
                    return Err(wrong());
                }
                Channel::Email {
                    secret: secret.to_string(),
                    to,
                }
            }
            _ => return Err(wrong()),
        };
        check_name(channel.secret_name()).map_err(|_| wrong())?;
        Ok(Self::Channel(channel))
    }
}

/// Where the last drift that was told is remembered: beside the app's own
/// files, one for each baseline and database.
fn state_file(baseline: &Path, profile: &ConnectionProfile) -> PathBuf {
    let baseline = std::path::absolute(baseline).unwrap_or_else(|_| baseline.to_path_buf());
    let name = format!(
        "{}\0{}\0{}",
        baseline.display(),
        profile.id.0,
        profile.database.as_deref().unwrap_or_default()
    );
    let hash: String = Sha256::digest(name.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    let folder = store_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    folder.join("drift-notified").join(hash)
}

/// Each target remembers for itself, so one that failed does not make the
/// others tell again.
fn state_of(state: &Path, target: &Target) -> PathBuf {
    let hash: String = Sha256::digest(format!("{target:?}").as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut name = state.as_os_str().to_owned();
    name.push(format!("-{hash}"));
    PathBuf::from(name)
}

/// Why a target counts as not told; `None` when it was.
fn not_told(sent: Result<(), DeliveryError>) -> Option<String> {
    match sent {
        Ok(()) => None,
        // Twice is better than never.
        Err(e @ DeliveryError::Unknown(_)) => Some(format!(
            "The notification may not have arrived, so the next check sends it again: {e}"
        )),
        Err(e) => Some(format!("The notification was not sent: {e}")),
    }
}

/// Whether to tell of `now`. Once no drift is found, what was told is
/// forgotten, so the next one counts as new. That holds for `NotProven` too: a
/// login that may not see everything never gets to `InSync`. A read that fails
/// in between can make SQLly tell twice, which is better than never.
fn is_news(state: &Path, outcome: Outcome, now: &str) -> bool {
    match outcome {
        Outcome::InSync | Outcome::NotProven => {
            let _ = std::fs::remove_file(state);
            false
        }
        Outcome::Drifted => std::fs::read_to_string(state).ok().as_deref() != Some(now),
    }
}

/// What to say about the sending. It never changes the exit code, which is
/// about the drift.
async fn notify_once(
    targets: &[Target],
    comparison: &Comparison,
    connection: &str,
    state: &Path,
) -> Vec<String> {
    let fingerprint = comparison.fingerprint();
    let title = format!("Schema drift on {connection}");
    let message = Message {
        title: title.clone(),
        markdown: report::markdown(comparison),
        ..Message::default()
    };
    let mut notes = Vec::new();
    for target in targets {
        let state = state_of(state, target);
        if !is_news(&state, comparison.outcome(), &fingerprint) {
            continue;
        }
        let problem = match target {
            Target::Desktop => desktop::notify(&title, &report::headline(comparison))
                .await
                .is_err()
                .then(|| "The desktop notification could not be shown.".to_string()),
            Target::Channel(channel) => not_told(deliver(channel, &message).await),
        };
        if let Some(problem) = problem {
            notes.push(problem);
        } else if let Err(e) = remember(&state, &fingerprint) {
            notes.push(format!(
                "The next check will tell of this drift again, because {} could not be written: {e:#}",
                state.display()
            ));
        }
    }
    notes
}

fn remember(state: &Path, fingerprint: &str) -> anyhow::Result<()> {
    if let Some(folder) = state.parent() {
        std::fs::create_dir_all(folder)?;
    }
    write_bytes_atomic(state, fingerprint.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_name_secrets_and_never_hold_them() {
        assert_eq!(Target::parse("desktop").unwrap(), Target::Desktop);
        assert_eq!(
            Target::parse("slack:ops").unwrap(),
            Target::Channel(Channel::Slack {
                secret: "ops".into()
            })
        );
        assert_eq!(
            Target::parse("email:smtp:a@example.com, b@example.com").unwrap(),
            Target::Channel(Channel::Email {
                secret: "smtp".into(),
                to: vec!["a@example.com".into(), "b@example.com".into()],
            })
        );
        let pasted = Target::parse("slack:https://hooks.example.com/T0/secret").unwrap_err();
        assert!(!format!("{pasted:?}").contains("T0/secret"));
        for text in [
            "slack:hooks.example.com/T0/secret",
            "email:hooks.example.com/T0/secret:a@example.com",
        ] {
            let pasted = Target::parse(text).unwrap_err();
            assert!(!format!("{pasted:?}").contains("T0/secret"), "{text}");
        }
        assert!(Target::parse("pigeon:x").is_err());
    }

    #[test]
    fn a_message_that_may_be_lost_is_sent_again() {
        assert_eq!(not_told(Ok(())), None);
        let lost = not_told(Err(DeliveryError::Unknown("HTTP 503".into()))).unwrap();
        assert!(lost.contains("again") && lost.contains("503"), "{lost}");
        let ops = Target::parse("slack:ops").unwrap();
        let state = Path::new("told").join("a");
        assert_ne!(state_of(&state, &ops), state_of(&state, &Target::Desktop));
    }

    #[test]
    fn saving_a_baseline_warns_of_passwords_in_definitions() {
        let saved = Baseline::empty(sqlly_core::DatabaseType::Postgres);
        let (text, data) = saved_answer(Path::new("db/schema.json"), &saved);
        assert!(text.contains("a password written in a routine"), "{text}");
        let warning = data["warning"].as_str().unwrap();
        assert!(text.contains(warning));
    }

    #[test]
    fn a_replaced_baseline_keeps_what_was_not_given() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("schema.json");
        let old = Baseline {
            schemas: vec!["sales".into()],
            ignore: vec!["tmp_*".into()],
            ..Baseline::empty(sqlly_core::DatabaseType::Postgres)
        };
        let given = Scope {
            schemas: vec!["hr".into()],
            ignore: Vec::new(),
        };
        assert!(kept_scope(&given, &file).unwrap().ignore.is_empty());
        std::fs::write(&file, old.to_text()).unwrap();
        let kept = kept_scope(&given, &file).unwrap();
        assert_eq!((kept.schemas, kept.ignore), (given.schemas, old.ignore));
        let kept = kept_scope(&Scope::default(), &file).unwrap();
        assert_eq!(kept.schemas, ["sales"]);
        let mysql = Baseline {
            schemas: vec!["shop".into()],
            ignore: vec!["tmp_*".into()],
            ..Baseline::empty(sqlly_core::DatabaseType::MySql)
        };
        std::fs::write(&file, mysql.to_text()).unwrap();
        let kept = kept_scope(&Scope::default(), &file).unwrap();
        assert!(kept.schemas.is_empty());
        assert_eq!(kept.ignore, ["tmp_*"]);
        std::fs::write(&file, "no baseline").unwrap();
        assert!(kept_scope(&Scope::default(), &file).is_err());
    }

    #[test]
    fn a_drift_is_news_once_until_it_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("told").join("a");
        assert!(is_news(&state, Outcome::Drifted, "1"));
        remember(&state, "1").unwrap();
        assert!(!is_news(&state, Outcome::Drifted, "1"));
        assert!(is_news(&state, Outcome::Drifted, "2"));
        for settled in [Outcome::NotProven, Outcome::InSync] {
            remember(&state, "1").unwrap();
            assert!(!is_news(&state, settled, ""));
            assert!(is_news(&state, Outcome::Drifted, "1"), "{settled:?}");
        }
    }
}
