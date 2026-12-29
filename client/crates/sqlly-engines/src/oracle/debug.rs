//! A PL/SQL debugger over `DBMS_DEBUG`.
//!
//! Two ordinary sessions: the *target* runs the program, the *supervisor*
//! steers it. Both use the connection's own transport, so tunnels and NAT
//! work; the newer JDWP interface needs the database to dial the client.
//!
//! One task owns both sessions and keeps these promises:
//! - the target never waits forever: with no debugger it aborts itself after
//!   [`TARGET_TIMEOUT_SECS`], and the task pings only while someone is there;
//! - nothing is committed unless [`PlsqlDebugger::finish`] says so;
//! - dropping the handle stops the program and rolls back.

mod protocol;
mod session;

use super::{
    OracleBreakHandle, OracleClient, execute_params_on_client, execute_returning_text_on_client,
    open_client, open_client_manual_commit, query_rows_on_client,
};
use sqlly_core::{ConnectionProfile, DisplayMessage, SqlParam, StudioError, StudioResult};
use tokio::sync::{mpsc, oneshot};

/// How long the target waits for a silent debugger before aborting.
pub const TARGET_TIMEOUT_SECS: i64 = 60;
/// How long a finished run waits for Commit or Roll Back.
pub const DECISION_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DebugUnitKind {
    /// A standalone procedure or function, or a package specification.
    Program,
    PackageBody,
    Trigger,
}

impl DebugUnitKind {
    fn namespace(self) -> i64 {
        match self {
            Self::Program => 1,
            Self::PackageBody => 2,
            Self::Trigger => 3,
        }
    }
}

