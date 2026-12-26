//! The task that owns both sessions of one debug run.

use super::protocol::{self, RuntimeInfo, flag, rc, reason};
use super::*;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout};

/// Seconds the supervisor waits for the target before looking for commands,
/// so Stop is felt within about this long.
const POLL_SECS: i64 = 1;
const PING_EVERY: Duration = Duration::from_secs(15);
/// How long Stop waits for the program to end before closing the sessions.
const STOP_GRACE: Duration = Duration::from_secs(12);
/// Stops in units with nothing to show that one step may pass over.
const MAX_HIDDEN_STOPS: usize = 500;

pub(super) type Reply<T> = Pin<Box<dyn Future<Output = StudioResult<T>> + Send>>;

/// The two sessions, seen as calls. Tests script this.
pub(super) trait DebugPort: Send + 'static {
    /// A supervisor block answering in the `:res` bind.
    fn ask(&self, sql: &str, params: Vec<SqlParam>) -> Reply<String>;
    fn supervise(&self, sql: &str, params: Vec<SqlParam>) -> Reply<()>;
    fn target_ask(&self, sql: &str, params: Vec<SqlParam>) -> Reply<String>;
    fn target_do(&self, sql: &str) -> Reply<()>;
    /// Lines before the code in a trigger's stored source.
    fn trigger_header(&self, unit: &DebugUnit) -> Reply<usize>;
    /// Interrupt whatever the target is running.
    fn break_target(&self);
}

pub(super) struct OraclePort {
    target: Arc<OracleClient>,
    supervisor: Arc<OracleClient>,
    interrupt: OracleBreakHandle,
}

impl OraclePort {
    pub(super) async fn open(profile: &ConnectionProfile) -> StudioResult<Self> {
        // A statement timeout would end the run while the user is thinking.
        let mut profile = profile.clone();
        profile.statement_timeout_seconds = None;
        let target = Arc::new(open_client_manual_commit(&profile).await?);
        let supervisor = Arc::new(open_client_manual_commit(&profile).await?);
        let port = Self {
            interrupt: super::super::break_handle(&target),
            target,
            supervisor,
        };
        port.require_one_instance().await?;
        Ok(port)
    }

    /// Debug pipes do not cross RAC instances.
    async fn require_one_instance(&self) -> StudioResult<()> {
        const INSTANCE: &str = "BEGIN :res := SYS_CONTEXT('USERENV', 'INSTANCE'); END;";
        let here = self.target_ask(INSTANCE, Vec::new()).await?;
        let there = self.ask(INSTANCE, Vec::new()).await?;
        if here == there {
            return Ok(());
        }
        Err(StudioError::ConnectionMessage(keyed(
            "services.plsql_debug.different_instances",
            "The two debugging sessions landed on different RAC instances. Connect to one instance directly, for example with a service that runs on a single node.",
        )))
    }
}

fn ask(client: &Arc<OracleClient>, sql: &str, params: Vec<SqlParam>) -> Reply<String> {
    let (client, sql) = (Arc::clone(client), sql.to_string());
    Box::pin(async move {
        let (_, text) = execute_returning_text_on_client(&client, &sql, &params, "res").await?;
        Ok(text.unwrap_or_default())
    })
}

impl DebugPort for OraclePort {
    fn ask(&self, sql: &str, params: Vec<SqlParam>) -> Reply<String> {
        ask(&self.supervisor, sql, params)
    }

    fn supervise(&self, sql: &str, params: Vec<SqlParam>) -> Reply<()> {
        let (client, sql) = (Arc::clone(&self.supervisor), sql.to_string());
        Box::pin(async move {
            execute_params_on_client(&client, &sql, &params)
                .await
                .map(drop)
        })
    }

    fn target_ask(&self, sql: &str, params: Vec<SqlParam>) -> Reply<String> {
        ask(&self.target, sql, params)
    }

    fn target_do(&self, sql: &str) -> Reply<()> {
        let (client, sql) = (Arc::clone(&self.target), sql.to_string());
        Box::pin(async move { execute_params_on_client(&client, &sql, &[]).await.map(drop) })
    }

    fn trigger_header(&self, unit: &DebugUnit) -> Reply<usize> {
        let (client, unit) = (Arc::clone(&self.supervisor), unit.clone());
        Box::pin(async move {
            let rows = query_rows_on_client(
                &client,
                "SELECT text FROM all_source \
                  WHERE owner = :1 AND name = :2 AND type = 'TRIGGER' ORDER BY line",
                &[SqlParam::String(unit.owner), SqlParam::String(unit.name)],
            )
            .await?;
            let source: String = rows
                .first()
                .into_iter()
                .flat_map(|set| &set.rows)
                .map(|row| cell_text(row.first()))
                .collect();
            Ok(trigger_header_lines(&source))
        })
    }

