//! `sqlly-cli plsql-debug`: a scripted run of the PL/SQL debugger.

use crate::agent::connections::{
    StoreFile, inherited_approved_changes, inherited_rollback, inherited_safety, load_store,
    resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode};
use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_core::connection::ConnectionRoute;
use sqlly_engines::oracle::debug::{
    Breakpoint, BreakpointStatus, CompileFor, DebugEvent, DebugLaunch, DebugSource, DebugStop,
    DebugValue, PlsqlDebugger, RunEnd, Step, StopReason, VariableRef, compile_statement,
    compile_units, debug_refusal, frame_variables, load_debug_source, program_refusal,
};
use sqlly_lang::sqlmodel::DatabaseType;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, clap::Args)]
pub struct PlsqlDebugArgs {
    /// Saved Oracle connection name or id (see `connections list`).
    pub connection: String,
    /// The block to run, for example "BEGIN app.orders.post(42); END;". One INSERT, UPDATE, DELETE, MERGE or CALL works too, to debug a trigger. DDL does not: it commits at once.
    #[arg(long = "run", value_name = "RUN", conflicts_with = "file")]
    pub program: Option<String>,
    /// Read the block from a file.
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Stop here: [OWNER.]NAME:LINE, numbered as in ALL_SOURCE (line 1 is the unit's own header). Repeatable.
    #[arg(long = "break", value_name = "UNIT:LINE")]
    pub breakpoints: Vec<String>,
    /// Also stop when an exception is raised.
    #[arg(long)]
    pub exceptions: bool,
    /// After each stop, step over this many lines before running on.
    #[arg(long, default_value_t = 0)]
    pub steps: usize,
    /// Step into calls instead of over them.
    #[arg(long, requires = "steps")]
    pub into: bool,
    /// Recompile units that lack debug information. This changes a shared object, so it is never done without this flag.
    #[arg(long)]
    pub compile_debug: bool,
    /// Required: the program really runs. SQLLY rolls back what is open at the end, but cannot undo a COMMIT, DDL or autonomous transaction inside it.
    #[arg(long)]
    pub allow_writes: bool,
    /// Commit when the block completes. The default rolls back.
    #[arg(long)]
    pub commit: bool,
    /// Also show NAME at every stop: a variable, PACKAGE.VARIABLE or RECORD.FIELD. Repeatable.
    #[arg(long = "watch", value_name = "NAME")]
    pub watches: Vec<String>,
    /// Give up after N stops.
    #[arg(long, default_value_t = 100)]
    pub max_stops: usize,
    /// Stop the program after N seconds.
    #[arg(long, default_value_t = 300)]
    pub timeout: u64,
}

pub async fn run(args: PlsqlDebugArgs, json: bool) -> ExitCode {
    match run_inner(args, json).await {
        Ok(report) => {
            let failed = report.get("end").and_then(Value::as_str) != Some("completed");
            if json {
                println!("{}", json!({ "ok": !failed, "data": report }));
            }
            if failed {
                ExitCode::Error
            } else {
                ExitCode::Ok
            }
        }
        Err(error) => crate::agent::emit(json, None, Err(error)),
    }
}

/// `[OWNER.]NAME:LINE`; unquoted names are upper-cased as Oracle does.
fn parse_break(text: &str) -> Result<(Option<String>, String, usize), CliError> {
    let bad = || CliError::usage(format!("--break wants [OWNER.]NAME:LINE, not \"{text}\""));
    let (unit, line) = text.rsplit_once(':').ok_or_else(bad)?;
    let line: usize = line
        .trim()
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(bad)?;
    let key = |name: &str| sqlly_intel::query::oracle_plsql::plsql_name_key(name.trim());
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (at, c) in unit.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => {
                parts.push(key(&unit[start..at]));
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(key(&unit[start..]));
    match <[String; 2]>::try_from(parts) {
        Ok([owner, name]) if !owner.is_empty() && !name.is_empty() => Ok((Some(owner), name, line)),
        Ok(_) => Err(bad()),
        Err(mut one) if one.len() == 1 && !one[0].is_empty() => Ok((None, one.remove(0), line)),
        Err(_) => Err(bad()),
    }
}

/// Why this connection may not be debugged on, counting what its client,
/// project and environment hand down.
fn refusal(store: &StoreFile, profile: &ConnectionProfile) -> Option<CliError> {
    if matches!(profile.route, ConnectionRoute::ViaRelay { .. }) {
        return Some(CliError::usage(
            "the debugger needs a direct connection; this one goes through a relay",
        ));
    }
    if let Err(refusal) = super::connections::refuse_unknown_group(store, profile) {
        return Some(refusal);
    }
    let (production, select_only) = inherited_safety(store, profile);
    let mut protected = profile.clone();
    protected.block_all_but_select = select_only;
    protected.auto_wrap_rollback = inherited_rollback(store, profile);
    protected.require_approved_changes = inherited_approved_changes(store, profile);
    debug_refusal(&protected, production, false)
        .map(|refusal| CliError::policy(refusal.to_string(), None))
}

async fn run_inner(args: PlsqlDebugArgs, json: bool) -> Result<Value, CliError> {
    let program = match (&args.program, &args.file) {
        (Some(text), _) => text.clone(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|e| CliError::io(format!("could not open {}: {e}", path.display())))?,
        (None, None) => return Err(CliError::usage("give the block with --run or --file")),
    };
    let wanted = args
        .breakpoints
        .iter()
        .map(|text| parse_break(text))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(refusal) = program_refusal(&program) {
        return Err(CliError::usage(refusal.fallback().to_string()));
    }
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, &args.connection)?;
    if profile.database_type != DatabaseType::Oracle {
        return Err(CliError::usage(
            "plsql-debug works on Oracle connections only",
        ));
    }
    if let Some(refusal) = refusal(&store, &profile) {
        return Err(refusal);
    }
    if !args.allow_writes {
        return Err(CliError::policy(
            "refused: debugging really runs the program, and a rollback cannot undo a COMMIT, DDL or autonomous transaction inside it",
            Some("re-run with --allow-writes".into()),
        ));
    }

    let mut sources: Vec<DebugSource> = Vec::new();
    let mut breakpoints = Vec::new();
    for (owner, name, line) in wanted {
        let source = load_debug_source(&profile, owner.as_deref(), &name)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| CliError::not_found(format!("{name} was not found")))?;
        if source.wrapped {
            return Err(CliError::usage(format!(
                "{name} is wrapped, so Oracle hides its code from the debugger"
            )));
        }
        breakpoints.push(Breakpoint {
            unit: source.unit.clone(),
            line,
        });
        if !sources.iter().any(|s| s.unit == source.unit) {
            if source.is_compound_trigger() {
                eprintln!(
                    "{name} is a compound trigger: Oracle stops only in its first section and at exceptions"
                );
            }
            sources.push(source);
        }
    }
    let stale: Vec<_> = sources
        .iter()
        .filter(|s| !s.compiled_for_debug)
        .map(|s| (s.unit.clone(), s.program_type.clone()))
        .collect();
    if !stale.is_empty() {
        let statements: Vec<String> = stale
            .iter()
            .map(|(unit, kind)| {
                format!("{};", compile_statement(unit, kind, CompileFor::Debugging))
            })
            .collect();
        if !args.compile_debug {
            return Err(CliError::policy(
                "these units have no debug information, so breakpoints in them cannot work",
                Some(format!(
                    "add --compile-debug to run: {}",
                    statements.join(" ")
                )),
            ));
        }
        for statement in &statements {
            eprintln!("{statement}");
        }
        for source in sources.iter().filter(|s| !s.compiled_for_debug) {
            if let Some(level) = source.optimize_level {
                eprintln!(
                    "{}.{} was at PLSQL_OPTIMIZE_LEVEL {level}",
                    source.unit.owner, source.unit.name
                );
            }
        }
        compile_units(&profile, &stale, CompileFor::Debugging).await?;
    }

