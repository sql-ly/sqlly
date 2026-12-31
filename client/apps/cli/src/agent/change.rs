//! `sqlly-cli change …`: change requests for tickets and CI.
//!
//! The same service as the app's Data Change window. A run keeps every rule
//! of the saved connection: production, SELECT-only, rollback and unlock
//! rules are not lifted by an approval, so a connection that needs the app's
//! production unlock is still refused here.

use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde_json::{Value, json};
use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lang::sqlmodel::ConnectionKind;
use sqlly_services::data_change::{
    ApprovalState, Change, ChangeError, ChangeRequest, ChangeResult, ChangeStore, HistoryEvent,
    Identity, Masks, People, Preview, RequestDraft, RunContext, RunImages, RunOutcome, Target,
    UndoCopy, Warning, connections_damaged, display_cell, identity, request::DEFAULT_VALID_HOURS,
    run, saved_rules, settle, statement::visible, trigger_may_write,
};
use sqlly_services::masking::MaskingRules;
use sqlly_services::mcp::store_view::StoreView;
use uuid::Uuid;

use crate::agent::connections::{
    apply_database_override, is_production, load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ErrorBody, ExitCode, emit};

#[derive(Subcommand, Debug, Clone)]
pub enum ChangeAction {
    /// Show the rows an UPDATE or DELETE would change, without changing them.
    Preview {
        /// Saved connection name or id (see `connections list`).
        connection: String,
        #[command(flatten)]
        sql: SqlArgs,
        #[arg(long)]
        database: Option<String>,
    },
    /// Preview a change and write it to a signed request file.
    New {
        connection: String,
        #[command(flatten)]
        sql: SqlArgs,
        #[arg(long)]
        database: Option<String>,
        #[command(flatten)]
        request: RequestArgs,
    },
    /// Show a request file: the statement, the rows, and who signed it.
    Show { file: PathBuf },
    /// Check that a request may run: signatures, dates and approval.
    Verify {
        file: PathBuf,
        #[command(flatten)]
        people: PeopleArgs,
        /// Ask for a second person even if the request does not.
        #[arg(long)]
        require_approval: bool,
    },
    /// Sign a request as approved.
    Approve {
        file: PathBuf,
        #[arg(long, default_value = "")]
        comment: String,
        /// Approve although the file leaves out some of the rows or values.
        #[arg(long)]
        accept_unseen: bool,
    },
    /// Sign a request as rejected.
    Reject {
        file: PathBuf,
        #[arg(long, default_value = "")]
        comment: String,
    },
    /// Run a request in one transaction. Rolls back unless the rows are exactly the ones reviewed.
    Run {
        connection: String,
        file: PathBuf,
        #[arg(long)]
        database: Option<String>,
        #[command(flatten)]
        people: PeopleArgs,
        /// Save the previous values in this file, readable by you, instead of encrypted on this computer.
        #[arg(long)]
        undo_file: Option<PathBuf>,
        /// For an undo request: read the recorded values from this file.
        #[arg(long)]
        restore_from: Option<PathBuf>,
        /// Agree to change data on a connection that asks for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Prepare a request that puts back the values from before a run.
    Undo {
        connection: String,
        /// The run to undo (see `change history`).
        run: Uuid,
        #[arg(long)]
        database: Option<String>,
        /// Read the recorded values from a file written with --undo-file.
        #[arg(long)]
        restore_from: Option<PathBuf>,
        /// Print a SQL script instead of writing a request.
        #[arg(long, conflicts_with_all = ["output", "reason"])]
        script: bool,
        #[command(flatten)]
        request: UndoArgs,
    },
    /// List the changes run from this computer.
    History,
    /// Look up a run whose outcome was not known.
    Settle {
        connection: String,
        run: Uuid,
        #[arg(long)]
        database: Option<String>,
        /// Read the recorded values from a file written with --undo-file.
        #[arg(long)]
        restore_from: Option<PathBuf>,
    },
    /// Show your signing key for colleagues to add, creating it the first time.
    Identity {
        /// The name you sign with.
        #[arg(long)]
        name: Option<String>,
    },
    /// The people whose signature counts on this computer.
    People {
        #[command(subcommand)]
        action: PeopleAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PeopleAction {
    List,
    /// Trust a colleague's key. Compare the fingerprint with them first.
    Add {
        name: String,
        key: String,
    },
    Remove {
        key: String,
    },
}

#[derive(clap::Args, Debug, Clone)]
#[group(required = true, multiple = false)]
pub struct SqlArgs {
    /// The UPDATE or DELETE statement.
    #[arg(long)]
    sql: Option<String>,
    /// Read the statement from a file.
    #[arg(long = "sql-file")]
    sql_file: Option<PathBuf>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct RequestArgs {
    /// Why the change is needed.
    #[arg(long)]
    reason: String,
    /// Ticket number or link.
    #[arg(long)]
    ticket: Option<String>,
    /// Do not ask for a second person. A connection's own rule still applies.
    #[arg(long)]
    no_approval: bool,
    /// Hours the request stays valid.
    #[arg(long, default_value_t = DEFAULT_VALID_HOURS)]
    valid_hours: i64,
    /// The request file to write.
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct UndoArgs {
    #[arg(long, required_unless_present = "script")]
    reason: Option<String>,
    #[arg(long)]
    ticket: Option<String>,
    #[arg(long)]
    no_approval: bool,
    #[arg(long, default_value_t = DEFAULT_VALID_HOURS)]
    valid_hours: i64,
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct PeopleArgs {
    /// Trust only the people in this file, instead of this computer's list.
    /// Keep it where the people who write requests cannot change it.
    #[arg(long)]
    approvers: Option<PathBuf>,
}

type Answer = Result<(Value, String), CliError>;

pub async fn dispatch(action: &ChangeAction, json: bool) -> ExitCode {
    let store = ChangeStore::open_default();
    let (result, text) = match answer(
        action,
        &store,
        &store_path(),
        &sqlly_services::mcp::rules::masking_rules_path(),
    )
    .await
    {
        Ok((value, text)) => (Ok(value), Some(visible(&text))),
        Err(error) => (Err(plain(error)), None),
    };
    emit(json, text, result)
}

/// `error` without characters that would act on the terminal or hide text.
fn plain(mut error: CliError) -> CliError {
    let body = &mut error.body;
    for text in std::iter::once(&mut body.message).chain(&mut body.hint) {
        *text = visible(text);
    }
    error
}

/// Refusals exit with the policy code; the message key is the error code's
/// stable half, so scripts do not match on English.
fn change_error(error: ChangeError) -> CliError {
    let short = error
        .key()
        .and_then(|key| key.rsplit('.').next())
        .unwrap_or("change");
    if matches!(short, "database" | "storage" | "keyring") {
        return match short {
            "database" => CliError::sql(error.to_string()),
            _ => CliError::io(error.to_string()),
        };
    }
    CliError {
        exit: ExitCode::PolicyRefused,
        body: ErrorBody {
            code: "change_refused",
            message: error.to_string(),
            hint: None,
        },
    }
}

/// `saved` and `rules` are the app's files of connections and masking rules.
async fn answer(action: &ChangeAction, store: &ChangeStore, saved: &Path, rules: &Path) -> Answer {
    match action {
        ChangeAction::Preview {
            connection,
            sql,
            database,
        } => {
            let profile = profile(saved, connection, database.clone())?;
            let found = masks(rules, &profile)?
                .preview(&profile, &statement(sql)?)
                .await
                .map_err(change_error)?;
            Ok((json!({ "effect": found.effect }), preview_text(&found)))
        }
        ChangeAction::New {
            connection,
            sql,
            database,
            request,
        } => {
            let profile = profile(saved, connection, database.clone())?;
            let found = masks(rules, &profile)?
                .preview(&profile, &statement(sql)?)
                .await
                .map_err(change_error)?;
            write_request(store, &profile, &found, request)
        }
        ChangeAction::Show { file } => {
            let request = ChangeRequest::read(file).map_err(change_error)?;
            let request = covered(&request, saved_rules(rules), saved)?;
            let people = people(store, None)?;
            let me = me(store).ok().flatten();
            Ok((
                json!({ "request": request }),
                request_text(&request, &people, me.as_ref()),
            ))
        }
        ChangeAction::Verify {
            file,
            people: list,
            require_approval,
        } => {
            let request = ChangeRequest::read(file).map_err(change_error)?;
            let people = people(store, list.approvers.as_deref())?;
            let me = trusted_me(store, list)?;
            let state = request
                .check_runnable(*require_approval, &people, me.as_ref())
                .map_err(change_error)?;
            let text = one_line(&state_text(&state));
            Ok((json!({ "id": request.body.id, "state": text }), text))
        }
        ChangeAction::Approve {
            file,
            comment,
            accept_unseen,
        } => {
            let request = ChangeRequest::read(file).map_err(change_error)?;
            let (why, hint) = if request.body.effect.unseen() {
                (
                    "this file leaves out some of the rows or values it changes, so you are not seeing all of it",
                    "preview the statement on your own connection, then re-run with --accept-unseen",
                )
            } else {
                (
                    "your masking rules hide some of the values this file changes, so you are not seeing all of it",
                    "to see them, exclude the columns from masking on every saved connection to this address; or re-run with --accept-unseen",
                )
            };
            if covered(&request, saved_rules(rules), saved)?
                .body
                .effect
                .unseen()
                && !accept_unseen
            {
                return Err(CliError::policy(why, Some(hint.into())));
            }
            decide(store, file, true, comment)
        }
        ChangeAction::Reject { file, comment } => decide(store, file, false, comment),
        ChangeAction::Run {
            connection,
            file,
            database,
            people: list,
            undo_file,
            restore_from,
            yes,
        } => {
            let mut request = ChangeRequest::read(file).map_err(change_error)?;
            let profile = profile_for_run(saved, connection, database.clone(), *yes)?;
            let people = people(store, list.approvers.as_deref())?;
            let me = trusted_me(store, list)?;
            let context = RunContext {
                masks: Masks::for_change(saved_rules(rules), &request.body.change, &profile)
                    .map_err(change_error)?,
                store,
                people: &people,
                me: me.as_ref(),
                require_second_person: false,
                ran_by: store.my_name(),
                undo_copy: match undo_file {
                    Some(path) => UndoCopy::File(path.clone()),
                    None => UndoCopy::Encrypted,
                },
                restore_from: restore_from
                    .as_deref()
                    .map(RunImages::read_plain)
                    .transpose()
                    .map_err(change_error)?,
                cancel: cancel_on_interrupt(),
            };
            let report = run(&profile, &request, context)
                .await
                .map_err(change_error)?;
            if let Some(receipt) = report.receipt.clone() {
                request.receipts.push(receipt);
                if let Err(error) = request.write(file) {
                    eprintln!("warning: the receipt was not added to the file: {error}");
                }
            }
            outcome(
                report.run,
                report.rows,
                &report.outcome,
                &report.also_changed,
                report.problem,
                trigger_may_write(&request.body.effect.warnings),
            )
        }
        ChangeAction::Undo {
            connection,
            run,
            database,
            restore_from,
            script,
            request,
        } => {
            let images = match restore_from {
                Some(path) => RunImages::read_plain(path),
                None => store.images(*run),
            }
            .map_err(change_error)?;
            if images.run != *run {
                return Err(CliError::usage("that file holds the values of another run"));
            }
            if *script {
                if restore_from.is_some() {
                    // A plain file can be edited: its names must be the table's.
                    let profile = profile(saved, connection, database.clone())?;
                    masks(rules, &profile)?
                        .undo_preview(&profile, &images)
                        .await
                        .map_err(change_error)?;
                }
                let profile = profile(saved, connection, database.clone())?;
                // The run may have been on another connection than the named one.
                let own = masks(rules, &profile)?;
                let sql = saved_connections(saved)
                    .and_then(|saved| Masks::for_run(saved_rules(rules)?, &saved, &images))
                    .and_then(|masks| masks.undo_script(&images))
                    .and_then(|_| own.undo_script(&images))
                    .map_err(change_error)?;
                return Ok((json!({ "sql": sql }), sql));
            }
            let profile = profile(saved, connection, database.clone())?;
            let found = Masks::for_undo(saved_rules(rules), &profile)
                .undo_preview(&profile, &images)
                .await
                .map_err(change_error)?;
            let request = RequestArgs {
                reason: request.reason.clone().unwrap_or_default(),
                ticket: request.ticket.clone(),
                no_approval: request.no_approval,
                valid_hours: request.valid_hours,
                output: request.output.clone(),
            };
            write_request(store, &profile, &found, &request)
        }
        ChangeAction::History => history(store),
        ChangeAction::Settle {
            connection,
            run,
            database,
            restore_from,
        } => {
            let profile = profile(saved, connection, database.clone())?;
            let recorded = restore_from
                .as_deref()
                .map(RunImages::read_plain)
                .transpose()
                .map_err(change_error)?;
            let found = settle(&profile, store, *run, recorded)
                .await
                .map_err(|error| {
                    let masks = Masks::for_undo(saved_rules(rules), &profile);
                    change_error(masks.error(error, "", None))
                })?;
            outcome(*run, 0, &found, &[], None, false)
        }
        ChangeAction::Identity { name } => {
            if let Some(name) = name {
                store.set_my_name(name).map_err(change_error)?;
            }
            let me = Identity::load_or_create(store.secrets(), &store.my_name())
                .map_err(change_error)?;
            let (key, print) = (me.public_key(), me.fingerprint());
            Ok((
                json!({ "name": me.name, "key": key, "fingerprint": print }),
                format!("{}\nkey          {key}\nfingerprint  {print}", me.name),
            ))
        }
        ChangeAction::People { action } => edit_people(store, action),
    }
}

/// Text from a file somebody else wrote, kept to one line so it cannot pass
/// for one of ours.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A value on one line, with its line breaks and tabs still visible.
fn one_cell(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => '\u{240A}',
            '\r' => '\u{240D}',
            '\t' => '\u{2409}',
            other => other,
        })
        .collect()
}

/// Ctrl+C stops a run cleanly, up to the moment it commits.
fn cancel_on_interrupt() -> tokio_util::sync::CancellationToken {
    let token = tokio_util::sync::CancellationToken::new();
    let stop = token.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stop.cancel();
        }
    });
    token
}

fn statement(args: &SqlArgs) -> Result<String, CliError> {
    match (&args.sql, &args.sql_file) {
        (Some(sql), _) => Ok(sql.clone()),
        (None, Some(path)) => {
            std::fs::read_to_string(path).map_err(|error| CliError::io(error.to_string()))
        }
        (None, None) => Err(CliError::usage("pass --sql or --sql-file")),
    }
}

fn profile(
    saved: &Path,
    name: &str,
    database: Option<String>,
) -> Result<ConnectionProfile, CliError> {
    let store = load_store(saved)?;
    let mut profile = apply_database_override(resolve_connection(&store, name)?, database)?;
    // Everything but a run only reads.
    profile.enforce_read_only = true;
    Ok(profile)
}

/// A profile that may write, or the reason it may not. Rules the CLI has no
/// way to honour refuse the run.
fn profile_for_run(
    saved: &Path,
    name: &str,
    database: Option<String>,
    yes: bool,
) -> Result<ConnectionProfile, CliError> {
    let store = load_store(saved)?;
    let mut profile = apply_database_override(resolve_connection(&store, name)?, database)?;
    let view = std::fs::read_to_string(saved)
        .ok()
        .map(|text| StoreView::parse(&text))
        .transpose()
        .map_err(CliError::io)?
        .unwrap_or_default();
    let rules = view.effective_rules(&profile);
    super::connections::refuse_unknown_group(&store, &profile)?;
    if rules.production || is_production(&store, &profile) {
        return Err(CliError::policy(
            "writes are refused on production connections from the CLI, approved or not",
            Some("run the request in the app, after unlocking production".into()),
        ));
    }
    if rules.touch_id_for_changes || rules.touch_id_to_connect || rules.ai_review {
        return Err(CliError::policy(
            "this connection asks for Touch ID or an AI review before a change, which the CLI cannot do",
            Some("run the request in the app".into()),
        ));
    }
    if rules.confirm_changes && !yes {
        return Err(CliError::policy(
            "this connection asks for confirmation before a change",
            Some("re-run with --yes".into()),
        ));
    }
    profile.block_all_but_select |= rules.select_only;
    profile.auto_wrap_rollback |= rules.rollback_wrap;
    profile.require_approved_changes |= rules.approved_changes_only;
    Ok(profile)
}

/// The masks of `profile` and the rules saved in the file `rules`.
fn masks(rules: &Path, profile: &ConnectionProfile) -> Result<Masks, CliError> {
    let rules = saved_rules(rules).map_err(change_error)?;
    Ok(Masks::new(rules, profile))
}

/// The masks of the saved connections to `target`. Rules or connections that
/// cannot be read are an error: what they hide would show.
fn target_masks(
    rules: ChangeResult<MaskingRules>,
    target: &Target,
    saved: &Path,
) -> ChangeResult<Masks> {
    Ok(Masks::for_target(
        rules?,
        &saved_connections(saved)?,
        target,
    ))
}

fn saved_connections(saved: &Path) -> ChangeResult<Vec<ConnectionProfile>> {
    match load_store(saved) {
        Ok(store) => Ok(store.profiles),
        Err(error) => Err(connections_damaged(saved, &error.body.message)),
    }
}

/// `request` as this person may see it. Its file names no connection. An undo
/// is shown without any value when the masks are not known.
fn covered(
    request: &ChangeRequest,
    rules: ChangeResult<MaskingRules>,
    saved: &Path,
) -> Result<ChangeRequest, CliError> {
    let masks = match target_masks(rules, &request.body.target, saved) {
        Err(why) if matches!(request.body.change, Change::Restore { .. }) => Masks::everything(why),
        masks => masks.map_err(change_error)?,
    };
    let mut shown = request.clone();
    masks.cover(&mut shown.body);
    Ok(shown)
}

fn me(store: &ChangeStore) -> Result<Option<Identity>, CliError> {
    Identity::load(store.secrets(), &store.my_name()).map_err(change_error)
}

/// With an explicit list only that list counts, not whoever is signed in on
/// the machine; the credential store is then not needed either.
fn trusted_me(store: &ChangeStore, list: &PeopleArgs) -> Result<Option<Identity>, CliError> {
    if list.approvers.is_some() {
        Ok(None)
    } else {
        me(store)
    }
}

fn people(store: &ChangeStore, file: Option<&Path>) -> Result<People, CliError> {
    if let Some(file) = file
        && !file.is_file()
    {
        return Err(CliError::usage(format!("no such file: {}", file.display())));
    }
    let own = store.people_path();
    People::read(file.unwrap_or(&own)).map_err(change_error)
}

fn write_request(
    store: &ChangeStore,
    profile: &ConnectionProfile,
    found: &Preview,
    args: &RequestArgs,
) -> Answer {
    let author = Identity::load_or_create(store.secrets(), &store.my_name()).map_err(|error| {
        let mut error = change_error(error);
        error.body.hint = Some("run: sqlly-cli change identity --name \"Your Name\"".into());
        error
    })?;
    let request = ChangeRequest::create(
        RequestDraft {
            reason: args.reason.clone(),
            ticket: args.ticket.clone(),
            second_person: !args.no_approval || profile.require_approved_changes,
            valid_hours: args.valid_hours,
            target: found.target.clone(),
            change: found.change.clone(),
            effect: found.effect.clone(),
        },
        &author,
    )
    .map_err(change_error)?;
    let path = args
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(request.file_name()));
    if path.exists() {
        return Err(CliError::usage(format!(
            "{} already exists",
            path.display()
        )));
    }
    request.write(&path).map_err(change_error)?;
    Ok((
        json!({ "id": request.body.id, "file": path, "effect": request.body.effect }),
        format!("{}\nWrote {}", preview_text(found), path.display()),
    ))
}