    fn break_target(&self) {
        self.interrupt.break_execution();
    }
}

type RunHandle = tokio::task::JoinHandle<StudioResult<()>>;

enum Phase {
    /// The program is executing; the flags are what it was resumed with.
    Running,
    Paused,
}

pub(super) struct Session<P: DebugPort> {
    port: P,
    events: mpsc::UnboundedSender<DebugEvent>,
    inbox: mpsc::UnboundedReceiver<Command>,
    run: RunHandle,
    phase: Phase,
    stop_on_exception: bool,
    /// Oracle's numbers for the breakpoints that took.
    breakpoints: Vec<(Breakpoint, i64)>,
    /// Breakpoint changes made while running, applied at the next stop.
    waiting: Vec<Command>,
    flags: i64,
    hidden_stops: usize,
}

/// Why the main loop handed over.
enum Over {
    Ended(StudioResult<()>),
    /// The handle was dropped or Stop was pressed.
    Stop,
}

impl<P: DebugPort> Session<P> {
    pub(super) async fn open(
        port: P,
        launch: DebugLaunch,
        events: mpsc::UnboundedSender<DebugEvent>,
        inbox: mpsc::UnboundedReceiver<Command>,
    ) -> StudioResult<Self> {
        // Session-only settings: they let the calling block be stepped too.
        for setting in [
            "ALTER SESSION SET PLSQL_OPTIMIZE_LEVEL = 1",
            "ALTER SESSION SET PLSQL_DEBUG = TRUE",
        ] {
            if let Err(error) = port.target_do(setting).await {
                tracing::debug!(%error, setting, "PL/SQL debug session setting refused");
            }
        }
        // Tells at the end whether the program ended its transaction. It has
        // to come before debug mode, where every call waits for the supervisor.
        port.target_do(SAVEPOINT).await?;
        let id = port
            .target_ask(
                protocol::INITIALIZE,
                vec![SqlParam::I64(TARGET_TIMEOUT_SECS)],
            )
            .await
            .map_err(explain)?;
        port.supervise(
            protocol::ATTACH,
            vec![SqlParam::String(id), SqlParam::I64(POLL_SECS)],
        )
        .await
        .map_err(explain)?;
        let run = tokio::spawn(port.target_do(&runnable(&launch.program)));
        let mut session = Self {
            port,
            events,
            inbox,
            run,
            phase: Phase::Running,
            stop_on_exception: launch.stop_on_exception,
            breakpoints: Vec::new(),
            waiting: launch
                .breakpoints
                .into_iter()
                .map(Command::SetBreakpoint)
                .collect(),
            flags: 0,
            hidden_stops: 0,
        };
        session.flags = session.flags_for(if launch.stop_at_start {
            Step::Into
        } else {
            Step::Run
        });
        Ok(session)
    }

    fn emit(&self, event: DebugEvent) {
        // The window may be gone; the loop notices through the closed inbox.
        let _ = self.events.send(event);
    }

    fn flags_for(&self, step: Step) -> i64 {
        let flags = match step {
            Step::Run => 0,
            Step::Into => flag::ANY_CALL,
            // Leaving the routine counts as the next line.
            Step::Over => flag::NEXT_LINE | flag::ANY_RETURN,
            Step::Out => flag::ANY_RETURN,
        };
        if self.stop_on_exception {
            flags | flag::EXCEPTION
        } else {
            flags
        }
    }

    pub(super) async fn run(mut self) {
        self.emit(DebugEvent::Running);
        let outcome = self.drive().await;
        match outcome {
            Ok(Over::Ended(result)) => self.settle(result).await,
            Ok(Over::Stop) => self.stop_program().await,
            Err(error) => {
                self.port.break_target();
                let _ = timeout(STOP_GRACE, &mut self.run).await;
                let rolled_back = timeout(STOP_GRACE, self.roll_back()).await;
                self.emit(DebugEvent::Lost(match rolled_back {
                    Ok(Ok(_)) => error.message(),
                    Ok(Err(lost)) => session_lost(&lost),
                    Err(_) => still_stopping(),
                }));
            }
        }
    }