    let (debugger, mut events) = PlsqlDebugger::start(
        &profile,
        DebugLaunch {
            program,
            stop_at_start: breakpoints.is_empty() && args.steps > 0,
            breakpoints,
            stop_on_exception: args.exceptions,
        },
    )
    .await?;

    let mut stops = Vec::new();
    let mut report = json!({ "end": "lost", "committed": false });
    let mut not_set = Vec::new();
    let mut steps_left = 0;
    let mut problem: Option<CliError> = None;
    let deadline = tokio::time::sleep(Duration::from_secs(args.timeout));
    tokio::pin!(deadline);
    let mut expired = false;
    loop {
        let event = tokio::select! {
            event = events.recv() => event,
            () = &mut deadline, if !expired => {
                expired = true;
                eprintln!("stopping: the {} second limit was reached", args.timeout);
                debugger.stop();
                continue;
            }
            _ = tokio::signal::ctrl_c() => {
                debugger.stop();
                continue;
            }
        };
        match event {
            None => {
                problem = Some(CliError::sql(
                    "the debugger stopped without saying how the program ended; check the data before you run it again",
                ));
                break;
            }
            Some(DebugEvent::Closed {
                committed,
                transaction_ended,
            }) => {
                report["committed"] = json!(committed);
                report["transaction_ended_by_program"] = json!(transaction_ended);
                break;
            }
            Some(DebugEvent::Lost(error)) => {
                problem = Some(CliError::sql(error.fallback().to_string()));
                break;
            }
            Some(DebugEvent::Running) => {}
            Some(DebugEvent::Breakpoint(breakpoint, status)) => {
                let why = match status {
                    BreakpointStatus::Set => continue,
                    BreakpointStatus::NoCodeOnLine => "there is no code on that line".to_string(),
                    BreakpointStatus::NotCompiledForDebug => {
                        "the unit has no debug information, or you cannot see it".to_string()
                    }
                    BreakpointStatus::Rejected(code) => format!("Oracle answered {code}"),
                };
                let place = format!(
                    "{}.{}:{}",
                    breakpoint.unit.owner, breakpoint.unit.name, breakpoint.line
                );
                eprintln!("breakpoint {place} was not set: {why}");
                not_set.push(json!({ "breakpoint": place, "reason": why }));
            }
            Some(DebugEvent::Stopped(stop)) => {
                let shown = describe(&profile, &debugger, &mut sources, &stop, &args.watches).await;
                if !json {
                    print_stop(&shown);
                }
                stops.push(shown);
                if stops.len() >= args.max_stops {
                    eprintln!("stopping: {} stops reached", args.max_stops);
                    debugger.stop();
                    continue;
                }
                steps_left = match stop.reason {
                    StopReason::Breakpoint => args.steps,
                    _ if stops.len() == 1 => args.steps,
                    _ => steps_left,
                };
                if steps_left > 0 {
                    steps_left -= 1;
                    debugger.step(if args.into { Step::Into } else { Step::Over });
                } else {
                    debugger.step(Step::Run);
                }
            }
            Some(DebugEvent::Ended {
                end,
                output,
                output_complete,
            }) => {
                if !output_complete {
                    eprintln!("some of the program's output is missing or cut short");
                }
                let (name, error) = match end {
                    RunEnd::Completed => ("completed", None),
                    RunEnd::Failed(text) => ("failed", Some(text)),
                    RunEnd::Stopped => ("stopped", None),
                };
                if !json {
                    for line in &output {
                        println!("output: {line}");
                    }
                    println!(
                        "{name}{}",
                        error.as_ref().map_or(String::new(), |e| format!(": {e}"))
                    );
                }
                report["end"] = json!(name);
                report["error"] = json!(error);
                report["output"] = json!(output);
                report["output_complete"] = json!(output_complete);
                if name == "completed" {
                    debugger.finish(args.commit);
                }
            }
        }
    }
    if let Some(problem) = problem {
        return Err(problem);
    }
    if !json {
        let committed = report["committed"] == json!(true);
        println!(
            "{}",
            if committed {
                "committed"
            } else if report["transaction_ended_by_program"] == json!(true) {
                "rolled back what was open, but the program ended its transaction itself (COMMIT, ROLLBACK or DDL), so check what it saved before that"
            } else {
                "rolled back (work in an autonomous transaction stays)"
            }
        );
    }
    report["stops"] = Value::Array(stops);
    report["breakpoints_not_set"] = Value::Array(not_set);
    Ok(report)
}