fn decide(store: &ChangeStore, file: &Path, approved: bool, comment: &str) -> Answer {
    let mut request = ChangeRequest::read(file).map_err(change_error)?;
    let me = Identity::load_or_create(store.secrets(), &store.my_name()).map_err(change_error)?;
    request
        .decide(&me, approved, comment)
        .map_err(change_error)?;
    request.write(file).map_err(change_error)?;
    let word = if approved { "Approved" } else { "Rejected" };
    Ok((
        json!({ "id": request.body.id, "approved": approved, "name": me.name }),
        format!("{word} as {} ({})", me.name, me.fingerprint()),
    ))
}

fn outcome(
    run: Uuid,
    rows: u64,
    outcome: &RunOutcome,
    also: &[String],
    problem: Option<ChangeError>,
    trigger: bool,
) -> Answer {
    let problem = problem.map(|error| one_line(&change_error(error).body.message));
    match outcome {
        RunOutcome::Committed => {
            let mut text = format!("Committed. Run {run}, {rows} rows");
            if !also.is_empty() {
                text += &format!("\nAlso changed by the database: {}", also.join(", "));
            }
            if let Some(problem) = &problem {
                text += &format!("\n{problem}");
            }
            Ok((
                json!({ "run": run, "outcome": "committed", "rows": rows, "also_changed": also, "problem": problem }),
                text,
            ))
        }
        RunOutcome::RolledBack(error) => {
            let mut error = change_error(error.clone());
            error.body.message = format!(
                "this change was rolled back: {}",
                one_line(&error.body.message)
            );
            if trigger {
                error.body.message += ". A trigger may have written something of its own";
            }
            Err(error)
        }
        RunOutcome::Unknown => Err(CliError {
            exit: ExitCode::Error,
            body: ErrorBody {
                code: "outcome_unknown",
                message: format!(
                    "it is not known whether the change of run {run} was kept{}",
                    problem.map(|p| format!(": {p}")).unwrap_or_default()
                ),
                hint: Some(format!("run: sqlly-cli change settle <connection> {run}")),
            },
        }),
    }
}