    /// Runs until the program ends or the user stops it.
    async fn drive(&mut self) -> StudioResult<Over> {
        loop {
            match self.phase {
                Phase::Running => {
                    if self.run.is_finished() {
                        return Ok(Over::Ended(self.take_result().await));
                    }
                    let info = self.poll().await?;
                    self.on_event(info).await?;
                    while let Ok(command) = self.inbox.try_recv() {
                        match command {
                            Command::Stop => return Ok(Over::Stop),
                            other => self.while_running(other),
                        }
                    }
                    if self.inbox.is_closed() {
                        return Ok(Over::Stop);
                    }
                }
                Phase::Paused => {
                    let command = tokio::select! {
                        command = self.inbox.recv() => command,
                        _ = tokio::time::sleep(PING_EVERY) => {
                            self.port.supervise(protocol::PING, Vec::new()).await?;
                            continue;
                        }
                    };
                    match command {
                        None | Some(Command::Stop) => return Ok(Over::Stop),
                        Some(command) => self.while_paused(command).await?,
                    }
                }
            }
        }
    }

    async fn take_result(&mut self) -> StudioResult<()> {
        match (&mut self.run).await {
            Ok(result) => result,
            Err(error) => Err(StudioError::Connection(error.to_string())),
        }
    }

    async fn poll(&self) -> StudioResult<RuntimeInfo> {
        let text = self.port.ask(&protocol::synchronize(), Vec::new()).await?;
        Ok(protocol::parse_runtime(&text))
    }

    async fn resume(&mut self, flags: i64) -> StudioResult<RuntimeInfo> {
        self.flags = flags;
        self.phase = Phase::Running;
        let text = self.port.ask(&protocol::resume(flags), Vec::new()).await?;
        Ok(protocol::parse_runtime(&text))
    }

    /// Handle one answer from the target, resuming past anything that is not
    /// a stop worth showing.
    async fn on_event(&mut self, mut info: RuntimeInfo) -> StudioResult<()> {
        loop {
            if info.rc == rc::TIMEOUT {
                return Ok(());
            }
            if info.rc != rc::SUCCESS {
                // The program may have ended between two calls.
                if timeout(Duration::from_secs(2), self.run_done())
                    .await
                    .is_ok()
                {
                    return Ok(());
                }
                return Err(StudioError::QueryExecutionMessage(keyed(
                    "services.plsql_debug.protocol_error",
                    "Oracle's debugger answered with an error. SQLLY stopped the program and rolled back its open changes.",
                )));
            }
            if info.terminated || matches!(info.reason, reason::EXIT | reason::KERNEL_EXIT) {
                // One call ended. A statement that fires triggers starts
                // more, so only the run itself says the program is over.
                return Ok(());
            }
            if info.reason == reason::INTERPRETER_STARTING {
                self.apply_waiting().await?;
                info = self.resume(self.flags).await?;
                continue;
            }
            let frames = self.frames().await?;
            let shown = frames.first().is_some_and(|frame| frame.line > 0);
            let entering =
                info.reason == reason::ENTER && self.flags & flag::ANY_CALL == flag::ANY_CALL;
            if (!shown || entering) && self.hidden_stops < MAX_HIDDEN_STOPS {
                self.hidden_stops += 1;
                info = self.resume(self.flags).await?;
                continue;
            }
            self.hidden_stops = 0;
            self.phase = Phase::Paused;
            self.apply_waiting().await?;
            self.emit(DebugEvent::Stopped(DebugStop {
                reason: match info.reason {
                    reason::BREAKPOINT => StopReason::Breakpoint,
                    reason::EXCEPTION => StopReason::Exception(info.error_code),
                    _ => StopReason::Step,
                },
                frames,
            }));
            return Ok(());
        }
    }

