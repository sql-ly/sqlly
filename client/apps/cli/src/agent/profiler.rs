//! `sqlly-cli profiler`: print a capture's script, run a timed capture, and
//! read saved captures.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_core::DatabaseType;
use sqlly_services::admin::query_profiler::{
    self as profiler, CaptureBuffer, CaptureFile, CaptureOutput, ProfilerEvent, ProfilerScope,
    ProfilerTemplate, RunningSession, ServerFilter, SessionPlan,
};

use crate::agent::connections::{
    apply_database_override, inherited_safety, load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode, emit, emit_incomplete};

const MAX_SECONDS: u64 = 4 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EventsArg {
    /// Finished batches and procedure calls.
    Queries,
    /// The same plus every statement inside them.
    Statements,
    /// Errors, timeouts and deadlocks.
    Problems,
}

impl From<EventsArg> for ProfilerTemplate {
    fn from(value: EventsArg) -> Self {
        match value {
            EventsArg::Queries => Self::Queries,
            EventsArg::Statements => Self::Statements,
            EventsArg::Problems => Self::Problems,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ScopeArg {
    /// SQL Server and Managed Instance.
    Server,
    /// Azure SQL Database.
    Database,
}

#[derive(Debug, Clone, Args)]
pub struct CaptureOptions {
    /// What to capture.
    #[arg(long, value_enum, default_value_t = EventsArg::Queries)]
    pub events: EventsArg,
    /// Only this database (exact name; server scope only).
    #[arg(long, default_value = "")]
    pub only_database: String,
    /// Only applications whose name contains this.
    #[arg(long, default_value = "")]
    pub application: String,
    /// Only logins whose name contains this.
    #[arg(long, default_value = "")]
    pub login: String,
    /// Only client computers whose name contains this.
    #[arg(long, default_value = "")]
    pub host: String,
    /// Only statements containing this text.
    #[arg(long, default_value = "")]
    pub text: String,
    /// Only statements that took at least this many milliseconds.
    #[arg(long)]
    pub min_duration_ms: Option<u32>,
}

impl CaptureOptions {
    fn is_default(&self) -> bool {
        self.events == EventsArg::Queries && self.filter() == ServerFilter::default()
    }

    fn filter(&self) -> ServerFilter {
        ServerFilter {
            database: self.only_database.clone(),
            application: self.application.clone(),
            login: self.login.clone(),
            host: self.host.clone(),
            text: self.text.clone(),
            min_duration_ms: self.min_duration_ms,
        }
    }

    fn plan(&self, scope: ProfilerScope) -> Result<SessionPlan, CliError> {
        SessionPlan::new(
            profiler::new_session_name(),
            scope,
            self.events.into(),
            &self.filter(),
        )
        .map_err(|error| {
            let profiler::SessionPlanError::BadFilter(field) = error;
            CliError::usage(format!(
                "the {field:?} filter is longer than 200 characters or holds a control character"
            ))
        })
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum ProfilerAction {
    /// Print the script a capture would run. Connects to nothing.
    Script {
        #[arg(long, value_enum, default_value_t = ScopeArg::Server)]
        scope: ScopeArg,
        #[command(flatten)]
        options: CaptureOptions,
    },
    /// List the running event sessions that can be watched.
    Sessions {
        #[arg(long)]
        connection: String,
        #[arg(long)]
        database: Option<String>,
    },
    /// Capture for a while and print what ran. Creates an event session and
    /// removes it at the end, which needs --allow-writes; with --session it
    /// only reads one that is already running.
    Capture {
        #[arg(long)]
        connection: String,
        #[arg(long)]
        database: Option<String>,
        /// How long to capture. Ctrl-C, a termination signal or closing the
        /// window ends it early and still removes the session.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=MAX_SECONDS))]
        seconds: u64,
        /// Watch this running session instead of creating one.
        #[arg(long)]
        session: Option<String>,
        /// Allow creating the event session.
        #[arg(long)]
        allow_writes: bool,
        /// Save the capture here (.json opens again in SQLLY, .csv does not).
        /// Statement text can hold passwords and tokens; only you can read the
        /// file.
        #[arg(long)]
        output: Option<PathBuf>,
        #[command(flatten)]
        options: CaptureOptions,
    },
    /// Summarize a saved capture, the most total time first.
    Show {
        file: PathBuf,
        /// Print the events as CSV instead of the summary.
        #[arg(long)]
        csv: bool,
    },
}

pub async fn dispatch(action: &ProfilerAction, json_envelope: bool) -> ExitCode {
    match run(action).await {
        Ok(Report {
            text,
            value,
            problem: Some(problem),
        }) => emit_incomplete(json_envelope, &text, value, problem),
        Ok(Report { text, value, .. }) => emit(json_envelope, Some(text), Ok(value)),
        Err(error) => emit(json_envelope, None, Err(error)),
    }
}

/// What a command prints, and why it is not the whole answer.
struct Report {
    text: String,
    value: Value,
    problem: Option<CliError>,
}

impl From<(String, Value)> for Report {
    fn from((text, value): (String, Value)) -> Self {
        Self {
            text,
            value,
            problem: None,
        }
    }
}

/// Print a line for the person watching. The terminal may already be closed,
/// and that must not stop the session from being removed.
fn note(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

async fn run(action: &ProfilerAction) -> Result<Report, CliError> {
    match action {
        ProfilerAction::Script { scope, options } => {
            let plan = options.plan(match scope {
                ScopeArg::Server => ProfilerScope::Server,
                ScopeArg::Database => ProfilerScope::Database,
            })?;
            let text = format!(
                "{}\nGO\n\n-- When you are done:\n{}",
                plan.start_sql, plan.drop_sql
            );
            Ok((
                text,
                json!({
                    "session": plan.session_name,
                    "start_sql": plan.start_sql,
                    "drop_sql": plan.drop_sql,
                }),
            )
                .into())
        }
        ProfilerAction::Sessions {
            connection,
            database,
        } => {
            let (_, _, profile) = profile(connection, database.clone())?;
            let services = sqlly_services::Services::new();
            let (scope, sessions) = profiler::running_sessions(services.queries.as_ref(), &profile)
                .await
                .map_err(runner_error)?;
            let text = if sessions.is_empty() {
                "No running session keeps its events in a ring buffer.".to_string()
            } else {
                sessions
                    .iter()
                    .map(|s| format!("{}\t{}", s.name, s.started))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let list: Vec<Value> = sessions
                .iter()
                .map(|s| json!({"name": s.name, "started": s.started}))
                .collect();
            Ok((text, json!({"scope": scope, "sessions": list})).into())
        }
        ProfilerAction::Capture {
            connection,
            database,
            seconds,
            session,
            allow_writes,
            output,
            options,
        } => {
            if session.is_some() && !options.is_default() {
                return Err(CliError::usage(
                    "--session watches a session as it is; --events and the filters only apply to one SQLLY creates",
                ));
            }
            let (production, select_only, profile) = profile(connection, database.clone())?;
            if session.is_none() {
                may_create_session(*allow_writes, production, select_only)?;
            }
            // Before anything is captured: a place that cannot be written
            // would lose all of it.
            let output = output
                .as_deref()
                .map(|path| {
                    CaptureOutput::open(path)
                        .map(|output| (path, output))
                        .map_err(|error| {
                            CliError::io(format!("cannot write {}: {error}", path.display()))
                        })
                })
                .transpose()?;
            if let Some((path, _)) = &output {
                note(&format!(
                    "warning: {} will hold statements exactly as they ran, which can include passwords, tokens and personal data. Check it before you share it.",
                    path.display()
                ));
            }
            let captured = capture(
                &profile,
                Duration::from_secs(*seconds),
                session.clone(),
                options,
            )
            .await?;
            let file = &captured.file;
            if let Some((path, output)) = output {
                let body = if is_csv(path) {
                    profiler::events_to_csv(&file.events)
                } else {
                    file.to_json()
                };
                if let Err(error) = output.write(body.as_bytes()) {
                    // The summary is all that is left of the capture.
                    let mut problem = captured.problem();
                    let failed = format!("cannot write {}: {error}", path.display());
                    match &mut problem {
                        Some(problem) => problem.body.message.push_str(&format!("; {failed}")),
                        None => problem = Some(CliError::io(failed)),
                    }
                    let (text, value) = captured.summary();
                    return Ok(Report {
                        text,
                        value,
                        problem,
                    });
                }
            }
            let (text, value) = captured.summary();
            Ok(Report {
                text,
                value,
                problem: captured.problem(),
            })
        }
        ProfilerAction::Show { file, csv } => {
            let size = std::fs::metadata(file)
                .map_err(|error| CliError::io(format!("cannot read {}: {error}", file.display())))?
                .len();
            if size > profiler::MAX_CAPTURE_FILE_BYTES {
                return Err(CliError::usage(format!(
                    "{} is larger than a capture can be",
                    file.display()
                )));
            }
            let body = std::fs::read_to_string(file).map_err(|error| {
                CliError::io(format!("cannot read {}: {error}", file.display()))
            })?;
            let capture = CaptureFile::from_json(&body).map_err(|error| {
                CliError::usage(match error {
                    profiler::CaptureFileError::NotACapture => {
                        format!("{} is not a saved SQLLY capture", file.display())
                    }
                    profiler::CaptureFileError::Newer => format!(
                        "{} was saved by a newer SQLLY; update to read it",
                        file.display()
                    ),
                })
            })?;
            let (text, value) = summary(&capture);
            if *csv {
                return Ok((profiler::events_to_csv(&capture.events), value).into());
            }
            Ok((text, value).into())
        }
    }
}

/// A finished capture, with everything that went wrong on the way.
struct Captured {
    file: CaptureFile,
    /// Why events are missing at the end.
    cut_short: Option<String>,
    /// The session that is still on the server, why, and the script that
    /// removes it.
    not_removed: Option<(String, String, String)>,
    /// SQLly sessions from other captures that were there at the start.
    others: Vec<RunningSession>,
}

impl Captured {
    fn summary(&self) -> (String, Value) {
        let (text, mut value) = summary(&self.file);
        value["complete"] = json!(self.cut_short.is_none());
        value["session_removed"] = json!(self.not_removed.is_none());
        value["other_sqlly_sessions"] = self
            .others
            .iter()
            .map(|session| json!({"name": session.name, "started": session.started}))
            .collect();
        (text, value)
    }

    fn problem(&self) -> Option<CliError> {
        let mut messages = Vec::new();
        messages.extend(self.cut_short.clone());
        let mut hint = None;
        if let Some((name, error, drop_sql)) = &self.not_removed {
            messages.push(format!(
                "the event session {name} is still on the server: removing it failed ({error})"
            ));
            hint = Some(format!("remove it with:\n{drop_sql}"));
        }
        if messages.is_empty() {
            return None;
        }
        let mut error = CliError::sql(messages.join("; "));
        error.body.hint = hint;
        Some(error)
    }
}

/// What ended a capture before its time was up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Ctrl-C: there is time for one last read.
    Asked,
    /// The process is being ended or its window closed.
    Ended,
}

/// Everything that asks this process to stop, turned into a value so the
/// session is removed first. Listening starts here, not at the first `next`.
struct Stops {
    #[cfg(unix)]
    signals: [(tokio::signal::unix::Signal, Stop); 3],
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    logoff: tokio::signal::windows::CtrlLogoff,
    #[cfg(windows)]
    shutdown: tokio::signal::windows::CtrlShutdown,
}

impl Stops {
    #[cfg(unix)]
    fn listen() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            signals: [
                (signal(SignalKind::interrupt())?, Stop::Asked),
                (signal(SignalKind::terminate())?, Stop::Ended),
                (signal(SignalKind::hangup())?, Stop::Ended),
            ],
        })
    }

    #[cfg(unix)]
    async fn next(&mut self) -> Stop {
        let [(interrupt, asked), (terminate, ended), (hangup, closed)] = &mut self.signals;
        tokio::select! {
            _ = interrupt.recv() => *asked,
            _ = terminate.recv() => *ended,
            _ = hangup.recv() => *closed,
        }
    }

    #[cfg(windows)]
    fn listen() -> std::io::Result<Self> {
        use tokio::signal::windows;
        Ok(Self {
            ctrl_c: windows::ctrl_c()?,
            ctrl_break: windows::ctrl_break()?,
            close: windows::ctrl_close()?,
            logoff: windows::ctrl_logoff()?,
            shutdown: windows::ctrl_shutdown()?,
        })
    }

    #[cfg(windows)]
    async fn next(&mut self) -> Stop {
        tokio::select! {
            _ = self.ctrl_c.recv() => Stop::Asked,
            _ = self.ctrl_break.recv() => Stop::Ended,
            _ = self.close.recv() => Stop::Ended,
            _ = self.logoff.recv() => Stop::Ended,
            _ = self.shutdown.recv() => Stop::Ended,
        }
    }
}

/// Say which SQLly sessions are on the server already. They are only named:
/// one of them may be a capture somebody is watching.
fn report_others(others: &[RunningSession], scope: ProfilerScope) {
    if others.is_empty() {
        return;
    }
    note(&format!(
        "note: {} event session(s) made by SQLLY are already on the server. Each one is a capture running somewhere else, or was left by one that was killed. If you know it is a leftover, remove it with its script:",
        others.len()
    ));
    for session in others {
        let started = match session.started.as_str() {
            "" => "stopped".to_string(),
            started => format!("started {started} server time"),
        };
        note(&format!(
            "-- {} ({started})\n{}",
            session.name,
            profiler::drop_session_sql(scope, &session.name)
        ));
    }
}

fn profile(
    connection: &str,
    database: Option<String>,
) -> Result<(bool, bool, sqlly_core::ConnectionProfile), CliError> {
    let store = load_store(&store_path())?;
    let profile = apply_database_override(resolve_connection(&store, connection)?, database)?;
    if !matches!(
        profile.database_type,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
    ) {
        return Err(CliError::usage(
            "the profiler reads SQL Server Extended Events; this connection is another engine",
        ));
    }
    if let Err(refusal) = super::connections::refuse_unknown_group(&store, &profile) {
        // Watching a session that runs is still possible.
        eprintln!("note: {}", refusal.body.message);
    }
    let (production, select_only) = inherited_safety(&store, &profile);
    Ok((production, select_only, profile))
}

/// Creating a session changes the server: the same rules as any write.
fn may_create_session(
    allow_writes: bool,
    production: bool,
    select_only: bool,
) -> Result<(), CliError> {
    if select_only {
        return Err(CliError::policy(
            "refused: this connection only allows SELECT",
            Some("watch a running session with --session".into()),
        ));
    }
    if !allow_writes {
        return Err(CliError::policy(
            "refused: a capture creates an event session on the server",
            Some("re-run with --allow-writes, or watch a running session with --session".into()),
        ));
    }
    if production {
        return Err(CliError::policy(
            "writes are refused on production connections from the CLI",
            Some(
                "use the app's production unlock, or watch a running session with --session".into(),
            ),
        ));
    }
    Ok(())
}

async fn capture(
    profile: &sqlly_core::ConnectionProfile,
    length: Duration,
    session: Option<String>,
    options: &CaptureOptions,
) -> Result<Captured, CliError> {
    let services = sqlly_services::Services::new();
    let queries = services.queries.as_ref();
    // Also finds out which scope this server has.
    let (scope, running) = profiler::running_sessions(queries, profile)
        .await
        .map_err(runner_error)?;
    let own = match &session {
        Some(name) if running.iter().any(|s| s.name == *name) => None,
        Some(name) => {
            return Err(CliError::not_found(format!(
                "no running session named {name} keeps its events in a ring buffer"
            )));
        }
        None => Some(options.plan(scope)?),
    };
    let name = match (&own, session) {
        (Some(plan), _) => plan.session_name.clone(),
        (None, session) => session.unwrap_or_default(),
    };

    let mut buffer = CaptureBuffer::new(profiler::DEFAULT_EVENT_CAP, own.is_some());
    let others = match &own {
        // Not being able to look is no reason not to capture.
        Some(_) => profiler::leftover_sessions(queries, profile, scope)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    report_others(&others, scope);
    // From here on being stopped ends the capture instead of the process, so
    // the session is always removed.
    let mut stops = Stops::listen()
        .map_err(|error| CliError::internal(format!("cannot listen for Ctrl-C: {error}")))?;
    if let Some(plan) = &own {
        profiler::start(queries, profile, plan)
            .await
            .map_err(runner_error)?;
    }
    note(&format!(
        "Capturing for {} s. Ctrl-C ends it early.",
        length.as_secs()
    ));
    let end = tokio::time::Instant::now() + length;
    let mut cut_short = None;
    let mut failures = 0;
    loop {
        let pause =
            tokio::time::sleep_until(end.min(tokio::time::Instant::now() + Duration::from_secs(1)));
        let last = tokio::select! {
            () = pause => tokio::time::Instant::now() >= end,
            stop = stops.next() => {
                if stop == Stop::Ended {
                    // There may only be seconds left, and the session has to
                    // go in them.
                    cut_short = Some("the capture was ended by the system before its time was up".into());
                    break;
                }
                true
            }
        };
        if last {
            // Let the server hand over what it is still holding.
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(1_300)) => {}
                _ = stops.next() => {}
            }
        }
        match profiler::read(queries, profile, scope, &name).await {
            Ok(read) => {
                failures = 0;
                let Some(document) = read.document else {
                    cut_short = Some(format!(
                        "the event session {name} was stopped or removed on the server, so the capture is not complete"
                    ));
                    break;
                };
                if let Some(ring) = profiler::read_ring(&document) {
                    buffer.ingest(&ring, read.dropped, false);
                }
            }
            Err(error) => {
                failures += 1;
                if failures >= 5 || last {
                    cut_short = Some(format!(
                        "the capture ended early: {}",
                        runner_error(error).body.message
                    ));
                    break;
                }
            }
        }
        if last {
            break;
        }
    }
    let mut not_removed = None;
    if let Some(plan) = &own
        && let Err(error) = profiler::remove(queries, profile, plan).await
    {
        not_removed = Some((
            plan.session_name.clone(),
            error.to_string(),
            plan.drop_sql.clone(),
        ));
    }
    let file = CaptureFile::new(
        profile.name.clone(),
        own.is_some().then(|| options.events.into()),
        if own.is_some() {
            options.filter()
        } else {
            ServerFilter::default()
        },
        0,
        buffer
            .events()
            .iter()
            .map(|event| (**event).clone())
            .collect::<Vec<ProfilerEvent>>(),
    )
    .with_counts(buffer.counts());
    Ok(Captured {
        file,
        cut_short,
        not_removed,
        others,
    })
}

fn runner_error(error: profiler::RunnerError) -> CliError {
    let mut cli = CliError::sql(error.to_string());
    if error.is_missing_permission() {
        cli.body.hint = Some(
            "a capture needs ALTER ANY EVENT SESSION and VIEW SERVER STATE (on Azure SQL Database: ALTER ANY DATABASE EVENT SESSION and VIEW DATABASE STATE)"
                .into(),
        );
    }
    cli
}

fn is_csv(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("csv"))
}

/// Statements by total time, as text and as JSON.
fn summary(file: &CaptureFile) -> (String, Value) {
    let groups = profiler::group_events(&file.events);
    let ms = |us: i64| us as f64 / 1_000.0;
    let mut text = format!("{} events from {}", file.events.len(), file.connection);
    if file.missed > 0 {
        text.push_str(&format!(
            ", {} overwritten by the server before they could be read",
            file.missed
        ));
    }
    if file.let_go > 0 {
        text.push_str(&format!(", {} older ones not kept", file.let_go));
    }
    if file.unreadable > 0 {
        text.push_str(&format!(", {} could not be read", file.unreadable));
    }
    text.push_str("\n\n    runs   burst    total ms      avg ms  statement\n");
    for group in groups.iter().take(50) {
        let statement: String = group.statement.chars().take(160).collect();
        text.push_str(&format!(
            "{:>8}{:>8}{:>12.1}{:>12.1}  {statement}\n",
            group.runs,
            group.longest_burst,
            ms(group.total_duration_us),
            ms(group.average_duration_us()),
        ));
    }
    if groups.len() > 50 {
        text.push_str(&format!("… and {} more\n", groups.len() - 50));
    }
    let list: Vec<Value> = groups
        .iter()
        .map(|group| {
            json!({
                "statement": group.statement,
                "runs": group.runs,
                "longest_burst": group.longest_burst,
                "total_ms": ms(group.total_duration_us),
                "average_ms": ms(group.average_duration_us()),
                "longest_ms": ms(group.max_duration_us),
                "cpu_ms": ms(group.total_cpu_us),
                "logical_reads": group.total_reads,
            })
        })
        .collect();
    let value = json!({
        "connection": file.connection,
        "events": file.events.len(),
        "missed": file.missed,
        "discarded": file.let_go,
        "unreadable": file.unreadable,
        "statements": list,
    });
    (text.trim_end().to_string(), value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creating_a_session_follows_the_write_rules() {
        assert!(may_create_session(true, false, false).is_ok());
        for (allow, production, select_only) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let error = may_create_session(allow, production, select_only).unwrap_err();
            assert_eq!(error.exit, ExitCode::PolicyRefused);
        }
    }

    #[tokio::test]
    async fn a_saved_capture_is_summarized() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("c.json");
        let events = (0..3)
            .map(|n| ProfilerEvent {
                id: n,
                text: format!("SELECT * FROM t WHERE id = {n}"),
                duration_us: Some(2_000),
                ..Default::default()
            })
            .collect();
        let file = CaptureFile::new("Shop".into(), None, ServerFilter::default(), 4, events);
        std::fs::write(&path, file.to_json()).unwrap();
        let Report { text, value, .. } = run(&ProfilerAction::Show {
            file: path.clone(),
            csv: false,
        })
        .await
        .unwrap();
        assert!(text.contains("SELECT * FROM t WHERE id = ?"), "{text}");
        assert!(text.contains("4 overwritten"));
        assert_eq!(value["statements"][0]["runs"], 3);
        assert_eq!(value["statements"][0]["total_ms"], 6.0);

        std::fs::write(&path, "{}").unwrap();
        let error = run(&ProfilerAction::Show {
            file: path,
            csv: false,
        })
        .await
        .err()
        .unwrap();
        assert_eq!(error.exit, ExitCode::Usage);
    }