fn history(store: &ChangeStore) -> Answer {
    let runs = store.runs().map_err(change_error)?;
    let people = people(store, None)?;
    let mine = me(store).ok().flatten().map(|me| me.public_key());
    let mut lines = Vec::new();
    let mut values = Vec::new();
    for run in &runs {
        let last = &run.last;
        let event = match last.event {
            HistoryEvent::Committed if run.undone_by.is_some() => "undone",
            HistoryEvent::Committed => "committed",
            HistoryEvent::RolledBack => "rolled back",
            HistoryEvent::Started | HistoryEvent::Unknown => "unknown",
        };
        lines.push(format!(
            "{}  {}  {event:<11}  {} rows  {}.{}  {}  {}",
            last.at.format("%Y-%m-%d %H:%M"),
            last.run,
            last.rows,
            one_line(&last.target.schema),
            one_line(&last.target.table),
            one_line(&match people.name_of(&last.author_key) {
                Some(name) => name.to_string(),
                None if Some(&last.author_key) == mine.as_ref() => "you".to_string(),
                None => format!(
                    "{} (unverified, key {})",
                    last.author,
                    identity::fingerprint(&last.author_key)
                ),
            }),
            one_line(&last.reason)
        ));
        if !last.warnings.is_empty() {
            lines.push("  shown before the run:".into());
        }
        for warning in &last.warnings {
            lines.push(format!(
                "    {}",
                one_line(&warning_text(warning, last.target.engine))
            ));
        }
        values.push(json!({ "event": event, "run": last, "undone_by": run.undone_by }));
    }
    if lines.is_empty() {
        lines.push("No changes have been run from this computer.".into());
    }
    Ok((json!({ "runs": values }), lines.join("\n")))
}