    async fn run_done(&self) {
        while !self.run.is_finished() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn frames(&self) -> StudioResult<Vec<DebugFrame>> {
        let text = self.port.ask(protocol::BACKTRACE, Vec::new()).await?;
        let mut frames = protocol::parse_backtrace(&text);
        for frame in &mut frames {
            if let Some(unit) = &frame.unit
                && unit.kind == DebugUnitKind::Trigger
                && frame.line > 0
            {
                frame.line += self.port.trigger_header(unit).await?;
            }
        }
        Ok(frames)
    }

    fn while_running(&mut self, command: Command) {
        match command {
            Command::SetBreakpoint(_) | Command::ClearBreakpoint(_) => self.waiting.push(command),
            Command::StopOnException(on) => self.stop_on_exception = on,
            Command::Assign { respond, .. } => {
                let _ = respond.send(Err(not_paused()));
            }
            // Dropping `respond` answers with no values.
            Command::Values { .. }
            | Command::Step(_)
            | Command::RunTo(_)
            | Command::Finish { .. }
            | Command::Stop => {}
        }
    }

    async fn while_paused(&mut self, command: Command) -> StudioResult<()> {
        match command {
            Command::Step(step) => {
                self.emit(DebugEvent::Running);
                let info = self.resume(self.flags_for(step)).await?;
                self.on_event(info).await?;
            }
            Command::SetBreakpoint(_) | Command::ClearBreakpoint(_) => {
                self.waiting.push(command);
                self.apply_waiting().await?;
            }
            Command::RunTo(breakpoint) => {
                self.waiting
                    .push(Command::SetBreakpoint(breakpoint.clone()));
                self.apply_waiting().await?;
                if self.breakpoints.iter().any(|(b, _)| *b == breakpoint) {
                    self.emit(DebugEvent::Running);
                    let info = self.resume(self.flags_for(Step::Run)).await?;
                    self.on_event(info).await?;
                }
            }
            Command::StopOnException(on) => self.stop_on_exception = on,
            Command::Values {
                frame,
                home,
                names,
                respond,
            } => {
                let mut values = Vec::with_capacity(names.len());
                for name in names {
                    values.push(self.value(frame, home.as_ref(), name).await?);
                }
                let _ = respond.send(values);
            }
            Command::Assign {
                frame,
                home,
                variable,
                value,
                respond,
            } => {
                let answer = self.assign(frame, home.as_ref(), &variable, &value).await;
                let _ = respond.send(match answer {
                    Ok(rc::SUCCESS) => Ok(()),
                    Ok(code) => Err(StudioError::QueryExecutionMessage(
                        keyed(
                            "services.plsql_debug.assign_refused",
                            "Oracle did not accept that value. Text needs quotes, and the type must match the variable.",
                        )
                        .with_arg("code", code.to_string()),
                    )),
                    Err(error) => Err(error),
                });
            }
            Command::Finish { .. } | Command::Stop => {}
        }
        Ok(())
    }

    async fn apply_waiting(&mut self) -> StudioResult<()> {
        for command in std::mem::take(&mut self.waiting) {
            match command {
                Command::SetBreakpoint(breakpoint) => {
                    if self.breakpoints.iter().any(|(b, _)| *b == breakpoint) {
                        continue;
                    }
                    let header = if breakpoint.unit.kind == DebugUnitKind::Trigger {
                        self.port.trigger_header(&breakpoint.unit).await?
                    } else {
                        0
                    };
                    let Some(line) = breakpoint.line.checked_sub(header).filter(|n| *n > 0) else {
                        self.emit(DebugEvent::Breakpoint(
                            breakpoint,
                            BreakpointStatus::NoCodeOnLine,
                        ));
                        continue;
                    };
                    let text = self
                        .port
                        .ask(
                            protocol::SET_BREAKPOINT,
                            vec![
                                SqlParam::I64(breakpoint.unit.kind.namespace()),
                                SqlParam::String(breakpoint.unit.owner.clone()),
                                SqlParam::String(breakpoint.unit.name.clone()),
                                SqlParam::I64(line as i64),
                            ],
                        )
                        .await?;
                    let mut fields = text.split(protocol::FIELD);
                    let mut next = || {
                        fields
                            .next()
                            .and_then(|t| t.trim().parse::<i64>().ok())
                            .unwrap_or(-1)
                    };
                    let status = match next() {
                        rc::SUCCESS => {
                            self.breakpoints.push((breakpoint.clone(), next()));
                            BreakpointStatus::Set
                        }
                        rc::ILLEGAL_LINE => BreakpointStatus::NoCodeOnLine,
                        rc::NO_DEBUG_INFO | rc::NO_SUCH_OBJECT => {
                            BreakpointStatus::NotCompiledForDebug
                        }
                        code => BreakpointStatus::Rejected(code),
                    };
                    self.emit(DebugEvent::Breakpoint(breakpoint, status));
                }
                Command::ClearBreakpoint(breakpoint) => {
                    if let Some(at) = self.breakpoints.iter().position(|(b, _)| *b == breakpoint) {
                        let (_, number) = self.breakpoints.remove(at);
                        self.port
                            .ask(protocol::DELETE_BREAKPOINT, vec![SqlParam::I64(number)])
                            .await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Read a variable: from the frame, or from its package when the frame
    /// does not know it.
    async fn value(
        &self,
        frame: i64,
        home: Option<&DebugUnit>,
        variable: VariableRef,
    ) -> StudioResult<DebugValue> {
        let places = match &variable.package {
            Some(unit) => vec![in_package(unit, &variable.name)],
            None => {
                let value = self.read(Home::Frame(frame), &variable.name).await?;
                if value != DebugValue::Unavailable {
                    return Ok(value);
                }
                protocol::package_variables(&variable.name, home)
            }
        };
        for place in places {
            let value = self.read(Home::Package(&place), &place.name).await?;
            if value != DebugValue::Unavailable {
                return Ok(value);
            }
        }
        Ok(DebugValue::Unavailable)
    }

    /// Assign to a variable, found the same way as [`Self::value`] finds it.
    /// Answers with Oracle's return code.
    async fn assign(
        &self,
        frame: i64,
        home: Option<&DebugUnit>,
        variable: &VariableRef,
        value: &str,
    ) -> StudioResult<i64> {
        let code = |text: String| text.trim().parse::<i64>().unwrap_or(-1);
        let mut last = rc::NO_SUCH_OBJECT;
        let places = match &variable.package {
            Some(unit) => vec![in_package(unit, &variable.name)],
            None => {
                let statement = SqlParam::String(format!("{} := {value};", variable.name));
                last = code(
                    self.port
                        .ask(protocol::SET_VALUE, vec![SqlParam::I64(frame), statement])
                        .await?,
                );
                if !rc::not_here(last) {
                    return Ok(last);
                }
                protocol::package_variables(&variable.name, home)
            }
        };
        for place in places {
            let statement = SqlParam::String(format!("{} := {value};", place.name));
            last = code(
                self.port
                    .ask(
                        protocol::SET_PACKAGE_VALUE,
                        package_binds(&place, statement),
                    )
                    .await?,
            );
            if !rc::not_here(last) {
                break;
            }
        }
        Ok(last)
    }

    async fn get(&self, home: Home<'_>, name: &str) -> StudioResult<String> {
        let name = SqlParam::String(name.to_string());
        let (sql, binds) = match home {
            Home::Frame(frame) => (protocol::GET_VALUE, vec![name, SqlParam::I64(frame)]),
            Home::Package(place) => (protocol::GET_PACKAGE_VALUE, package_binds(place, name)),
        };
        self.port.ask(sql, binds).await
    }

    async fn read(&self, home: Home<'_>, name: &str) -> StudioResult<DebugValue> {
        let text = self.get(home, name).await?;
        let mut fields = text.splitn(3, protocol::FIELD);
        let code = fields.next().and_then(|t| t.parse().ok()).unwrap_or(-1);
        let truncated = fields.next() == Some("1");
        Ok(match code {
            rc::SUCCESS => DebugValue::Text {
                text: fields.next().unwrap_or_default().to_string(),
                truncated,
            },
            rc::NULL_VALUE | rc::NULL_COLLECTION => DebugValue::Null,
            rc::INDEXED_TABLE => self.indexes(home, name).await?,
            code if rc::not_here(code) => DebugValue::Unavailable,
            code => DebugValue::Unreadable(code),
        })
    }

    async fn indexes(&self, home: Home<'_>, name: &str) -> StudioResult<DebugValue> {
        let bind = SqlParam::String(name.to_string());
        let (sql, binds) = match home {
            Home::Frame(frame) => (protocol::GET_INDEXES, vec![bind, SqlParam::I64(frame)]),
            Home::Package(place) => (protocol::GET_PACKAGE_INDEXES, package_binds(place, bind)),
        };
        let text = self.port.ask(sql, binds).await?;
        let mut numbers = text
            .split(protocol::FIELD)
            .map(|t| t.trim().parse::<i64>().unwrap_or(-1));
        // A collection that cannot be read must not look like an empty one.
        Ok(match (numbers.next(), numbers.next()) {
            (Some(rc::SUCCESS), Some(count)) => DebugValue::Collection {
                count,
                indexes: self.as_written(home, name, numbers.collect()).await?,
            },
            (code, _) => DebugValue::Unreadable(code.unwrap_or(-1)),
        })
    }

    /// Indexes as PL/SQL code writes them. Oracle lists a nested table's or
    /// varray's from 0, but reads its elements from 1. Empty when neither
    /// numbering can be confirmed, as with a collection of records.
    async fn as_written(
        &self,
        home: Home<'_>,
        name: &str,
        indexes: Vec<i64>,
    ) -> StudioResult<Vec<i64>> {
        let (Some(first), Some(last)) = (indexes.first(), indexes.last()) else {
            return Ok(indexes);
        };
        if *first < 0 {
            return Ok(indexes);
        }
        for (index, shift) in [(*first, 0), (*last + 1, 1)] {
            let text = self.get(home, &format!("{name}({index})")).await?;
            let code = text.split(protocol::FIELD).next().unwrap_or_default();
            if code.trim().parse().is_ok_and(rc::exists) {
                return Ok(indexes.into_iter().map(|n| n + shift).collect());
            }
        }
        Ok(Vec::new())
    }

    /// End the program: abort it at its stop, or interrupt it mid-run.
    async fn stop_program(mut self) {
        let deadline = Instant::now() + STOP_GRACE;
        let mut aborting = matches!(self.phase, Phase::Paused);
        if !aborting {
            self.port.break_target();
        }
        while !self.run.is_finished() && Instant::now() < deadline {
            // A handler can catch the abort and go on, so ask at every stop.
            let sql = if aborting {
                protocol::resume(flag::ABORT)
            } else {
                protocol::synchronize()
            };
            let Ok(text) = self.port.ask(&sql, Vec::new()).await else {
                break;
            };
            let info = protocol::parse_runtime(&text);
            aborting = info.rc == rc::SUCCESS && !info.terminated;
            if info.rc == rc::TIMEOUT {
                self.port.break_target();
            }
        }
        if timeout(Duration::from_secs(3), &mut self.run)
            .await
            .is_err()
        {
            // Closing both sessions makes Oracle roll back, but only once the
            // call it is in ends, so do not claim that it already has.
            self.port.break_target();
            self.emit(DebugEvent::Lost(still_stopping()));
            return;
        }
        let (output, output_complete) = self.leave_debug_mode().await;
        let rolled_back = self.roll_back().await;
        self.emit(DebugEvent::Ended {
            end: RunEnd::Stopped,
            output,
            output_complete,
        });
        self.emit(closed(rolled_back));
    }

    /// The target is still in debug mode after a run, so even `DEBUG_OFF`
    /// blocks until the supervisor lets it through.
    /// Answers with the program's output and whether that is all of it.
    async fn leave_debug_mode(&self) -> (Vec<String>, bool) {
        let off = self.port.target_do(protocol::DEBUG_OFF);
        tokio::pin!(off);
        let released = timeout(STOP_GRACE, async {
            loop {
                tokio::select! {
                    done = &mut off => return done.is_ok(),
                    answer = self.port.ask(&protocol::synchronize(), Vec::new()) => {
                        let starting = answer.is_ok_and(|text| {
                            let info = protocol::parse_runtime(&text);
                            info.rc == rc::SUCCESS && !info.terminated
                        });
                        if starting {
                            let _ = self.port.ask(&protocol::resume(0), Vec::new()).await;
                        }
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        if !released {
            return (Vec::new(), false);
        }
        let _ = self.port.supervise(protocol::DETACH, Vec::new()).await;
        self.output().await
    }

    /// An interrupt sent just as the program ended lands on the next call, so
    /// a cancelled rollback is tried again. Answers whether the program ended
    /// its transaction before this.
    async fn roll_back(&self) -> StudioResult<bool> {
        // ORA-01086: the savepoint went with the program's own transaction.
        let ended = self.past_interrupts(ROLLBACK_TO_START).await.is_err();
        self.past_interrupts("ROLLBACK").await.map(|()| ended)
    }

    async fn past_interrupts(&self, sql: &str) -> StudioResult<()> {
        const TRIES: usize = 3;
        let mut result = Ok(());
        for _ in 0..TRIES {
            result = self.port.target_do(sql).await;
            match &result {
                Err(error) if error.detail().contains("ORA-01013") => {}
                _ => break,
            }
        }
        result
    }

    async fn output(&self) -> (Vec<String>, bool) {
        const MAX_READS: usize = 2000;
        let (mut lines, mut whole) = (Vec::new(), true);
        for _ in 0..MAX_READS {
            let Ok(text) = self
                .port
                .target_ask(protocol::READ_OUTPUT, Vec::new())
                .await
            else {
                break;
            };
            let Some((more, body)) = text.split_once(protocol::FIELD) else {
                break;
            };
            for line in body.split_terminator(protocol::ROW) {
                match line.strip_suffix(protocol::CUT) {
                    Some(start) => {
                        whole = false;
                        lines.push(format!("{start}…"));
                    }
                    None => lines.push(line.to_string()),
                }
            }
            if more != "1" {
                return (lines, whole);
            }
        }
        (lines, false)
    }

    /// The program ended by itself.
    async fn settle(mut self, result: StudioResult<()>) {
        let (output, output_complete) = self.leave_debug_mode().await;
        if let Err(error) = result {
            let rolled_back = self.roll_back().await;
            let text = error.detail();
            self.emit(DebugEvent::Ended {
                end: RunEnd::Failed(text),
                output,
                output_complete,
            });
            self.emit(closed(rolled_back));
            return;
        }
        self.emit(DebugEvent::Ended {
            end: RunEnd::Completed,
            output,
            output_complete,
        });
        let commit = timeout(Duration::from_secs(DECISION_TIMEOUT_SECS), async {
            loop {
                match self.inbox.recv().await {
                    Some(Command::Finish { commit }) => return commit,
                    None | Some(Command::Stop) => return false,
                    Some(_) => {}
                }
            }
        })
        .await
        .unwrap_or(false);
        if !commit {
            let rolled_back = self.roll_back().await;
            return self.emit(closed(rolled_back));
        }
        match self.port.target_do("COMMIT").await {
            Ok(()) => self.emit(DebugEvent::Closed {
                committed: true,
                transaction_ended: false,
            }),
            // Oracle itself says that it rolled back.
            Err(error) if !error.detail().contains("ORA-02091") => {
                let error = error.detail();
                self.emit(DebugEvent::Lost(
                    keyed(
                        "services.plsql_debug.commit_unknown",
                        &format!("Oracle did not confirm the commit: {error}. The changes may or may not be saved, so check the data before you run this again."),
                    )
                    .with_arg("error", error),
                ));
            }
            Err(error) => self.emit(DebugEvent::Lost(error.message())),
        }
    }
}

const SAVEPOINT: &str = "SAVEPOINT sqlly_debug_start";
const ROLLBACK_TO_START: &str = "ROLLBACK TO SAVEPOINT sqlly_debug_start";

/// Where a variable is looked up.
#[derive(Clone, Copy)]
enum Home<'a> {
    Frame(i64),
    Package(&'a protocol::PackageVariable),
}

fn closed(rolled_back: StudioResult<bool>) -> DebugEvent {
    match rolled_back {
        Ok(transaction_ended) => DebugEvent::Closed {
            committed: false,
            transaction_ended,
        },
        Err(error) => DebugEvent::Lost(session_lost(&error)),
    }
}

fn session_lost(error: &StudioError) -> DisplayMessage {
    let error = error.detail();
    keyed(
        "services.plsql_debug.session_lost",
        &format!("SQLLY lost the program's session: {error} Oracle rolls back what the program had not committed."),
    )
    .with_arg("error", error)
}

fn still_stopping() -> DisplayMessage {
    keyed(
        "services.plsql_debug.still_stopping",
        "Oracle has not ended the program yet. SQLLY closed its sessions, and Oracle rolls the work back as soon as the current call finishes. Until then its locks stay in place.",
    )
}

fn not_paused() -> StudioError {
    StudioError::QueryExecutionMessage(keyed(
        "services.plsql_debug.not_paused",
        "The program is running. Variables can be changed only while it is stopped.",
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProgramKind {
    /// One block or one statement that waits for Commit or Roll Back.
    One,
    Several,
    /// DDL and anything else that may not wait.
    Other,
}

pub(super) fn program_kind(program: &str) -> ProgramKind {
    use sqlly_lang::seclex::{LexEngine, strip_leading_trivia};
    const STATEMENTS: [&str; 5] = ["CALL", "INSERT", "UPDATE", "DELETE", "MERGE"];
    if has_more_than_one_block(program) {
        return ProgramKind::Several;
    }
    let text = runnable(program);
    let mut code = strip_leading_trivia(&text, LexEngine::Oracle);
    while let Some((_, rest)) = code.strip_prefix("<<").and_then(|c| c.split_once(">>")) {
        code = strip_leading_trivia(rest, LexEngine::Oracle);
    }
    let end = code
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(code.len());
    let first = code[..end].to_ascii_uppercase();
    if matches!(first.as_str(), "BEGIN" | "DECLARE") {
        return ProgramKind::One;
    }
    if !STATEMENTS.contains(&first.as_str()) {
        return ProgramKind::Other;
    }
    if statements(program).len() > 1 {
        ProgramKind::Several
    } else {
        ProgramKind::One
    }
}

/// The statements of a program without a block, each without the `;` or the
/// `/` line that ends it.
fn statements(program: &str) -> Vec<(usize, usize)> {
    use sqlly_lang::seclex::{LexEngine, split_top_level, strip_leading_trivia};
    let mut found = Vec::new();
    for (from, to) in split_top_level(program, LexEngine::Oracle) {
        let (mut start, mut at) = (from, from);
        for line in program[from..to].split_inclusive('\n') {
            if line.trim() == "/" {
                found.push((start, at));
                start = at + line.len();
            }
            at += line.len();
        }
        found.push((start, to));
    }
    found.retain(|(from, to)| {
        !strip_leading_trivia(&program[*from..*to], LexEngine::Oracle)
            .trim()
            .is_empty()
    });
    found
}

/// The first anonymous block, with the labels in front of it.
fn block_span(program: &str) -> Option<(usize, usize)> {
    use sqlly_intel::query::oracle_plsql::{PlsqlUnitKind, parse_plsql_outline};
    let unit = parse_plsql_outline(program)
        .into_iter()
        .find(|unit| unit.kind == PlsqlUnitKind::AnonymousBlock)?;
    program.get(unit.start..unit.end)?;
    let mut start = unit.start;
    while let Some(at) = program[..start].rfind("<<")
        && let Some((name, between)) = program[at + 2..start].split_once(">>")
        && !name.contains('\n')
        && without_comments(between).trim().is_empty()
    {
        start = at;
    }
    Some((start, unit.end))
}

/// Whether text beside the first block would be left out of the run. Comments
/// and SQL*Plus settings do not count.
pub(super) fn has_more_than_one_block(program: &str) -> bool {
    const SETTINGS: [&str; 6] = ["SET", "PROMPT", "WHENEVER", "SHOW", "SPOOL", "REM"];
    let Some((start, end)) = block_span(program) else {
        return false;
    };
    let (before, after) = (&program[..start], &program[end..]);
    [before, after].into_iter().any(|text| {
        without_comments(text).lines().any(|line| {
            let line = line.trim().trim_matches([';', '/']).trim();
            let mut words = line.split_whitespace();
            let is = |word: Option<&str>, list: &[&str]| {
                word.is_some_and(|word| list.iter().any(|w| word.eq_ignore_ascii_case(w)))
            };
            let first = words.next();
            // `SET ROLE` and its like are SQL, not SQL*Plus.
            !line.is_empty()
                && (!is(first, &SETTINGS)
                    || is(
                        words.next(),
                        &["ROLE", "TRANSACTION", "CONSTRAINT", "CONSTRAINTS"],
                    )
                    // More on the line than the setting: `SET ECHO ON; DELETE …`.
                    || (line.contains(';') && !is(first, &["PROMPT", "REM"])))
        })
    })
}

fn without_comments(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    loop {
        let line = rest.find("--");
        let block = rest.find("/*");
        let (at, close) = match (line, block) {
            (Some(l), Some(b)) if b < l => (b, "*/"),
            (Some(l), _) => (l, "\n"),
            (None, Some(b)) => (b, "*/"),
            (None, None) => {
                out.push_str(rest);
                return out;
            }
        };
        out.push_str(&rest[..at]);
        // The line break itself stays, so lines do not run together.
        let end = rest[at..].find(close).map_or(rest.len(), |n| {
            at + n + if close == "*/" { close.len() } else { 0 }
        });
        rest = &rest[end..];
    }
}

/// The program as the driver takes it: a block without what surrounds it in a
/// script (`SET SERVEROUTPUT ON`, the final `/`), and plain SQL without its
/// `;`. Line numbers stay those of the text, because stops report them.
pub(super) fn runnable(program: &str) -> String {
    let Some((start, end)) = block_span(program).or_else(|| statements(program).first().copied())
    else {
        return String::new();
    };
    let mut out = "\n".repeat(program[..start].matches('\n').count());
    out.push_str(program[start..end].trim_end());
    out
}

fn in_package(unit: &DebugUnit, name: &str) -> protocol::PackageVariable {
    protocol::PackageVariable {
        owner: unit.owner.clone(),
        package: unit.name.clone(),
        namespace: unit.kind.namespace(),
        name: name.to_string(),
    }
}

fn package_binds(place: &protocol::PackageVariable, last: SqlParam) -> Vec<SqlParam> {
    vec![
        SqlParam::String(place.owner.clone()),
        SqlParam::String(place.package.clone()),
        SqlParam::I64(place.namespace),
        last,
    ]
}