fn value_json(value: DebugValue) -> Value {
    match value {
        DebugValue::Text {
            text,
            truncated: true,
        } => json!({ "text": text, "truncated": true }),
        DebugValue::Text { text, .. } => json!(text),
        DebugValue::Null => Value::Null,
        DebugValue::Collection { count, indexes } => {
            json!({ "collection": true, "count": count, "indexes": indexes })
        }
        DebugValue::Unavailable => json!({ "unavailable": true }),
        DebugValue::Unreadable(code) => json!({ "unreadable": code }),
    }
}

async fn describe(
    profile: &sqlly_core::ConnectionProfile,
    debugger: &PlsqlDebugger,
    sources: &mut Vec<DebugSource>,
    stop: &DebugStop,
    watches: &[String],
) -> Value {
    let mut variables = serde_json::Map::new();
    let mut code = Value::Null;
    if let Some(frame) = stop.frames.first()
        && let Some(unit) = &frame.unit
    {
        if !sources.iter().any(|s| s.unit == *unit)
            && let Ok(found) = load_debug_source(profile, Some(&unit.owner), &unit.name).await
        {
            sources.extend(found);
        }
        if let Some(source) = sources.iter().find(|s| s.unit == *unit) {
            code = json!(
                source
                    .text
                    .lines()
                    .nth(frame.line.saturating_sub(1))
                    .map(str::trim)
            );
            let names = frame_variables(source, frame.line);
            let values = debugger.values(frame, names.clone()).await;
            for (name, value) in names.into_iter().zip(values) {
                variables.insert(name.name, value_json(value));
            }
        }
    }
    let mut watched = serde_json::Map::new();
    if let Some(frame) = stop.frames.first()
        && !watches.is_empty()
    {
        let names = watches.iter().map(|name| VariableRef {
            name: name.trim().to_string(),
            package: None,
        });
        let values = debugger.values(frame, names.collect()).await;
        for (name, value) in watches.iter().zip(values) {
            watched.insert(name.trim().to_string(), value_json(value));
        }
    }
    let frames: Vec<Value> = stop
        .frames
        .iter()
        .map(|frame| {
            json!({
                "unit": frame.unit.as_ref().map(|u| format!("{}.{}", u.owner, u.name)),
                "routine": frame.routine,
                "line": frame.line,
            })
        })
        .collect();
    let (reason, error_code) = match stop.reason {
        StopReason::Breakpoint => ("breakpoint", None),
        StopReason::Step => ("step", None),
        StopReason::Exception(code) => ("exception", Some(code)),
    };
    json!({
        "reason": reason,
        "error_code": error_code,
        "code": code,
        "stack": frames,
        "outer_calls_not_shown": stop.outer_calls_not_shown(),
        "variables": variables,
        "watches": watched,
    })
}