    fn captured() -> Captured {
        let mut file = CaptureFile::new("Shop".into(), None, ServerFilter::default(), 1, vec![]);
        file.let_go = 2;
        file.unreadable = 3;
        Captured {
            file,
            cut_short: None,
            not_removed: None,
            others: Vec::new(),
        }
    }

    #[test]
    fn a_capture_says_everything_it_lacks() {
        let (text, value) = captured().summary();
        assert_eq!(value["missed"], 1);
        assert_eq!(value["discarded"], 2);
        assert_eq!(value["unreadable"], 3);
        assert_eq!(value["complete"], true);
        assert_eq!(value["session_removed"], true);
        assert!(text.contains("2 older ones not kept"), "{text}");
        assert!(text.contains("3 could not be read"), "{text}");
        assert!(captured().problem().is_none());
    }

    /// Both used to be a warning on an answer that said ok.
    #[test]
    fn a_session_left_behind_or_gone_is_an_error() {
        let mut refused = captured();
        refused.not_removed = Some(("S".into(), "permission denied".into(), "DROP it".into()));
        let error = refused.problem().unwrap();
        assert_eq!(error.exit, ExitCode::Error);
        assert!(error.body.message.contains("S is still on the server"));
        assert!(error.body.hint.unwrap().contains("DROP it"));
        assert_eq!(refused.summary().1["session_removed"], false);

        let mut gone = captured();
        gone.cut_short = Some("the event session S was removed".into());
        assert_eq!(gone.problem().unwrap().exit, ExitCode::Error);
        assert_eq!(gone.summary().1["complete"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ending_the_process_or_closing_its_window_is_noticed() {
        let mut stops = Stops::listen().unwrap();
        for (signal, expected) in [("-TERM", Stop::Ended), ("-HUP", Stop::Ended)] {
            let sent = std::process::Command::new("kill")
                .args([signal, &std::process::id().to_string()])
                .status()
                .unwrap();
            assert!(sent.success());
            let stop = tokio::time::timeout(Duration::from_secs(10), stops.next()).await;
            assert_eq!(stop.unwrap(), expected, "{signal}");
        }
    }
}
