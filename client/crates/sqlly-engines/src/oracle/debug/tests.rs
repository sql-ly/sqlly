use super::protocol::{flag, parse_backtrace, parse_runtime};
use super::session::{DebugPort, Reply, Session, runnable};
use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// One scripted answer to `SYNCHRONIZE` or `CONTINUE`.
enum Answer {
    Info(&'static str),
    /// The program ends with this result.
    End(Result<(), &'static str>),
}

#[derive(Default)]
struct Script {
    answers: VecDeque<Answer>,
    log: Vec<String>,
    finish: Option<oneshot::Sender<StudioResult<()>>>,
    started: Option<oneshot::Receiver<StudioResult<()>>>,
    /// Oracle ignores interrupts, as it does during a server-side sleep.
    deaf: bool,
    /// How many rollbacks a late interrupt cancels.
    cancelled_rollbacks: usize,
    /// What Oracle answers to `COMMIT`.
    commit_error: Option<&'static str>,
    /// What `DBMS_OUTPUT` answers, when not the usual three lines.
    output: Option<&'static str>,
    /// The program committed, rolled back or ran DDL.
    ended_transaction: bool,
    /// The run stops in a trigger instead of a package.
    in_trigger: bool,
}

const ROLLED_BACK: DebugEvent = DebugEvent::Closed {
    committed: false,
    transaction_ended: false,
};
const COMMITTED: DebugEvent = DebugEvent::Closed {
    committed: true,
    transaction_ended: false,
};

#[derive(Clone)]
struct FakePort(Arc<Mutex<Script>>);

const STARTING: &str = "0\u{1f}2\u{1f}\u{1f}0\u{1f}";
const AT_BREAKPOINT: &str = "0\u{1f}3\u{1f}18\u{1f}\u{1f}0";
const STEPPED: &str = "0\u{1f}9\u{1f}19\u{1f}\u{1f}0";
const RAISED: &str = "0\u{1f}11\u{1f}21\u{1f}\u{1f}1403";
const BUSY: &str = "31\u{1f}\u{1f}\u{1f}\u{1f}";
const OVER: &str = "0\u{1f}25\u{1f}\u{1f}1\u{1f}";

impl FakePort {
    fn new(answers: Vec<Answer>) -> Self {
        let (finish, started) = oneshot::channel();
        Self(Arc::new(Mutex::new(Script {
            answers: answers.into(),
            log: Vec::new(),
            finish: Some(finish),
            started: Some(started),
            ..Script::default()
        })))
    }

    fn log(&self) -> Vec<String> {
        self.0.lock().unwrap().log.clone()
    }

    fn end(script: &mut Script, result: StudioResult<()>) {
        if let Some(finish) = script.finish.take() {
            let _ = finish.send(result);
        }
    }
}

impl DebugPort for FakePort {
    fn ask(&self, sql: &str, params: Vec<SqlParam>) -> Reply<String> {
        let mut script = self.0.lock().unwrap();
        let answer = if sql.contains("SYNCHRONIZE") || sql.contains("CONTINUE(") {
            if sql.contains(&flag::ABORT.to_string()) {
                script.log.push("abort".into());
                FakePort::end(
                    &mut script,
                    Err(StudioError::QueryExecution("ORA-06543".into())),
                );
                OVER.to_string()
            } else {
                if let Some(at) = sql.find("CONTINUE(r, ") {
                    let flags: String = sql[at + 12..]
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect();
                    script.log.push(format!("continue {flags}"));
                }
                match script.answers.pop_front() {
                    Some(Answer::Info(text)) => text.to_string(),
                    Some(Answer::End(result)) => {
                        FakePort::end(
                            &mut script,
                            result.map_err(|t| StudioError::QueryExecution(t.into())),
                        );
                        OVER.to_string()
                    }
                    None => BUSY.to_string(),
                }
            }
        } else if sql.contains("PRINT_BACKTRACE") && script.in_trigger {
            "2\u{1f}APP\u{1f}TRG\u{1f}4\u{1f}3\u{1f}\u{1e}1\u{1f}\u{1f}\u{1f}1\u{1f}\u{1f}\u{1e}"
                .to_string()
        } else if sql.contains("PRINT_BACKTRACE") {
            "2\u{1f}APP\u{1f}PKG\u{1f}18\u{1f}2\u{1f}OUTER_P\u{1e}1\u{1f}\u{1f}\u{1f}1\u{1f}\u{1f}\u{1e}"
                .to_string()
        } else if sql.contains("SET_BREAKPOINT") {
            let line = params.last().cloned();
            script.log.push(format!("breakpoint {line:?}"));
            if line == Some(SqlParam::I64(999)) {
                "12\u{1f}0".to_string()
            } else {
                "0\u{1f}7".to_string()
            }
        } else if sql.contains("GET_VALUE") && sql.contains("p.namespace") {
            // Oracle knows the package variable only by package, namespace
            // and bare name.
            if params == package_variable("g_posted") {
                "0\u{1f}0\u{1f}5".to_string()
            } else if params == package_variable("t") {
                "18\u{1f}0\u{1f}".to_string()
            } else if params == package_variable("t(5)") {
                "0\u{1f}0\u{1f}50".to_string()
            } else if params.get(1) == Some(&SqlParam::String("PKG".into())) {
                "3\u{1f}0\u{1f}".to_string()
            } else {
                "16\u{1f}0\u{1f}".to_string()
            }
        } else if sql.contains("SET_VALUE") && sql.contains("p.namespace") {
            script.log.push(format!("set {params:?}"));
            if params == package_variable("g_posted := 9;") {
                "0".to_string()
            } else if params.get(1) == Some(&SqlParam::String("PKG".into())) {
                "3".to_string()
            } else {
                "16".to_string()
            }
        } else if sql.contains("SET_VALUE") && format!("{params:?}").contains("g_posted") {
            "3".to_string()
        } else if sql.contains("GET_VALUE") {
            match params.first() {
                // Elements 1 and 3 of a nested table, which Oracle lists as 0 and 2.
                Some(SqlParam::String(name)) if name == "l_nested" => "18\u{1f}0\u{1f}".into(),
                Some(SqlParam::String(name))
                    if name == "l_nested(0)"
                        || name == "pkg.t"
                        || name.starts_with("l_records(") =>
                {
                    "3\u{1f}0\u{1f}".into()
                }
                Some(SqlParam::String(name)) if name == "l_records" => "18\u{1f}0\u{1f}".into(),
                Some(SqlParam::String(name)) if name == "l_null" => "32\u{1f}0\u{1f}".into(),
                Some(SqlParam::String(name)) if name == "l_tab" || name == "l_broken" => {
                    "18\u{1f}0\u{1f}".into()
                }
                Some(SqlParam::String(name)) if name == "gone" || name.contains("g_posted") => {
                    "3\u{1f}0\u{1f}".into()
                }
                _ => "0\u{1f}0\u{1f}42".to_string(),
            }
        } else if sql.contains("GET_INDEXES") && sql.contains("p.namespace") {
            assert!(sql.contains("GET_INDEXES(:4, NULL, p, e)"), "{sql}");
            assert_eq!(params, package_variable("t"));
            "0\u{1f}2\u{1f}5\u{1f}9".to_string()
        } else if sql.contains("GET_INDEXES") {
            match params.first() {
                Some(SqlParam::String(name)) if name == "l_nested" || name == "l_records" => {
                    "0\u{1f}2\u{1f}0\u{1f}2".to_string()
                }
                Some(SqlParam::String(name)) if name == "l_broken" => "29\u{1f}".to_string(),
                _ => "0\u{1f}2\u{1f}1\u{1f}5".to_string(),
            }
        } else {
            "0".to_string()
        };
        let busy = answer == BUSY;
        Box::pin(async move {
            if busy {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Ok(answer)
        })
    }

    fn supervise(&self, _: &str, _: Vec<SqlParam>) -> Reply<()> {
        Box::pin(async { Ok(()) })
    }

    fn target_ask(&self, sql: &str, _: Vec<SqlParam>) -> Reply<String> {
        let output = self.0.lock().unwrap().output;
        let text = if sql.contains("GET_LINE") {
            output.unwrap_or("0\u{1f}hello\u{1e}\u{1e}bye\u{1e}")
        } else {
            "debug-id"
        };
        Box::pin(async move { Ok(text.to_string()) })
    }

    fn target_do(&self, sql: &str) -> Reply<()> {
        let mut script = self.0.lock().unwrap();
        script.log.push(sql.to_string());
        if sql == "ROLLBACK" && script.cancelled_rollbacks > 0 {
            script.cancelled_rollbacks -= 1;
            return Box::pin(async { Err(StudioError::QueryExecution("ORA-01013".into())) });
        }
        if sql.starts_with("ROLLBACK TO") && script.ended_transaction {
            return Box::pin(async { Err(StudioError::QueryExecution("ORA-01086".into())) });
        }
        if sql == "COMMIT"
            && let Some(error) = script.commit_error
        {
            return Box::pin(async move { Err(StudioError::QueryExecution(error.into())) });
        }
        if sql.starts_with("BEGIN app") {
            let started = script.started.take().expect("one run");
            return Box::pin(async move { started.await.expect("the script ends the run") });
        }
        Box::pin(async { Ok(()) })
    }

    fn trigger_header(&self, _: &DebugUnit) -> Reply<usize> {
        Box::pin(async { Ok(5) })
    }

    fn break_target(&self) {
        let mut script = self.0.lock().unwrap();
        script.log.push("break".into());
        if script.deaf {
            return;
        }
        FakePort::end(
            &mut script,
            Err(StudioError::QueryExecution("ORA-01013".into())),
        );
    }
}

fn variable(name: &str) -> VariableRef {
    VariableRef {
        name: name.into(),
        package: None,
    }
}

/// Binds that reach `APP.PKG`'s specification.
fn package_variable(last: &str) -> Vec<SqlParam> {
    vec![
        SqlParam::String("APP".into()),
        SqlParam::String("PKG".into()),
        SqlParam::I64(1),
        SqlParam::String(last.into()),
    ]
}

fn line(line: usize) -> Breakpoint {
    Breakpoint {
        unit: DebugUnit {
            owner: "APP".into(),
            name: "PKG".into(),
            kind: DebugUnitKind::PackageBody,
        },
        line,
    }
}

async fn start(
    answers: Vec<Answer>,
    breakpoints: Vec<Breakpoint>,
) -> (FakePort, PlsqlDebugger, mpsc::UnboundedReceiver<DebugEvent>) {
    let port = FakePort::new(answers);
    let (events, receiver) = mpsc::unbounded_channel();
    let (commands, inbox) = mpsc::unbounded_channel();
    let launch = DebugLaunch {
        program: "BEGIN app.pkg.outer_p(3); END;".into(),
        breakpoints,
        stop_at_start: false,
        stop_on_exception: true,
    };
    let session = Session::open(port.clone(), launch, events, inbox)
        .await
        .unwrap();
    tokio::spawn(session.run());
    (port, PlsqlDebugger { commands }, receiver)
}

async fn rest(events: &mut mpsc::UnboundedReceiver<DebugEvent>) -> Vec<DebugEvent> {
    let mut out = Vec::new();
    while let Some(event) = events.recv().await {
        out.push(event);
    }
    out
}

async fn next_stop(events: &mut mpsc::UnboundedReceiver<DebugEvent>) -> DebugStop {
    loop {
        match events.recv().await.expect("a stop") {
            DebugEvent::Stopped(stop) => return stop,
            DebugEvent::Lost(error) => panic!("{error:?}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn stops_steps_reads_and_commits_only_when_told() {
    let (port, debugger, mut events) = start(
        vec![
            Answer::Info(STARTING),
            Answer::Info(AT_BREAKPOINT),
            Answer::Info(STEPPED),
            Answer::End(Ok(())),
        ],
        vec![line(18), line(999)],
    )
    .await;
    let stop = next_stop(&mut events).await;
    assert_eq!(stop.reason, StopReason::Breakpoint);
    assert_eq!(stop.frames[0].routine, "OUTER_P");
    assert_eq!(stop.frames[1].unit, None);
    let names = ["l_total", "l_null", "l_tab", "gone"].map(variable);
    let values = debugger.values(&stop.frames[0], names.to_vec()).await;
    assert_eq!(
        values[0],
        DebugValue::Text {
            text: "42".into(),
            truncated: false
        }
    );
    assert_eq!(values[1], DebugValue::Null);
    assert_eq!(
        values[2],
        DebugValue::Collection {
            count: 2,
            indexes: vec![1, 5]
        }
    );
    assert_eq!(values[3], DebugValue::Unavailable);
    debugger
        .assign(&stop.frames[0], &variable("l_total"), "7;")
        .await
        .unwrap();
    debugger.step(Step::Over);
    assert_eq!(next_stop(&mut events).await.reason, StopReason::Step);
    debugger.step(Step::Run);
    loop {
        match events.recv().await.unwrap() {
            DebugEvent::Ended {
                end,
                output,
                output_complete,
            } => {
                assert_eq!(end, RunEnd::Completed);
                assert!(output_complete);
                assert_eq!(output, ["hello", "", "bye"]);
                break;
            }
            DebugEvent::Running => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(!port.log().iter().any(|l| l == "COMMIT" || l == "ROLLBACK"));
    debugger.finish(true);
    assert_eq!(rest(&mut events).await, [COMMITTED]);
    let log = port.log();
    assert_eq!(log.last().unwrap(), "COMMIT");
    // Over also stops on return; every resume keeps the exception flag.
    assert!(log.contains(&format!("continue {}", 32 | 512 | 2)));
}

#[tokio::test]
async fn a_breakpoint_on_an_empty_line_is_reported() {
    let (_port, debugger, mut events) = start(
        vec![Answer::Info(STARTING), Answer::Info(AT_BREAKPOINT)],
        vec![line(999)],
    )
    .await;
    assert_eq!(events.recv().await, Some(DebugEvent::Running));
    assert_eq!(
        events.recv().await,
        Some(DebugEvent::Breakpoint(
            line(999),
            BreakpointStatus::NoCodeOnLine
        ))
    );
    drop(debugger);
}

#[tokio::test]
async fn dropping_the_handle_aborts_and_rolls_back() {
    let (port, debugger, mut events) = start(
        vec![Answer::Info(STARTING), Answer::Info(AT_BREAKPOINT)],
        vec![line(18)],
    )
    .await;
    next_stop(&mut events).await;
    drop(debugger);
    let last = rest(&mut events).await;
    assert_eq!(last.last(), Some(&ROLLED_BACK));
    let log = port.log();
    assert!(log.contains(&"abort".to_string()));
    assert_eq!(log.last().unwrap(), "ROLLBACK");
    assert!(!log.contains(&"COMMIT".to_string()));
}

#[tokio::test]
async fn stop_interrupts_a_program_that_never_pauses() {
    let (port, debugger, mut events) = start(vec![Answer::Info(STARTING)], Vec::new()).await;
    assert_eq!(events.recv().await, Some(DebugEvent::Running));
    debugger.stop();
    let last = rest(&mut events).await;
    assert!(matches!(
        last[0],
        DebugEvent::Ended {
            end: RunEnd::Stopped,
            ..
        }
    ));
    assert_eq!(last.last(), Some(&ROLLED_BACK));
    assert!(port.log().contains(&"break".to_string()));
    assert_eq!(port.log().last().unwrap(), "ROLLBACK");
}

#[tokio::test]
async fn a_rollback_hit_by_a_late_interrupt_is_tried_again() {
    let (port, debugger, mut events) = start(vec![Answer::Info(STARTING)], Vec::new()).await;
    port.0.lock().unwrap().cancelled_rollbacks = 1;
    assert_eq!(events.recv().await, Some(DebugEvent::Running));
    debugger.stop();
    let last = rest(&mut events).await;
    assert_eq!(last.last(), Some(&ROLLED_BACK));
    let rollbacks = port.log().iter().filter(|l| *l == "ROLLBACK").count();
    assert_eq!(rollbacks, 2);
}

#[tokio::test]
async fn a_program_oracle_will_not_end_is_never_reported_as_rolled_back() {
    let (port, debugger, mut events) = start(vec![Answer::Info(STARTING)], Vec::new()).await;
    port.0.lock().unwrap().deaf = true;
    assert_eq!(events.recv().await, Some(DebugEvent::Running));
    tokio::time::pause();
    debugger.stop();
    let last = rest(&mut events).await;
    assert!(matches!(
        last.as_slice(),
        [DebugEvent::Lost(message)] if message.key() == Some("services.plsql_debug.still_stopping")
    ));
}

#[tokio::test]
async fn a_failed_run_shows_the_exception_and_rolls_back() {
    let (port, debugger, mut events) = start(
        vec![
            Answer::Info(STARTING),
            Answer::Info(RAISED),
            Answer::End(Err("ORA-01403: no data found")),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(
        next_stop(&mut events).await.reason,
        StopReason::Exception(1403)
    );
    debugger.step(Step::Run);
    let last = rest(&mut events).await;
    assert!(last.iter().any(|event| matches!(
        event,
        DebugEvent::Ended { end: RunEnd::Failed(text), .. } if text.contains("ORA-01403")
    )));
    assert_eq!(port.log().last().unwrap(), "ROLLBACK");
}

#[tokio::test]
async fn a_debugger_error_stops_and_rolls_back() {
    let (port, _debugger, mut events) = start(
        vec![
            Answer::Info(STARTING),
            Answer::Info("29\u{1f}\u{1f}\u{1f}\u{1f}"),
        ],
        Vec::new(),
    )
    .await;
    let last = rest(&mut events).await;
    assert!(matches!(last.last(), Some(DebugEvent::Lost(_))));
    assert_eq!(port.log().last().unwrap(), "ROLLBACK");
}

#[test]
fn an_unreadable_answer_is_never_success() {
    assert_eq!(parse_runtime("").rc, -1);
    assert_eq!(parse_runtime("garbage").rc, -1);
    assert!(parse_backtrace("").is_empty());
}

#[test]
fn protected_connections_are_refused() {
    let profile = ConnectionProfile {
        block_all_but_select: false,
        enforce_read_only: false,
        auto_wrap_rollback: false,
        ..ConnectionProfile::sql_login(
            "demo",
            "localhost",
            "app",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "pw".into(),
            },
        )
    };
    assert!(debug_refusal(&profile, false, false).is_none());
    assert!(debug_refusal(&profile, true, false).is_some());
    assert!(debug_refusal(&profile, true, true).is_none());
    // Confirming production never unlocks a read-only connection.
    type Protect = fn(&mut ConnectionProfile);
    let protections: [Protect; 4] = [
        |p| p.block_all_but_select = true,
        |p| p.enforce_read_only = true,
        |p| p.auto_wrap_rollback = true,
        |p| p.require_approved_changes = true,
    ];
    for protect in protections {
        let mut protected = profile.clone();
        protect(&mut protected);
        assert!(debug_refusal(&protected, false, false).is_some());
        assert!(debug_refusal(&protected, true, true).is_some());
    }
}

#[test]
fn compiling_a_package_touches_only_its_body() {
    let unit = line(1).unit;
    assert_eq!(
        compile_statement(&unit, "PACKAGE BODY", CompileFor::Debugging),
        "ALTER PACKAGE \"APP\".\"PKG\" COMPILE DEBUG BODY REUSE SETTINGS"
    );
    assert_eq!(
        compile_statement(&unit, "PACKAGE BODY", CompileFor::Use { level: None }),
        "ALTER PACKAGE \"APP\".\"PKG\" COMPILE BODY PLSQL_DEBUG=FALSE REUSE SETTINGS"
    );
    assert_eq!(
        compile_statement(&unit, "PACKAGE BODY", CompileFor::Use { level: Some(2) }),
        "ALTER PACKAGE \"APP\".\"PKG\" COMPILE BODY PLSQL_DEBUG=FALSE PLSQL_OPTIMIZE_LEVEL=2 REUSE SETTINGS"
    );
    let odd = DebugUnit {
        owner: "A\"B".into(),
        name: "F".into(),
        kind: DebugUnitKind::Program,
    };
    assert_eq!(
        compile_statement(&odd, "FUNCTION", CompileFor::Debugging),
        "ALTER FUNCTION \"A\"\"B\".\"F\" COMPILE DEBUG REUSE SETTINGS"
    );
}

#[test]
fn programs_are_sent_as_the_driver_takes_them() {
    assert_eq!(runnable("BEGIN NULL; END;\n/\n"), "BEGIN NULL; END;");
    // A generated test harness: the lines before the block stay counted.
    assert_eq!(
        runnable(
            "-- harness\nSET SERVEROUTPUT ON;\n\nDECLARE\n  a NUMBER;\nBEGIN\n  NULL;\nEND;\n/"
        ),
        "\n\n\nDECLARE\n  a NUMBER;\nBEGIN\n  NULL;\nEND;"
    );
    // `END outer` needs its label.
    assert_eq!(
        runnable("SET SERVEROUTPUT ON\n<<outer>> -- why\nBEGIN NULL; END outer;\n/"),
        "\n<<outer>> -- why\nBEGIN NULL; END outer;"
    );
    assert_eq!(runnable("UPDATE t SET a = 1;"), "UPDATE t SET a = 1");
    assert_eq!(
        runnable("DECLARE a NUMBER; BEGIN a := 4 / 2; END;"),
        "DECLARE a NUMBER; BEGIN a := 4 / 2; END;"
    );
}

#[tokio::test]
async fn a_watch_reaches_package_variables_however_they_are_written() {
    let (_, debugger, mut events) = start(vec![Answer::Info(AT_BREAKPOINT)], vec![line(18)]).await;
    let stop = next_stop(&mut events).await;
    let names = [
        "g_posted",
        "pkg.g_posted",
        "app.pkg.g_posted",
        "\"PKG\".g_posted",
        "other.g_posted",
        "\"pkg\".g_posted",
    ]
    .map(variable);
    let values = debugger.values(&stop.frames[0], names.to_vec()).await;
    let five = DebugValue::Text {
        text: "5".into(),
        truncated: false,
    };
    assert_eq!(
        values[..4],
        [five.clone(), five.clone(), five.clone(), five]
    );
    assert_eq!(
        values[4..],
        [DebugValue::Unavailable, DebugValue::Unavailable]
    );
    for name in ["g_posted", "pkg.g_posted", "app.pkg.g_posted"] {
        debugger
            .assign(&stop.frames[0], &variable(name), "9;")
            .await
            .unwrap();
    }
    assert!(
        debugger
            .assign(&stop.frames[0], &variable("other.g_posted"), "9")
            .await
            .is_err()
    );
}

#[test]
fn package_binds_are_numbered_as_they_appear() {
    for sql in [protocol::GET_PACKAGE_VALUE, protocol::SET_PACKAGE_VALUE] {
        let at: Vec<_> = [":1", ":2", ":3", ":4"]
            .iter()
            .map(|bind| sql.find(bind).unwrap())
            .collect();
        assert!(at.is_sorted(), "{sql}");
    }
}

/// Runs to the Commit or Roll Back question with this script.
async fn finished(
    set: impl FnOnce(&mut Script),
) -> (
    Vec<String>,
    bool,
    PlsqlDebugger,
    mpsc::UnboundedReceiver<DebugEvent>,
) {
    let (port, debugger, mut events) = start(
        vec![
            Answer::Info(STARTING),
            Answer::Info(AT_BREAKPOINT),
            Answer::End(Ok(())),
        ],
        vec![line(18)],
    )
    .await;
    next_stop(&mut events).await;
    set(&mut port.0.lock().unwrap());
    debugger.step(Step::Run);
    loop {
        if let DebugEvent::Ended {
            output,
            output_complete,
            ..
        } = events.recv().await.unwrap()
        {
            return (output, output_complete, debugger, events);
        }
    }
}

#[tokio::test]
async fn a_commit_oracle_did_not_confirm_is_not_called_a_rollback() {
    for (error, key) in [
        (
            "ORA-03113: end-of-file",
            Some("services.plsql_debug.commit_unknown"),
        ),
        // Here Oracle says what happened.
        (
            "ORA-02091: transaction rolled back",
            Some("services.errors.query_execution"),
        ),
    ] {
        let (_, _, debugger, mut events) = finished(|s| s.commit_error = Some(error)).await;
        debugger.finish(true);
        let last = rest(&mut events).await;
        let [DebugEvent::Lost(message)] = last.as_slice() else {
            panic!("{last:?}");
        };
        assert_eq!(message.key(), key, "{message:?}");
        assert!(message.fallback().contains(&error[..9]));
    }
}

#[tokio::test]
async fn output_that_was_cut_or_could_not_be_read_says_so() {
    let (output, whole, ..) =
        finished(|s| s.output = Some("0\u{1f}long\u{1d}\u{1e}ok\u{1e}")).await;
    assert_eq!(
        (output.as_slice(), whole),
        (["long…".to_string(), "ok".into()].as_slice(), false)
    );
    let (output, whole, ..) = finished(|s| s.output = Some("")).await;
    assert_eq!((output.len(), whole), (0, false));
}

#[tokio::test]
async fn running_to_a_line_without_code_stays_paused() {
    let (port, debugger, mut events) = start(
        vec![Answer::Info(AT_BREAKPOINT), Answer::Info(STEPPED)],
        vec![line(18)],
    )
    .await;
    next_stop(&mut events).await;
    debugger.run_to(line(999));
    assert_eq!(
        events.recv().await,
        Some(DebugEvent::Breakpoint(
            line(999),
            BreakpointStatus::NoCodeOnLine
        ))
    );
    assert!(!port.log().iter().any(|l| l.starts_with("continue")));
    debugger.run_to(line(19));
    assert_eq!(next_stop(&mut events).await.reason, StopReason::Step);
}

#[tokio::test]
async fn a_collection_that_cannot_be_read_is_not_an_empty_one() {
    let (_, debugger, mut events) = start(vec![Answer::Info(AT_BREAKPOINT)], vec![line(18)]).await;
    let stop = next_stop(&mut events).await;
    let values = debugger
        .values(&stop.frames[0], vec![variable("l_broken")])
        .await;
    assert_eq!(values, [DebugValue::Unreadable(29)]);
}

#[test]
fn text_beside_the_block_is_never_left_out_silently() {
    use super::session::has_more_than_one_block as more;
    assert!(!more(
        "-- a; note\nSET SERVEROUTPUT ON;\n/* two\nlines */\nBEGIN NULL; END;\n/\nSHOW ERRORS\n-- end"
    ));
    assert!(!more("UPDATE t SET a = 1;"));
    assert!(more("BEGIN a; END;\n/\nBEGIN b; END;\n/"));
    assert!(more("DELETE FROM t;\nBEGIN a; END;"));
    assert!(more("SET ROLE app;\nBEGIN a; END;"));
    assert!(more("BEGIN a; END;\n/\nCOMMIT;"));
    assert!(more("SET SERVEROUTPUT ON; DELETE FROM t;\nBEGIN a; END;"));
    assert!(more("BEGIN a; END;\n/\nSHOW ERRORS; DROP TABLE t"));
    assert!(!more("PROMPT one; two\nSET ECHO ON;\nBEGIN a; END;"));
}

#[test]
fn one_statement_is_sent_without_what_ends_it() {
    use super::session::runnable;
    for (script, sent) in [
        ("DELETE FROM t; -- all of it", "DELETE FROM t"),
        ("DELETE FROM t;\r\n", "DELETE FROM t"),
        ("DELETE FROM t;\r\n/\r\n", "DELETE FROM t"),
        ("DELETE FROM t\n/\n-- done\n", "DELETE FROM t"),
        ("DELETE FROM t; /* a; b */ ", "DELETE FROM t"),
        (
            "\n;\nUPDATE t SET a = ';' WHERE b = 6 / 2;",
            "\n\nUPDATE t SET a = ';' WHERE b = 6 / 2",
        ),
        ("-- note", ""),
    ] {
        assert_eq!(runnable(script).trim_start_matches(' '), sent, "{script:?}");
    }
    let refused = |text: &str| program_refusal(text).is_some();
    assert!(!refused("DELETE FROM t; -- all of it"));
    assert!(!refused("DELETE FROM t;\r\n/\r\n"));
    assert!(refused("DELETE FROM t\n/\nDROP TABLE t"));
    assert!(refused("SET SERVEROUTPUT ON; DELETE FROM t;"));
}

#[test]
fn a_cut_call_stack_is_known_to_be_cut() {
    let stop = |text: &str| DebugStop {
        reason: StopReason::Step,
        frames: parse_backtrace(text),
    };
    let row = "\u{1f}APP\u{1f}PKG\u{1f}18\u{1f}2\u{1f}P\u{1e}";
    assert_eq!(stop(&format!("9{row}8{row}")).outer_calls_not_shown(), 7);
    assert_eq!(stop(&format!("2{row}1{row}")).outer_calls_not_shown(), 0);
}

#[tokio::test]
async fn a_program_that_ended_its_transaction_is_not_called_rolled_back() {
    for end in [Ok(()), Err("ORA-00001: unique constraint")] {
        let (port, debugger, mut events) =
            start(vec![Answer::Info(STARTING), Answer::End(end)], Vec::new()).await;
        port.0.lock().unwrap().ended_transaction = true;
        while !matches!(events.recv().await, Some(DebugEvent::Ended { .. })) {}
        debugger.finish(false);
        let last = rest(&mut events).await;
        assert_eq!(
            last.last(),
            Some(&DebugEvent::Closed {
                committed: false,
                transaction_ended: true
            })
        );
        let log = port.log();
        // Before debug mode, and before the program.
        let at = |sql: &str| log.iter().position(|l| l.starts_with(sql)).unwrap();
        assert!(at("SAVEPOINT") < at("BEGIN app"), "{log:?}");
        assert_eq!(log.last().unwrap(), "ROLLBACK");
    }
}

#[test]
fn only_what_waits_for_commit_can_be_debugged() {
    let key = |program: &str| program_refusal(program).and_then(|m| m.key());
    for ok in [
        "BEGIN NULL; END;",
        "/* note */ <<outer>>\n-- more\nDECLARE\n a NUMBER;\nBEGIN NULL; END;\n/",
        "CALL app.p(1)",
        "insert /*+ append */ into t values ('a;b')",
        "UPDATE t SET a = 1;\n/\n",
        "-- c\nDELETE FROM t",
        "MERGE INTO t USING s ON (t.a = s.a) WHEN MATCHED THEN UPDATE SET b = 1;",
    ] {
        assert_eq!(key(ok), None, "{ok}");
    }
    for ddl in [
        "DROP TABLE t",
        "/* BEGIN */ TRUNCATE TABLE t",
        "-- UPDATE\nALTER TABLE t ADD b NUMBER",
        "CREATE TABLE t (a NUMBER)",
        "CREATE OR REPLACE PROCEDURE p IS BEGIN NULL; END;",
        "GRANT SELECT ON t TO u",
        "COMMIT",
        "LOCK TABLE t IN EXCLUSIVE MODE",
        "SELECT 1 FROM dual",
        "",
    ] {
        assert_eq!(
            key(ddl),
            Some("services.plsql_debug.not_debuggable"),
            "{ddl}"
        );
    }
    for several in [
        "UPDATE t SET a = 1; DROP TABLE t",
        "BEGIN NULL; END;\n/\nDROP TABLE t;",
        "BEGIN NULL; END; TRUNCATE TABLE t",
    ] {
        assert_eq!(
            key(several),
            Some("services.plsql_debug.one_block"),
            "{several}"
        );
    }
}

/// Each count was compared with the line Oracle names in ORA-06512.
#[test]
fn trigger_code_starts_where_oracle_counts_from() {
    for (source, header) in [
        (
            "trigger t\n before insert\n on x\n for each row\n when (new.id > 0)\ndeclare\n a number;\nbegin\n null;\nend;",
            5,
        ),
        (
            "trigger t before insert on x for each row begin\n null;\nend;",
            0,
        ),
        (
            "trigger t\n before insert on x\n -- a comment\n /* begin\n declare */\ndeclare\nbegin null; end;",
            5,
        ),
        (
            "trigger t\n before insert on x\n for each row\n when (nvl(new.id,0) <> length('begin') -- declare\n )\nbegin\n null;\nend;",
            5,
        ),
        (
            "trigger \"BEGIN\"\n before insert\n on x\n referencing new as declare_row\nbegin null; end;",
            4,
        ),
        (
            "trigger t\n for insert on x\n compound\n trigger\n before statement is\n begin null; end before statement;\nend;",
            2,
        ),
        ("trigger t\r\n before insert on x\r\nbegin null; end;", 2),
    ] {
        let compound = source.contains("\n compound");
        assert_eq!(trigger_code_start(source), (header, compound), "{source}");
    }
}

#[tokio::test]
async fn trigger_lines_are_those_of_the_stored_source() {
    let trigger = |line| Breakpoint {
        unit: DebugUnit {
            owner: "APP".into(),
            name: "TRG".into(),
            kind: DebugUnitKind::Trigger,
        },
        line,
    };
    let (port, _debugger, mut events) = start(
        vec![Answer::Info(STARTING), Answer::Info(AT_BREAKPOINT)],
        vec![trigger(9), trigger(3)],
    )
    .await;
    port.0.lock().unwrap().in_trigger = true;
    let mut answers = Vec::new();
    let stop = loop {
        match events.recv().await.unwrap() {
            DebugEvent::Breakpoint(breakpoint, status) => answers.push((breakpoint, status)),
            DebugEvent::Stopped(stop) => break stop,
            _ => {}
        }
    };
    assert_eq!(
        answers,
        [
            (trigger(9), BreakpointStatus::Set),
            // In the header, where nothing runs.
            (trigger(3), BreakpointStatus::NoCodeOnLine),
        ]
    );
    let asked = format!("breakpoint {:?}", Some(SqlParam::I64(4)));
    assert!(port.log().contains(&asked), "{:?}", port.log());
    assert_eq!(stop.frames[0].line, 9);
    assert_eq!(stop.frames[1].line, 1);
}

#[tokio::test]
async fn collections_are_read_where_they_live_and_numbered_as_code_does() {
    let (_, debugger, mut events) = start(vec![Answer::Info(AT_BREAKPOINT)], vec![line(18)]).await;
    let stop = next_stop(&mut events).await;
    let names = ["pkg.t", "l_nested", "l_records"].map(variable);
    let values = debugger.values(&stop.frames[0], names.to_vec()).await;
    let list = |indexes: &[i64]| DebugValue::Collection {
        count: 2,
        indexes: indexes.to_vec(),
    };
    assert_eq!(values, [list(&[5, 9]), list(&[1, 3]), list(&[])]);
}

#[test]
fn wrapped_code_is_recognised() {
    assert!(is_wrapped("procedure rv_w wrapped \na000000\n369"));
    assert!(!is_wrapped("procedure wrapped_up is\nbegin null; end;"));
}