fn print_stop(stop: &Value) {
    let reason = stop["reason"].as_str().unwrap_or_default();
    let code = stop["error_code"]
        .as_i64()
        .map_or(String::new(), |c| format!(" ORA-{c:05}"));
    println!("stopped ({reason}{code})");
    for frame in stop["stack"].as_array().into_iter().flatten() {
        println!(
            "  at {} {} line {}",
            frame["unit"].as_str().unwrap_or("(calling block)"),
            frame["routine"].as_str().unwrap_or_default(),
            frame["line"]
        );
    }
    if let Some(hidden) = stop["outer_calls_not_shown"].as_i64().filter(|n| *n > 0) {
        println!("  ({hidden} outer calls not shown)");
    }
    if let Some(code) = stop["code"].as_str() {
        println!("  > {code}");
    }
    let variables = stop["variables"].as_object().into_iter().flatten();
    let watches = stop["watches"].as_object().into_iter().flatten();
    for (name, value) in variables.chain(watches) {
        println!("    {name} = {value}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_that_wants_requests_is_not_debugged_on() {
        let store = |safety: Value| -> StoreFile {
            serde_json::from_value(json!({
                "version": 1,
                "clients": [{ "name": "Acme", "safety": safety }],
            }))
            .unwrap()
        };
        let mut profile = ConnectionProfile::sql_login(
            "demo",
            "localhost",
            "app",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "pw".into(),
            },
        );
        profile.client = Some("Acme".into());
        profile.block_all_but_select = false;
        assert!(refusal(&store(json!({})), &profile).is_none());
        let inherited = store(json!({ "require_approved_changes": true }));
        let error = refusal(&inherited, &profile).unwrap();
        assert!(error.body.message.contains("approved change request"));
    }

    #[test]
    fn breakpoints_name_a_unit_and_a_line() {
        let ok = |text| parse_break(text).ok();
        assert_eq!(ok("orders:12"), Some((None, "ORDERS".into(), 12)));
        assert_eq!(
            ok("app.\"Odd.Name\":3"),
            Some((Some("APP".into()), "Odd.Name".into(), 3))
        );
        for bad in ["orders", "orders:0", "orders:x", ":4", "a.b.c:4", ".b:4"] {
            assert!(ok(bad).is_none(), "{bad}");
        }
    }
}