fn edit_people(store: &ChangeStore, action: &PeopleAction) -> Answer {
    let path = store.people_path();
    let mut people = People::read(&path).map_err(change_error)?;
    match action {
        PeopleAction::List => {}
        PeopleAction::Add { name, key } => {
            people.add(name, key).map_err(change_error)?;
            people.write(&path).map_err(change_error)?;
        }
        PeopleAction::Remove { key } => {
            if !people.remove(key) {
                return Err(CliError::not_found("that key is not in the list"));
            }
            people.write(&path).map_err(change_error)?;
        }
    }
    let lines: Vec<String> = people
        .people
        .iter()
        .map(|p| format!("{}  {}  {}", p.name, identity::fingerprint(&p.key), p.key))
        .collect();
    let text = if lines.is_empty() {
        "No trusted people yet.".to_string()
    } else {
        lines.join("\n")
    };
    Ok((json!(people), text))
}

fn warning_text(warning: &Warning, engine: DatabaseType) -> String {
    match warning {
        Warning::Trigger { name } => {
            format!("trigger {name} will run; undo does not reverse its work")
        }
        Warning::Cascade {
            table,
            action,
            rows,
        } => {
            let rows = rows.map_or("an unknown number of".to_string(), |n| n.to_string());
            // MySQL and MariaDB fire no triggers for what a foreign key does.
            let triggers = match engine.connection_kind() {
                ConnectionKind::MySqlWire => "",
                _ => ". Triggers there can run too",
            };
            format!("{action} reaches {rows} rows in {table}, and rows that depend on those; undo does not restore them{triggers}")
        }
        Warning::DecidedAtRun { column } => format!("{column} gets its value when the change runs"),
        Warning::FilterDecidedAtRun => {
            "the WHERE clause can match other rows each time it is read; the run fails if it does"
                .into()
        }
        Warning::NotRecorded { column } => {
            format!("{column} cannot be recorded, so undo will not restore it")
        }
        Warning::HiddenTriggers => {
            "this login may not be shown every trigger on the table; others may run too".into()
        }
        Warning::HiddenForeignKeys => {
            "SQLLY can't tell whether more foreign keys refer to this table; rows elsewhere may be deleted or changed too".into()
        }
        Warning::RowPolicy => {
            "a row policy can hide rows of this table from this login; hidden rows are neither counted nor changed".into()
        }
        Warning::HiddenRowPolicies => {
            "SQLLY can't tell whether a row policy hides rows of this table; hidden rows are neither counted nor changed".into()
        }
        Warning::KeyChecksWereOff => {
            "foreign key checks were switched off for this connection; SQLLY switches them on for this change".into()
        }
        Warning::Unrecognized => {
            "a newer version of SQLLY recorded a warning that this version does not know".into()
        }
        Warning::ReplicaRole => {
            "this session has the replica role, so foreign keys and ordinary triggers do nothing; rows elsewhere may be left referring to nothing".into()
        }
        Warning::AlreadySet { rows } => {
            format!("rows that already hold the new values: {rows}")
        }
        Warning::ServerChanged => {
            "another server answers at this address now; every recorded value was compared with its rows"
                .into()
        }
        Warning::Automatic { column } => {
            format!("the database also updates {column} by itself; undo does not restore it")
        }
    }
}