/// A stored unit, named as the dictionary stores it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DebugUnit {
    pub owner: String,
    pub name: String,
    pub kind: DebugUnitKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Breakpoint {
    pub unit: DebugUnit,
    /// From 1, as `ALL_SOURCE` numbers lines.
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakpointStatus {
    Set,
    /// The line holds no code Oracle can stop on.
    NoCodeOnLine,
    /// The unit was compiled without debug information, or cannot be seen.
    NotCompiledForDebug,
    Rejected(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugFrame {
    /// Position in Oracle's call stack; 1 is the outermost call.
    pub number: i64,
    /// `None` for the calling block and for units without debug information.
    pub unit: Option<DebugUnit>,
    pub line: usize,
    pub routine: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Breakpoint,
    Step,
    /// `ORA-` number of the exception being raised.
    Exception(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugStop {
    pub reason: StopReason,
    /// Innermost call first; a very deep stack is cut at its outer end.
    pub frames: Vec<DebugFrame>,
}

impl DebugStop {
    /// Outer calls that did not fit in Oracle's answer.
    pub fn outer_calls_not_shown(&self) -> i64 {
        self.frames
            .last()
            .map_or(0, |frame| (frame.number - 1).max(0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Run,
    Into,
    Over,
    Out,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugValue {
    Text {
        text: String,
        truncated: bool,
    },
    Null,
    /// A collection: how many elements and the first indexes.
    Collection {
        count: i64,
        indexes: Vec<i64>,
    },
    /// Not set up yet, out of scope, or optimised away.
    Unavailable,
    /// A record or object: read its fields by name.
    Unreadable(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    Completed,
    /// Oracle's error text.
    Failed(String),
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DebugEvent {
    Running,
    Stopped(DebugStop),
    Breakpoint(Breakpoint, BreakpointStatus),
    /// The program is over. A completed run waits for Commit or Roll Back;
    /// any other end has already been rolled back.
    Ended {
        end: RunEnd,
        output: Vec<String>,
        /// `false` when some output could not be read or was cut short.
        output_complete: bool,
    },
    /// Both sessions are closed.
    Closed {
        committed: bool,
        /// After a rollback: the program ended its transaction itself, with a
        /// COMMIT, a ROLLBACK or DDL, so earlier work may have been saved.
        /// Autonomous transactions leave no trace.
        transaction_ended: bool,
    },
    /// The debugger itself failed. The message says what is known about the
    /// program's work.
    Lost(DisplayMessage),
}

#[derive(Debug, Clone)]
pub struct DebugLaunch {
    /// The block (or one SQL statement) to run.
    pub program: String,
    pub breakpoints: Vec<Breakpoint>,
    /// Stop on the first line instead of running to a breakpoint.
    pub stop_at_start: bool,
    pub stop_on_exception: bool,
}

enum Command {
    Step(Step),
    SetBreakpoint(Breakpoint),
    ClearBreakpoint(Breakpoint),
    RunTo(Breakpoint),
    StopOnException(bool),
    Values {
        frame: i64,
        home: Option<DebugUnit>,
        names: Vec<VariableRef>,
        respond: oneshot::Sender<Vec<DebugValue>>,
    },
    Assign {
        frame: i64,
        home: Option<DebugUnit>,
        variable: VariableRef,
        value: String,
        respond: oneshot::Sender<StudioResult<()>>,
    },
    Stop,
    Finish {
        commit: bool,
    },
}

/// A variable to read, and the package it lives in when that is known. Any
/// other name is looked for in the frame, then in the package it may name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableRef {
    pub name: String,
    pub package: Option<DebugUnit>,
}

/// Handle on a running debug session. Dropping it stops the program.
#[derive(Debug)]
pub struct PlsqlDebugger {
    commands: mpsc::UnboundedSender<Command>,
}

fn keyed(key: &'static str, fallback: &str) -> DisplayMessage {
    DisplayMessage::new(key, fallback)
}

/// Why this connection may not be debugged on, if it may not. `production`
/// is the caller's resolved production flag; `confirmed` is the user's typed
/// confirmation for it.
pub fn debug_refusal(
    profile: &ConnectionProfile,
    production: bool,
    confirmed: bool,
) -> Option<StudioError> {
    if profile.require_approved_changes {
        return Some(StudioError::PermissionDeniedMessage(keyed(
            "shell.approved_changes.refusal",
            "This connection only accepts data changes through an approved change request.",
        )));
    }
    if profile.block_all_but_select || profile.enforce_read_only || profile.auto_wrap_rollback {
        return Some(StudioError::PermissionDeniedMessage(keyed(
            "services.plsql_debug.read_only_connection",
            "This connection is read-only, SELECT-only or always rolled back, so SQLLY will not run or recompile PL/SQL on it.",
        )));
    }
    if production && !confirmed {
        return Some(StudioError::PermissionDeniedMessage(keyed(
            "services.plsql_debug.production_connection",
            "This connection is marked as production. Debugging holds locks while you think, and recompiling affects everyone using the code.",
        )));
    }
    None
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// What a unit is recompiled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileFor {
    Debugging,
    /// Normal use, without debug information. `level` sets the optimization
    /// level back when debugging lowered it.
    Use {
        level: Option<i64>,
    },
}

/// The statement that compiles `unit` with (or again without) debug
/// information. Only a package's body is touched, so its dependents stay
/// valid, and the unit keeps its other compiler settings: without `REUSE
/// SETTINGS` Oracle would replace its conditional compilation flags and
/// optimization level with this session's. `program_type` is the dictionary's
/// type for a standalone unit.
pub fn compile_statement(unit: &DebugUnit, program_type: &str, compile: CompileFor) -> String {
    let name = format!("{}.{}", quoted(&unit.owner), quoted(&unit.name));
    // Reusing the settings also reuses the debug one, so it is turned off by name.
    let (debug, rest) = match compile {
        CompileFor::Debugging => (" DEBUG", "REUSE SETTINGS".to_string()),
        CompileFor::Use { level: None } => ("", "PLSQL_DEBUG=FALSE REUSE SETTINGS".to_string()),
        CompileFor::Use { level: Some(level) } => (
            "",
            format!("PLSQL_DEBUG=FALSE PLSQL_OPTIMIZE_LEVEL={level} REUSE SETTINGS"),
        ),
    };
    let statement = match (unit.kind, program_type) {
        (DebugUnitKind::PackageBody, "TYPE BODY") => {
            format!("ALTER TYPE {name} COMPILE{debug} BODY")
        }
        (DebugUnitKind::PackageBody, _) => format!("ALTER PACKAGE {name} COMPILE{debug} BODY"),
        (DebugUnitKind::Trigger, _) => format!("ALTER TRIGGER {name} COMPILE{debug}"),
        (DebugUnitKind::Program, "FUNCTION") => format!("ALTER FUNCTION {name} COMPILE{debug}"),
        (DebugUnitKind::Program, "PACKAGE") => {
            format!("ALTER PACKAGE {name} COMPILE{debug} SPECIFICATION")
        }
        (DebugUnitKind::Program, _) => format!("ALTER PROCEDURE {name} COMPILE{debug}"),
    };
    format!("{statement} {rest}")
}

fn unit_kind(program_type: &str) -> DebugUnitKind {
    match program_type {
        "PACKAGE BODY" | "TYPE BODY" => DebugUnitKind::PackageBody,
        "TRIGGER" => DebugUnitKind::Trigger,
        _ => DebugUnitKind::Program,
    }
}

/// A stored unit's source and whether it can be stepped through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugSource {
    pub unit: DebugUnit,
    /// `PROCEDURE`, `FUNCTION`, `PACKAGE BODY`, `TYPE BODY`, `TRIGGER`.
    pub program_type: String,
    pub text: String,
    pub compiled_for_debug: bool,
    pub valid: bool,
    /// `PLSQL_OPTIMIZE_LEVEL` it was compiled at.
    pub optimize_level: Option<i64>,
    /// Wrapped by its author: Oracle hides its code from the debugger.
    pub wrapped: bool,
}

impl DebugSource {
    /// Oracle takes breakpoints anywhere in a compound trigger, but stops only
    /// in its declarations, its first section and what that calls. In the
    /// sections after it only an exception stops (seen on 23.26).
    pub fn is_compound_trigger(&self) -> bool {
        self.unit.kind == DebugUnitKind::Trigger && trigger_code_start(&self.text).1
    }
}

/// Whether a unit's first stored line says `wrapped`.
fn is_wrapped(source: &str) -> bool {
    source
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .is_some_and(|word| word.eq_ignore_ascii_case("wrapped"))
}

/// Lines of a trigger's stored source before its code. Oracle numbers a
/// trigger's lines from `DECLARE`, `BEGIN` or `COMPOUND`, in breakpoints,
/// stops and error stacks alike; `ALL_SOURCE` numbers them from `TRIGGER`.
fn trigger_header_lines(source: &str) -> usize {
    trigger_code_start(source).0
}

/// The lines before a trigger's code, and whether it is a compound trigger.
fn trigger_code_start(source: &str) -> (usize, bool) {
    use sqlly_lang::seclex::{LexTarget, views};
    use sqlly_lang::sqlmodel::DatabaseType;
    let views = views(source, LexTarget::for_database(DatabaseType::Oracle));
    // Same length as the source, with comments and strings blanked.
    let code = &views.primary().shadow;
    let (mut depth, mut word_from) = (0i64, None);
    for (at, c) in code.char_indices().chain([(code.len(), ' ')]) {
        if c.is_alphanumeric() || matches!(c, '_' | '$' | '#') {
            word_from.get_or_insert(at);
            continue;
        }
        if let Some(from) = word_from.take()
            && depth == 0
            && ["DECLARE", "BEGIN", "COMPOUND", "CALL"]
                .iter()
                .any(|word| code[from..at].eq_ignore_ascii_case(word))
        {
            let compound = code[from..at].eq_ignore_ascii_case("COMPOUND");
            return (source[..from].matches('\n').count(), compound);
        }
        match c {
            // Quoted names read as `[…]` here.
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
    }
    (0, false)
}

fn cell_text(cell: Option<&sqlly_core::CellValue>) -> String {
    use sqlly_core::CellValue;
    match cell {
        Some(CellValue::String(text)) => text.clone(),
        Some(CellValue::I64(n)) => n.to_string(),
        Some(CellValue::F64(n)) => n.to_string(),
        Some(CellValue::Bool(b)) => b.to_string(),
        Some(CellValue::Null | CellValue::Bytes(_)) | None => String::new(),
    }
}

/// The name the connected database gives itself. In a pluggable database that
/// includes the pluggable one's name.
pub async fn database_name(profile: &ConnectionProfile) -> StudioResult<String> {
    let client = open_client(profile).await?;
    let rows = query_rows_on_client(
        &client,
        "SELECT SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || '/' || \
                SYS_CONTEXT('USERENV', 'DB_NAME') FROM dual",
        &[],
    )
    .await?;
    let row = rows.first().and_then(|set| set.rows.first());
    Ok(cell_text(row.and_then(|row| row.first())))
}

/// Every debuggable unit called `name`, bodies before specifications.
pub async fn load_debug_source(
    profile: &ConnectionProfile,
    owner: Option<&str>,
    name: &str,
) -> StudioResult<Vec<DebugSource>> {
    let client = open_client(profile).await?;
    let owner = owner.map_or(SqlParam::Null, |o| SqlParam::String(o.to_string()));
    let rows = query_rows_on_client(
        &client,
        "SELECT s.owner, s.name, s.type, s.text, \
                (SELECT MAX(p.plsql_debug) FROM all_plsql_object_settings p \
                  WHERE p.owner = s.owner AND p.name = s.name AND p.type = s.type), \
                (SELECT MAX(o.status) FROM all_objects o \
                  WHERE o.owner = s.owner AND o.object_name = s.name AND o.object_type = s.type), \
                (SELECT MAX(p.plsql_optimize_level) FROM all_plsql_object_settings p \
                  WHERE p.owner = s.owner AND p.name = s.name AND p.type = s.type) \
           FROM all_source s \
          WHERE s.owner = NVL(:1, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')) AND s.name = :2 \
            AND s.type IN ('PROCEDURE', 'FUNCTION', 'PACKAGE BODY', 'TYPE BODY', 'TRIGGER') \
          ORDER BY s.type, s.line",
        &[owner, SqlParam::String(name.to_string())],
    )
    .await?;
    let mut out: Vec<DebugSource> = Vec::new();
    for row in rows.first().map(|set| set.rows.as_slice()).unwrap_or(&[]) {
        let program_type = cell_text(row.get(2));
        if out.last().is_none_or(|s| s.program_type != program_type) {
            out.push(DebugSource {
                unit: DebugUnit {
                    owner: cell_text(row.first()),
                    name: cell_text(row.get(1)),
                    kind: unit_kind(&program_type),
                },
                program_type,
                text: String::new(),
                compiled_for_debug: cell_text(row.get(4)) == "TRUE",
                valid: cell_text(row.get(5)) == "VALID",
                optimize_level: cell_text(row.get(6)).parse().ok(),
                wrapped: is_wrapped(&cell_text(row.get(3))),
            });
        }
        if let Some(source) = out.last_mut() {
            source.text.push_str(&cell_text(row.get(3)));
        }
    }
    if out.is_empty() {
        return Err(StudioError::QueryExecutionMessage(keyed(
            "services.plsql_debug.source_not_found",
            "No procedure, function, package body, type body or trigger with that name is visible to you.",
        )));
    }
    Ok(out)
}

/// Compile units with or without debug information. Stops at the first error,
/// which also names the units already recompiled. Callers show the statements
/// first and check [`debug_refusal`].
pub async fn compile_units(
    profile: &ConnectionProfile,
    units: &[(DebugUnit, String)],
    compile: CompileFor,
) -> StudioResult<()> {
    let client = open_client(profile).await?;
    for (at, (unit, program_type)) in units.iter().enumerate() {
        if let Err(error) = compile_unit(&client, unit, program_type, compile).await {
            let done: Vec<String> = units[..at]
                .iter()
                .map(|(unit, _)| format!("{}.{}", unit.owner, unit.name))
                .collect();
            if done.is_empty() {
                return Err(error);
            }
            let (error, done) = (error.detail(), done.join(", "));
            return Err(StudioError::QueryExecutionMessage(
                keyed(
                    "services.plsql_debug.partly_compiled",
                    &format!("{error} Already recompiled: {done}."),
                )
                .with_arg("error", error)
                .with_arg("units", done),
            ));
        }
    }
    Ok(())
}

async fn compile_unit(
    client: &OracleClient,
    unit: &DebugUnit,
    program_type: &str,
    compile: CompileFor,
) -> StudioResult<()> {
    execute_params_on_client(client, &compile_statement(unit, program_type, compile), &[]).await?;
    let errors = query_rows_on_client(
            client,
            "SELECT line, position, text FROM all_errors \
              WHERE owner = :1 AND name = :2 AND type = :3 AND attribute = 'ERROR' ORDER BY sequence",
            &[
                SqlParam::String(unit.owner.clone()),
                SqlParam::String(unit.name.clone()),
                SqlParam::String(program_type.to_string()),
            ],
        )
        .await?;
    if let Some(row) = errors.first().and_then(|set| set.rows.first()) {
        return Err(StudioError::QueryExecution(format!(
            "{}.{} ({}:{}): {}",
            unit.owner,
            unit.name,
            cell_text(row.first()),
            cell_text(row.get(1)),
            cell_text(row.get(2)).trim()
        )));
    }
    Ok(())
}

/// The variables worth reading when `frame` is stopped in `source`: what is
/// in scope there, by name.
pub fn frame_variables(source: &DebugSource, line: usize) -> Vec<VariableRef> {
    use sqlly_intel::oracle::scope::{PlsqlVariableKind, plsql_variables_at};
    plsql_variables_at(&source.text, line)
        .into_iter()
        .map(|variable| VariableRef {
            package: (variable.kind == PlsqlVariableKind::Package).then(|| source.unit.clone()),
            name: variable.name,
        })
        .collect()
}

/// Why the debugger will not run this text, if it will not. DDL and the like
/// commit at once, whatever the user answers afterwards.
pub fn program_refusal(program: &str) -> Option<DisplayMessage> {
    match session::program_kind(program) {
        session::ProgramKind::One => None,
        session::ProgramKind::Several => Some(keyed(
            "services.plsql_debug.one_block",
            "The debugger runs one block at a time, and this text holds other statements too. Move them to another tab, then start again.",
        )),
        session::ProgramKind::Other => Some(keyed(
            "services.plsql_debug.not_debuggable",
            "The debugger runs a PL/SQL block, CALL, INSERT, UPDATE, DELETE or MERGE. Run anything else from the editor: DDL, for example, commits at once.",
        )),
    }
}

/// Turn a missing-privilege error into what to ask a DBA for.
fn explain(error: StudioError) -> StudioError {
    match &error {
        StudioError::QueryExecution(text) if text.contains("ORA-01031") => {
            StudioError::PermissionDeniedMessage(keyed(
                "services.plsql_debug.missing_privilege",
                "Oracle refused to debug (ORA-01031). Ask a DBA to run: GRANT DEBUG CONNECT SESSION TO your user. To debug code in another schema you also need DEBUG on that object.",
            ))
        }
        _ => error,
    }
}

impl PlsqlDebugger {
    /// Open both sessions, set the breakpoints and start the program. Events
    /// arrive on the returned channel until [`DebugEvent::Closed`] or
    /// [`DebugEvent::Lost`]. Callers check [`debug_refusal`] first.
    pub async fn start(
        profile: &ConnectionProfile,
        launch: DebugLaunch,
    ) -> StudioResult<(Self, mpsc::UnboundedReceiver<DebugEvent>)> {
        if let Some(refusal) = program_refusal(&launch.program) {
            return Err(StudioError::QueryExecutionMessage(refusal));
        }
        let (events, receiver) = mpsc::unbounded_channel();
        let (commands, inbox) = mpsc::unbounded_channel();
        let port = session::OraclePort::open(profile).await?;
        let session = session::Session::open(port, launch, events, inbox).await?;
        tokio::spawn(session.run());
        Ok((Self { commands }, receiver))
    }

    fn send(&self, command: Command) {
        // A closed channel means the session is over; its events said so.
        let _ = self.commands.send(command);
    }

    pub fn step(&self, step: Step) {
        self.send(Command::Step(step));
    }

    pub fn set_breakpoint(&self, breakpoint: Breakpoint) {
        self.send(Command::SetBreakpoint(breakpoint));
    }

    pub fn clear_breakpoint(&self, breakpoint: Breakpoint) {
        self.send(Command::ClearBreakpoint(breakpoint));
    }

    /// Run to `breakpoint`, which is set for this. Stays paused, with a
    /// [`DebugEvent::Breakpoint`] saying why, when it cannot be set.
    pub fn run_to(&self, breakpoint: Breakpoint) {
        self.send(Command::RunTo(breakpoint));
    }

    pub fn stop_on_exception(&self, on: bool) {
        self.send(Command::StopOnException(on));
    }

    /// Read variables in `frame`; empty when the program is not paused.
    pub async fn values(&self, frame: &DebugFrame, names: Vec<VariableRef>) -> Vec<DebugValue> {
        let (respond, answer) = oneshot::channel();
        self.send(Command::Values {
            frame: frame.number,
            home: frame.unit.clone(),
            names,
            respond,
        });
        answer.await.unwrap_or_default()
    }

    /// Assign to a variable. `value` is a PL/SQL expression, so text needs
    /// its quotes.
    pub async fn assign(
        &self,
        frame: &DebugFrame,
        variable: &VariableRef,
        value: &str,
    ) -> StudioResult<()> {
        let (respond, answer) = oneshot::channel();
        self.send(Command::Assign {
            frame: frame.number,
            home: frame.unit.clone(),
            variable: variable.clone(),
            value: value.trim().trim_end_matches(';').to_string(),
            respond,
        });
        answer.await.unwrap_or(Err(StudioError::QueryCancelled))
    }

    /// Stop the program and roll back.
    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    /// Commit or roll back a completed run and close both sessions.
    pub fn finish(&self, commit: bool) {
        self.send(Command::Finish { commit });
    }
}

#[cfg(test)]
mod tests;