fn preview_text(found: &Preview) -> String {
    let effect = &found.effect;
    let mut lines = vec![format!(
        "{} rows in {}.{} on {}",
        effect.row_count,
        one_line(&found.target.schema),
        one_line(&found.target.table),
        one_line(&found.target.address)
    )];
    let class = |name: &str| {
        found
            .columns
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.class)
    };
    let show = |name: &str, cell: &Option<String>| {
        if effect.hidden.iter().any(|h| h == name) {
            "(hidden)".to_string()
        } else {
            one_cell(&class(name).map_or_else(
                || cell.clone().unwrap_or_else(|| "NULL".into()),
                |class| display_cell(class, cell),
            ))
        }
    };
    let undecided = |name: &str| {
        effect
            .warnings
            .iter()
            .any(|w| matches!(w, Warning::DecidedAtRun { column } if column == name))
    };
    const SHOWN: usize = 20;
    for row in effect.rows.iter().take(SHOWN) {
        let key: Vec<String> = effect
            .key_columns
            .iter()
            .zip(&row.key)
            .map(|(name, cell)| format!("{name}={}", show(name, cell)))
            .collect();
        let mut line = format!("  {}", key.join(", "));
        for (i, name) in effect.columns.iter().enumerate() {
            let before = row.before.as_ref().map(|cells| show(name, &cells[i]));
            let after = row.after.as_ref().map(|cells| {
                if undecided(name) {
                    "(decided when it runs)".to_string()
                } else {
                    show(name, &cells[i])
                }
            });
            match (before, after) {
                (Some(before), Some(after)) if effect.changed.contains(name) => {
                    line += &format!("  {name}: {before} -> {after}");
                }
                // A row that goes away, or comes back.
                (Some(only), None) | (None, Some(only)) if !effect.key_columns.contains(name) => {
                    line += &format!("  {name}: {only}");
                }
                _ => {}
            }
        }
        lines.push(line);
    }
    if effect.row_count > SHOWN as u64 {
        lines.push(format!("  and {} more", effect.row_count - SHOWN as u64));
    }
    lines.extend(
        effect
            .warnings
            .iter()
            .map(|w| format!("note: {}", one_line(&warning_text(w, found.target.engine)))),
    );
    lines.join("\n")
}

fn state_text(state: &ApprovalState) -> String {
    match state {
        ApprovalState::NotRequired => "No second person needed".into(),
        ApprovalState::Waiting => "Waiting for approval".into(),
        ApprovalState::UnknownApprover { name, key } => format!(
            "Signed with a key that is not trusted here ({}), by someone calling themselves {name}",
            identity::fingerprint(key)
        ),
        ApprovalState::Approved { name, at } => {
            format!("Approved by {name} on {}", at.format("%Y-%m-%d %H:%M UTC"))
        }
        ApprovalState::Rejected { name, comment } if comment.is_empty() => {
            format!("Rejected by {name}")
        }
        ApprovalState::Rejected { name, comment } => format!("Rejected by {name}: {comment}"),
    }
}

/// The name this computer knows a key by; a claimed name is marked as such.
fn who(claimed: &str, key: &str, people: &People, me: Option<&Identity>) -> String {
    one_line(&match people.name_of(key) {
        Some(name) => name.to_string(),
        None if me.is_some_and(|me| me.public_key() == key) => format!("{claimed} (you)"),
        None => format!(
            "{claimed} (key not trusted here: {})",
            identity::fingerprint(key)
        ),
    })
}

fn request_text(request: &ChangeRequest, people: &People, me: Option<&Identity>) -> String {
    let body = &request.body;
    let statement = match &body.change {
        // The margin keeps a statement from posing as one of our own lines.
        Change::Statement { sql } => sql
            .split(['\n', '\r'])
            .map(|line| format!("  | {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        Change::Restore { run, .. } => format!("Undo of run {run}"),
    };
    let author = who(&body.author, &request.signed.key, people, me);
    let mut lines = vec![
        format!("Request   {}", body.id),
        format!("Author    {}", one_line(&author)),
        format!("Reason    {}", one_line(&body.reason)),
    ];
    if let Some(ticket) = &body.ticket {
        lines.push(format!("Ticket    {}", one_line(ticket)));
    }
    lines.extend([
        format!("Expires   {}", body.expires.format("%Y-%m-%d %H:%M UTC")),
        format!(
            "Target    {}",
            one_line(&format!(
                "{} · {}",
                body.target.address, body.target.database
            ))
        ),
        format!(
            "Status    {}",
            one_line(&state_text(&request.approval(false, people, me)))
        ),
    ]);
    for decision in &request.decisions {
        let word = if decision.approved {
            "approved"
        } else {
            "rejected"
        };
        lines.push(format!(
            "Signed    {word} by {}",
            who(&decision.name, &decision.signed.key, people, me)
        ));
    }
    for receipt in &request.receipts {
        let word = if receipt.committed {
            "ran"
        } else {
            "outcome unknown,"
        };
        lines.push(format!(
            "Run       {word} by {}",
            who(&receipt.name, &receipt.signed.key, people, me)
        ));
    }
    if body.effect.unseen() {
        lines.push("Warning   this file leaves out some of the rows or values it changes".into());
    }
    lines.extend([String::new(), statement, String::new()]);
    let shown = Preview {
        target: body.target.clone(),
        change: body.change.clone(),
        effect: body.effect.clone(),
        rows: Vec::new(),
        columns: Vec::new(),
    };
    lines.push(preview_text(&shown));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use sqlly_core::{ConnectionEnvironment, SecretProvider, SecretRef, StudioError};
    use sqlly_services::data_change::MemorySecrets;

    use super::*;

    #[test]
    fn a_cascade_runs_no_triggers_on_mysql_and_mariadb() {
        let cascade = Warning::Cascade {
            table: "orders".into(),
            action: "ON DELETE CASCADE".into(),
            rows: Some(3),
        };
        for (engine, run) in [
            (DatabaseType::Postgres, true),
            (DatabaseType::MySql, false),
            (DatabaseType::MariaDb, false),
        ] {
            let told = warning_text(&cascade, engine);
            assert_eq!(told.contains("Triggers there"), run, "{engine:?}: {told}");
        }
    }

    #[test]
    fn an_error_cannot_act_on_the_terminal() {
        let error = StudioError::QueryExecution("\u{1b}[2J\u{202e}first\rgone".into());
        let back = RunOutcome::RolledBack(error.into());
        let told = plain(outcome(Uuid::new_v4(), 1, &back, &[], None, false).unwrap_err());
        let message = told.body.message;
        assert_eq!(message, visible(&message));
        assert!(message.contains("gone") && !message.contains('\r'));
        assert_eq!(visible("a\r\nb\rc\u{202e}"), "a\nb\u{fffd}c\u{fffd}");
    }

    #[test]
    fn every_outcome_says_what_went_wrong_and_claims_no_more() {
        let run = Uuid::new_v4();
        let error = || ChangeError::from(StudioError::QueryExecution("the key\n is taken".into()));
        let back = outcome(run, 1, &RunOutcome::RolledBack(error()), &[], None, true).unwrap_err();
        let message = back.body.message;
        assert!(message.starts_with("this change was rolled back: "));
        assert!(message.contains("the key is taken"), "{message}");
        assert!(message.contains("A trigger may"), "{message}");
        let unknown = outcome(run, 1, &RunOutcome::Unknown, &[], Some(error()), true).unwrap_err();
        assert_eq!(unknown.body.code, "outcome_unknown");
        assert!(unknown.body.message.contains("the key is taken"));
        let (json, text) =
            outcome(run, 1, &RunOutcome::Committed, &[], Some(error()), true).unwrap();
        assert!(text.contains("the key is taken"), "{text}");
        assert!(
            json["problem"]
                .as_str()
                .unwrap()
                .contains("the key is taken")
        );
    }

    #[derive(Parser)]
    struct Line {
        #[command(subcommand)]
        action: ChangeAction,
    }

    struct Desk {
        dir: tempfile::TempDir,
    }

    impl Desk {
        /// A shop database, saved as `shop`, or as production under `live`.
        fn new() -> Self {
            let desk = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            rusqlite::Connection::open(desk.path("shop.db"))
                .unwrap()
                .execute_batch(
                    "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT);
                     INSERT INTO orders VALUES (1, 'open'), (2, 'open'), (3, 'paid');",
                )
                .unwrap();
            let profile = |name: &str, environment| {
                let mut profile = ConnectionProfile::sql_login(
                    name,
                    desk.path("shop.db").to_string_lossy(),
                    "",
                    SecretRef {
                        provider: SecretProvider::InMemory,
                        key: String::new(),
                    },
                );
                profile.name = name.into();
                profile.database_type = DatabaseType::Sqlite;
                profile.environment = environment;
                profile
            };
            let mut locked = profile("reader", ConnectionEnvironment::Dev);
            locked.block_all_but_select = true;
            let mut masked = profile("masked", ConnectionEnvironment::Dev);
            masked.masking.include = vec![sqlly_core::MaskRule {
                pattern: "main.orders.status".into(),
                scope: sqlly_core::RuleScope::TableDotColumn,
            }];
            let saved = json!({ "version": 1, "profiles": [
                profile("shop", ConnectionEnvironment::Dev),
                profile("live", ConnectionEnvironment::Production),
                locked,
            ]});
            let only_masked = json!({ "version": 1, "profiles": [masked] });
            std::fs::write(desk.path("masked.json"), only_masked.to_string()).unwrap();
            std::fs::write(desk.path("connections.json"), saved.to_string()).unwrap();
            desk
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Somebody with their own key, history and list of people.
        fn person(&self, name: &str) -> ChangeStore {
            let store = ChangeStore::new(self.path(name), Box::<MemorySecrets>::default());
            store.set_my_name(name).unwrap();
            store
        }

        async fn run(&self, who: &ChangeStore, line: &[&str]) -> Result<Value, CliError> {
            let line = std::iter::once("change").chain(line.iter().copied());
            let action = Line::try_parse_from(line).unwrap().action;
            answer(
                &action,
                who,
                &self.path("connections.json"),
                &self.path("rules.json"),
            )
            .await
            .map(|(value, _)| value)
        }

        async fn refused(&self, who: &ChangeStore, line: &[&str]) -> String {
            let error = self.run(who, line).await.unwrap_err();
            assert_eq!(
                error.exit,
                ExitCode::PolicyRefused,
                "{}",
                error.body.message
            );
            error.body.message
        }

        fn statuses(&self) -> String {
            let db = rusqlite::Connection::open(self.path("shop.db")).unwrap();
            db.query_row(
                "SELECT group_concat(status) FROM (SELECT status FROM orders ORDER BY id)",
                [],
                |row| row.get(0),
            )
            .unwrap()
        }
    }

    const CLOSE: &str = "UPDATE orders SET status = 'closed' WHERE status = 'open'";

    /// Everything a caller such as an agent can read back.
    #[tokio::test]
    async fn no_output_holds_a_masked_value() {
        let desk = Desk::new();
        let ada = desk.person("Ada");
        let path = |name: &str| desk.path(name).to_str().unwrap().to_string();
        let saved = desk.path("masked.json");
        let go = async |line: &[&str]| {
            let line = std::iter::once("change").chain(line.iter().copied());
            let action = Line::try_parse_from(line).unwrap().action;
            answer(&action, &ada, &saved, &desk.path("rules.json")).await
        };
        let hidden = |(value, text): &(Value, String)| {
            for shown in [value.to_string(), text.clone()] {
                assert!(!shown.contains("open"), "{shown}");
            }
        };
        let sql = "DELETE FROM orders WHERE id = 1";
        hidden(&go(&["preview", "masked", "--sql", sql]).await.unwrap());

        // Written on a connection without the mask, then read with it.
        let open = path("open.json");
        let new = ["--no-approval", "--reason", "Asked to", "--output"];
        let line = [&["new", "shop", "--sql", sql][..], &new, &[&open]].concat();
        desk.run(&ada, &line).await.unwrap();
        assert!(std::fs::read_to_string(&open).unwrap().contains("open"));
        hidden(&go(&["show", &open]).await.unwrap());
        let error = go(&["approve", &open, "--comment", "Fine"])
            .await
            .unwrap_err();
        assert!(error.body.message.contains("your masking rules"));

        let undo = path("undo.json");
        let run = ["run", "masked", &open, "--undo-file", &undo];
        let error = go(&run).await.unwrap_err();
        assert_eq!(error.exit, ExitCode::PolicyRefused);
        assert!(!Path::new(&undo).exists());
        assert_eq!(desk.statuses(), "open,open,paid");

        let done = go(&["run", "masked", &open]).await.unwrap();
        hidden(&done);
        let id = done.0["run"].as_str().unwrap().to_string();
        hidden(&go(&["history"]).await.unwrap());
        let error = go(&["undo", "masked", &id, "--script"]).await.unwrap_err();
        assert!(error.body.message.contains("status"));
        // Deleted, and saved again without its mask.
        let mut bare = load_store(&saved).unwrap().profiles;
        bare[0].masking = Default::default();
        let bare = json!({ "version": 1, "profiles": bare });
        std::fs::write(desk.path("bare.json"), bare.to_string()).unwrap();
        let action = Line::try_parse_from(["change", "undo", "masked", &id, "--script"]);
        let (bare, rules) = (desk.path("bare.json"), desk.path("rules.json"));
        let error = answer(&action.unwrap().action, &ada, &bare, &rules)
            .await
            .unwrap_err();
        assert!(error.body.message.contains("status"));

        let mut both = load_store(&saved).unwrap().profiles;
        both.extend(load_store(&desk.path("connections.json")).unwrap().profiles);
        let both = json!({ "version": 1, "profiles": both });
        std::fs::write(desk.path("connections.json"), both.to_string()).unwrap();
        let line = ["undo", "shop", &id, "--script"];
        assert!(desk.refused(&ada, &line).await.contains("status"));
        let back = path("back.json");
        let line = [&["undo", "masked", &id][..], &new, &[&back]].concat();
        hidden(&go(&line).await.unwrap());
        assert!(!std::fs::read_to_string(&back).unwrap().contains("open"));
        hidden(&go(&["run", "masked", &back]).await.unwrap());
        assert_eq!(desk.statuses(), "open,open,paid");
    }

    /// A missing file means the built-in rules; one that cannot be read must
    /// not let anything be shown or changed. Only an undo goes on.
    #[tokio::test]
    async fn damaged_rules_refuse_everything_but_an_undo() {
        let desk = Desk::new();
        let ada = desk.person("Ada");
        let path = |name: &str| desk.path(name).to_str().unwrap().to_string();
        let (first, second) = (path("first.json"), path("second.json"));
        let new = ["--no-approval", "--reason", "Asked to", "--output"];
        let one = "UPDATE orders SET status = 'closed' WHERE id = 1";
        let two = "UPDATE orders SET status = 'closed' WHERE id = 2";
        for (sql, file) in [(one, &first), (two, &second)] {
            let line = [&["new", "shop", "--sql", sql][..], &new, &[file.as_str()]].concat();
            desk.run(&ada, &line).await.unwrap();
        }
        let done = desk.run(&ada, &["run", "shop", &first]).await.unwrap();
        let id = done["run"].as_str().unwrap().to_string();
        assert_eq!(desk.statuses(), "closed,open,paid");

        std::fs::write(desk.path("rules.json"), "{ \"enabled\": tr").unwrap();
        for line in [
            &["preview", "shop", "--sql", two][..],
            &["show", &second],
            &["approve", &second, "--comment", "Fine", "--accept-unseen"],
            &["run", "shop", &second],
            &["undo", "shop", &id, "--script"],
        ] {
            let why = desk.refused(&ada, line).await;
            assert!(why.contains("rules.json"), "{line:?}: {why}");
        }
        let third = path("third.json");
        let line = [&["new", "shop", "--sql", two][..], &new, &[&third]].concat();
        assert!(desk.refused(&ada, &line).await.contains("rules.json"));
        assert!(!Path::new(&third).exists());
        assert_eq!(desk.statuses(), "closed,open,paid", "nothing was run");

        let back = path("back.json");
        let line = [&["undo", "shop", &id][..], &new, &[&back]].concat();
        desk.run(&ada, &line).await.unwrap();
        let shown = desk.run(&ada, &["show", &back]).await.unwrap().to_string();
        let file = std::fs::read_to_string(&back).unwrap();
        for text in [&shown, &file] {
            assert!(
                text.contains("\"row_count\"") && !text.contains("closed"),
                "{text}"
            );
        }
        desk.run(&ada, &["run", "shop", &back]).await.unwrap();
        assert_eq!(desk.statuses(), "open,open,paid");
    }

    /// Their masks are not known then, so the request is not shown.
    #[tokio::test]
    async fn damaged_connections_do_not_show_a_request() {
        let desk = Desk::new();
        let ada = desk.person("Ada");
        let file = desk.path("change.json").to_str().unwrap().to_string();
        let sql = "UPDATE orders SET status = 'closed' WHERE id = 1";
        let line = [
            "new", "shop", "--sql", sql, "--reason", "Asked to", "--output",
        ];
        desk.run(&ada, &[&line[..], &[&file]].concat())
            .await
            .unwrap();
        desk.run(&ada, &["show", &file]).await.unwrap();
        std::fs::write(desk.path("connections.json"), "{ \"version\": 1, ").unwrap();
        for line in [
            &["show", &file][..],
            &["approve", &file, "--comment", "Fine", "--accept-unseen"],
        ] {
            let why = desk.refused(&ada, line).await;
            assert!(why.contains("saved connections"), "{line:?}: {why}");
        }
    }

    #[tokio::test]
    async fn request_approve_run_undo() {
        let desk = Desk::new();
        let (ada, grace) = (desk.person("Ada"), desk.person("Grace"));
        let file = desk.path("fix.json");
        let file = file.to_str().unwrap();

        desk.run(&ada, &["preview", "shop", "--sql", CLOSE])
            .await
            .unwrap();
        assert_eq!(desk.statuses(), "open,open,paid");

        let new = [
            "new", "shop", "--sql", CLOSE, "--reason", "r", "--output", file,
        ];
        desk.run(&ada, &new).await.unwrap();
        desk.refused(&ada, &["run", "shop", file]).await;
        desk.refused(&ada, &["approve", file]).await;

        desk.run(&grace, &["approve", file]).await.unwrap();
        // Signed, but by nobody Ada has said she trusts.
        desk.refused(&ada, &["run", "shop", file]).await;
        let key = desk.run(&grace, &["identity"]).await.unwrap()["key"].clone();
        desk.run(&ada, &["people", "add", "Grace", key.as_str().unwrap()])
            .await
            .unwrap();
        desk.run(&ada, &["verify", file, "--require-approval"])
            .await
            .unwrap();
        assert_eq!(desk.statuses(), "open,open,paid");

        desk.run(&ada, &["run", "shop", file]).await.unwrap();
        assert_eq!(desk.statuses(), "closed,closed,paid");
        desk.refused(&ada, &["run", "shop", file]).await;

        let run = ada.runs().unwrap()[0].last.run.to_string();
        let back = desk.path("back.json");
        let back = back.to_str().unwrap();
        desk.run(
            &ada,
            &[
                "undo",
                "shop",
                &run,
                "--reason",
                "r",
                "--no-approval",
                "--output",
                back,
            ],
        )
        .await
        .unwrap();
        desk.run(&ada, &["run", "shop", back]).await.unwrap();
        assert_eq!(desk.statuses(), "open,open,paid");
    }

    #[tokio::test]
    async fn approval_does_not_lift_a_connections_own_rules() {
        let desk = Desk::new();
        let (ada, grace) = (desk.person("Ada"), desk.person("Grace"));
        let key = desk.run(&grace, &["identity"]).await.unwrap()["key"].clone();
        desk.run(&ada, &["people", "add", "Grace", key.as_str().unwrap()])
            .await
            .unwrap();
        for connection in ["live", "reader"] {
            let file = desk.path(&format!("{connection}.json"));
            let file = file.to_str().unwrap();
            let new = [
                "new", connection, "--sql", CLOSE, "--reason", "r", "--output", file,
            ];
            desk.run(&ada, &new).await.unwrap();
            desk.run(&grace, &["approve", file]).await.unwrap();
            desk.refused(&ada, &["run", connection, file, "--yes"])
                .await;
        }
        assert_eq!(desk.statuses(), "open,open,paid");
    }

    #[tokio::test]
    async fn verify_counts_only_the_people_in_the_given_file() {
        let desk = Desk::new();
        let (ada, grace, ci) = (desk.person("Ada"), desk.person("Grace"), desk.person("CI"));
        let file = desk.path("fix.json");
        let file = file.to_str().unwrap();
        let new = [
            "new", "shop", "--sql", CLOSE, "--reason", "r", "--output", file,
        ];
        desk.run(&ada, &new).await.unwrap();
        desk.run(&grace, &["approve", file]).await.unwrap();

        let list = |names: &[(&str, &Value)]| {
            let mut people = People::default();
            for (name, key) in names {
                people.add(name, key.as_str().unwrap()).unwrap();
            }
            let path = desk.path("approvers.json");
            people.write(&path).unwrap();
            path.to_str().unwrap().to_string()
        };
        let ada_key = desk.run(&ada, &["identity"]).await.unwrap()["key"].clone();
        let grace_key = desk.run(&grace, &["identity"]).await.unwrap()["key"].clone();
        let approvers = list(&[("Ada", &ada_key)]);
        desk.refused(&ci, &["verify", file, "--approvers", &approvers])
            .await;
        let approvers = list(&[("Ada", &ada_key), ("Grace", &grace_key)]);
        desk.run(&ci, &["verify", file, "--approvers", &approvers])
            .await
            .unwrap();

        let text = std::fs::read_to_string(file).unwrap();
        std::fs::write(file, text.replacen("'closed'", "'refunded'", 1)).unwrap();
        desk.refused(&ci, &["verify", file, "--approvers", &approvers])
            .await;
    }
}
