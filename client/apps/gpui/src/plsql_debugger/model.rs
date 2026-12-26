//! The panel's state, apart from anything drawn or sent.

use sqlly_core::DisplayMessage;
use sqlly_engines::oracle::debug::{
    Breakpoint, BreakpointStatus, DebugEvent, DebugFrame, DebugSource, DebugStop, DebugUnit,
    DebugValue, RunEnd, StopReason, VariableRef, frame_variables, program_refusal,
};

/// What the source viewer shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Place {
    /// The block in the tab.
    #[default]
    Block,
    Unit(DebugUnit),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// Opening the sessions, or compiling.
    Starting,
    Running,
    Paused,
    /// The program completed; its work waits for Commit or Roll Back.
    Deciding,
}

impl Phase {
    pub fn is_live(self) -> bool {
        self != Self::Idle
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub breakpoint: Breakpoint,
    /// Oracle's verdict in the current run.
    pub status: Option<BreakpointStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableRow {
    pub variable: VariableRef,
    pub value: DebugValue,
    pub watched: bool,
    /// Differs from the value at the previous stop in the same routine.
    pub changed: bool,
}

/// How the last run finished, kept on screen until the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Committed,
    RolledBack,
    Stopped,
    Failed(String),
}

/// What the panel has to do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Load this unit's source, then read the variables.
    LoadSource(DebugUnit),
    /// Fetch a known unit's source again: it may have been recompiled since.
    RefreshSource(DebugUnit),
    ReadVariables,
    /// Remove the one-time breakpoint of Run to Selected Line.
    ClearTemporary(Breakpoint),
    /// Run to Selected Line could not stop there, so nothing ran.
    CannotRunTo(BreakpointStatus),
}

#[derive(Debug, Default)]
pub struct DebuggerModel {
    pub sources: Vec<DebugSource>,
    pub shown: Place,
    /// The line picked in the viewer, from 1.
    pub line: usize,
    pub marks: Vec<Mark>,
    pub phase: Phase,
    pub stop: Option<DebugStop>,
    /// Index into the stop's frames.
    pub frame: usize,
    pub rows: Vec<VariableRow>,
    pub watches: Vec<String>,
    pub output: Vec<String>,
    /// Some output could not be read or was cut short.
    pub output_cut: bool,
    pub outcome: Option<Outcome>,
    /// The program ended its transaction itself, so the rollback did not reach
    /// everything.
    pub transaction_ended: bool,
    /// Units that could not be read again, so the code shown may be old.
    pub(super) stale: Vec<DebugUnit>,
    /// Units with a breakpoint on a line that now reads differently.
    pub changed_units: Vec<String>,
    /// Where the previous stop was.
    pub(super) last_unit: Option<DebugUnit>,
    /// Run to Selected Line's own breakpoint.
    pub(super) temporary: Option<Breakpoint>,
    /// Routine the previous rows were read in.
    pub(super) rows_routine: Option<(Option<DebugUnit>, String)>,
}

impl DebuggerModel {
    pub fn source(&self, unit: &DebugUnit) -> Option<&DebugSource> {
        self.sources.iter().find(|source| source.unit == *unit)
    }

    /// Add or refresh a unit's source. Breakpoints go by line number, so a
    /// unit whose marked line now holds other code is noted.
    pub fn put_source(&mut self, source: DebugSource) {
        self.stale.retain(|unit| *unit != source.unit);
        if let Some(old) = self.source(&source.unit)
            && self
                .marks
                .iter()
                .filter(|mark| mark.breakpoint.unit == source.unit)
                .any(|mark| {
                    let line = mark.breakpoint.line.saturating_sub(1);
                    old.text.lines().nth(line) != source.text.lines().nth(line)
                })
        {
            let name = format!("{}.{}", source.unit.owner, source.unit.name);
            if !self.changed_units.contains(&name) {
                self.changed_units.push(name);
            }
        }
        match self.sources.iter_mut().find(|s| s.unit == source.unit) {
            Some(slot) => *slot = source,
            None => self.sources.push(source),
        }
    }

    pub fn show(&mut self, place: Place) {
        if self.shown != place {
            self.shown = place;
            self.line = 0;
        }
    }

    pub fn current_frame(&self) -> Option<&DebugFrame> {
        self.stop.as_ref()?.frames.get(self.frame)
    }

    /// The line execution is on in the source shown, if it is there.
    pub fn execution_line(&self) -> Option<usize> {
        let frame = self.current_frame()?;
        let here = match (&frame.unit, &self.shown) {
            (Some(unit), Place::Unit(shown)) => unit == shown,
            (None, Place::Block) => true,
            _ => false,
        };
        (here && frame.line > 0).then_some(frame.line)
    }

    pub fn marks_on(&self, line: usize) -> Option<&Mark> {
        let Place::Unit(unit) = &self.shown else {
            return None;
        };
        self.marks
            .iter()
            .find(|mark| mark.breakpoint.line == line && mark.breakpoint.unit == *unit)
    }

    /// Set or clear a breakpoint on `line` of the source shown. `true` in the
    /// answer means it is now set. Oracle has no breakpoints in the calling
    /// block.
    pub fn toggle_breakpoint(&mut self, line: usize) -> Option<(Breakpoint, bool)> {
        let Place::Unit(unit) = &self.shown else {
            return None;
        };
        let source = self.source(unit).filter(|source| !source.wrapped)?;
        let lines = source.text.lines().count();
        if line == 0 || line > lines {
            return None;
        }
        let breakpoint = Breakpoint {
            unit: unit.clone(),
            line,
        };
        if let Some(at) = self.marks.iter().position(|m| m.breakpoint == breakpoint) {
            self.marks.remove(at);
            return Some((breakpoint, false));
        }
        self.marks.push(Mark {
            breakpoint: breakpoint.clone(),
            status: None,
        });
        Some((breakpoint, true))
    }

    /// The breakpoint Run to Selected Line stops on; `None` when none can be
    /// set in what is shown.
    pub fn run_to_line(&mut self) -> Option<Breakpoint> {
        let Place::Unit(unit) = &self.shown else {
            return None;
        };
        if self.line == 0 || self.source(unit).is_some_and(|source| source.wrapped) {
            return None;
        }
        if let Some(mark) = self.marks_on(self.line) {
            return Some(mark.breakpoint.clone());
        }
        let breakpoint = Breakpoint {
            unit: unit.clone(),
            line: self.line,
        };
        self.temporary = Some(breakpoint.clone());
        Some(breakpoint)
    }

    /// Why the program paused, in the user's terms: Run to Line stops on a
    /// breakpoint of ours, not one they set.
    pub fn stop_reason(&self, stop: &DebugStop) -> StopReason {
        let ours = stop.reason == StopReason::Breakpoint
            && stop.frames.first().is_some_and(|frame| {
                !self.marks.iter().any(|mark| {
                    Some(&mark.breakpoint.unit) == frame.unit.as_ref()
                        && mark.breakpoint.line == frame.line
                })
            });
        if ours { StopReason::Step } else { stop.reason }
    }

    /// Everything under this name could not be read again.
    pub fn mark_stale(&mut self, owner: &str, name: &str) {
        for source in &self.sources {
            let unit = &source.unit;
            if unit.owner == owner && unit.name == name && !self.stale.contains(unit) {
                self.stale.push(unit.clone());
            }
        }
    }

    pub fn is_stale(&self, unit: &DebugUnit) -> bool {
        self.stale.contains(unit)
    }

    /// Units that hold a breakpoint but have no debug information.
    pub fn units_to_compile(&self) -> Vec<(DebugUnit, String)> {
        self.sources
            .iter()
            .filter(|source| !source.compiled_for_debug && !source.wrapped)
            .filter(|source| self.marks.iter().any(|m| m.breakpoint.unit == source.unit))
            .map(|source| (source.unit.clone(), source.program_type.clone()))
            .collect()
    }

    pub fn begin(&mut self) {
        self.phase = Phase::Starting;
        self.stop = None;
        self.frame = 0;
        self.rows.clear();
        self.rows_routine = None;
        self.output.clear();
        self.output_cut = false;
        self.outcome = None;
        self.transaction_ended = false;
        self.last_unit = None;
        for mark in &mut self.marks {
            mark.status = None;
        }
    }

    /// The run never started.
    pub fn abandon(&mut self) {
        self.phase = Phase::Idle;
        self.temporary = None;
    }

    pub fn apply(&mut self, event: DebugEvent) -> Vec<Effect> {
        match event {
            DebugEvent::Running => {
                self.phase = Phase::Running;
                self.stop = None;
            }
            DebugEvent::Breakpoint(breakpoint, status) => {
                if let Some(mark) = self.marks.iter_mut().find(|m| m.breakpoint == breakpoint) {
                    mark.status = Some(status);
                } else if status != BreakpointStatus::Set
                    && self.temporary.as_ref() == Some(&breakpoint)
                {
                    self.temporary = None;
                    return vec![Effect::CannotRunTo(status)];
                }
            }
            DebugEvent::Stopped(stop) => {
                self.phase = Phase::Paused;
                self.frame = 0;
                let reason = stop.reason;
                self.stop = Some(stop);
                let mut effects: Vec<Effect> = self
                    .temporary
                    .take()
                    .map(Effect::ClearTemporary)
                    .into_iter()
                    .collect();
                effects.extend(self.follow_frame());
                // A unit cannot be replaced while it runs, only between calls.
                let unit = self.current_frame().and_then(|frame| frame.unit.clone());
                let entered = unit != self.last_unit || reason == StopReason::Breakpoint;
                if let Some(unit) = &unit
                    && entered
                    && !effects.contains(&Effect::LoadSource(unit.clone()))
                {
                    effects.push(Effect::RefreshSource(unit.clone()));
                }
                self.last_unit = unit;
                return effects;
            }
            DebugEvent::Ended {
                end,
                output,
                output_complete,
            } => {
                self.output = output;
                self.output_cut = !output_complete;
                self.stop = None;
                self.rows.clear();
                self.temporary = None;
                match end {
                    RunEnd::Completed => self.phase = Phase::Deciding,
                    RunEnd::Failed(text) => self.outcome = Some(Outcome::Failed(text)),
                    RunEnd::Stopped => self.outcome = Some(Outcome::Stopped),
                }
            }
            DebugEvent::Closed {
                committed,
                transaction_ended,
            } => {
                self.phase = Phase::Idle;
                self.transaction_ended = transaction_ended;
                self.stop = None;
                if self.outcome.is_none() {
                    self.outcome = Some(if committed {
                        Outcome::Committed
                    } else {
                        Outcome::RolledBack
                    });
                }
            }
            DebugEvent::Lost(_) => {
                self.abandon();
                self.stop = None;
                self.rows.clear();
                // It would claim a rollback that nobody confirmed.
                self.outcome = None;
            }
        }
        Vec::new()
    }

    /// Show the selected frame's code.
    pub fn follow_frame(&mut self) -> Option<Effect> {
        let frame = self.current_frame()?.clone();
        let effect = match &frame.unit {
            Some(unit) => {
                self.show(Place::Unit(unit.clone()));
                if self.source(unit).is_some() {
                    Effect::ReadVariables
                } else {
                    Effect::LoadSource(unit.clone())
                }
            }
            None => {
                self.show(Place::Block);
                Effect::ReadVariables
            }
        };
        self.line = frame.line;
        Some(effect)
    }

    /// Everything to read at the selected frame: what is in scope, then the
    /// watches that are not. `block` is the text the calling block runs from.
    pub fn variables_to_read(&self, block: &str) -> Vec<VariableRef> {
        let Some(frame) = self.current_frame() else {
            return Vec::new();
        };
        let mut names: Vec<VariableRef> = match &frame.unit {
            Some(unit) => self
                .source(unit)
                .map(|source| frame_variables(source, frame.line))
                .unwrap_or_default(),
            None => sqlly_intel::oracle::scope::plsql_variables_at(block, frame.line)
                .into_iter()
                .map(|variable| VariableRef {
                    name: variable.name,
                    package: None,
                })
                .collect(),
        };
        for watch in &self.watches {
            if !names.iter().any(|v| v.name.eq_ignore_ascii_case(watch)) {
                names.push(VariableRef {
                    name: watch.clone(),
                    package: None,
                });
            }
        }
        names
    }

    pub fn set_values(&mut self, variables: Vec<VariableRef>, values: Vec<DebugValue>) {
        // Fewer values than names: the program moved on while reading.
        if variables.len() != values.len() || self.phase != Phase::Paused {
            return;
        }
        let routine = self
            .current_frame()
            .map(|frame| (frame.unit.clone(), frame.routine.clone()));
        let comparable = routine == self.rows_routine;
        let previous = std::mem::take(&mut self.rows);
        self.rows = variables
            .into_iter()
            .zip(values)
            .map(|(variable, value)| VariableRow {
                watched: self
                    .watches
                    .iter()
                    .any(|w| w.eq_ignore_ascii_case(&variable.name)),
                changed: comparable
                    && previous
                        .iter()
                        .any(|row| row.variable == variable && row.value != value),
                variable,
                value,
            })
            .collect();
        self.rows_routine = routine;
    }

    /// Add a watch: a variable, a package variable or `record.field`.
    pub fn add_watch(&mut self, name: &str) -> bool {
        let name = name.trim().trim_end_matches(';').trim();
        if name.is_empty() || self.watches.iter().any(|w| w.eq_ignore_ascii_case(name)) {
            return false;
        }
        self.watches.push(name.to_string());
        true
    }

    pub fn remove_watch(&mut self, name: &str) {
        self.watches.retain(|w| !w.eq_ignore_ascii_case(name));
        self.rows
            .retain(|row| !(row.watched && row.variable.name.eq_ignore_ascii_case(name)));
    }
}

/// What the tab's text gives the debugger to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    /// Run it as it is.
    Runnable,
    Empty,
    /// The debugger does not run this: DDL commits at once, for example.
    Refused(DisplayMessage),
    /// The tab defines stored code: it has to be called from a block.
    Definition {
        owner: Option<String>,
        name: String,
        routines: Vec<Routine>,
    },
}

/// A routine a caller block can be written for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routine {
    pub name: String,
    pub call: String,
}

pub fn classify_program(text: &str) -> Program {
    use sqlly_intel::query::oracle_plsql::{
        PlsqlHarnessTarget, PlsqlUnitKind, generate_plsql_test_harness_for, parse_plsql_outline,
        plsql_name_key,
    };
    if text.trim().is_empty() {
        return Program::Empty;
    }
    let runnable = || program_refusal(text).map_or(Program::Runnable, Program::Refused);
    let units = parse_plsql_outline(text);
    if units
        .iter()
        .any(|unit| unit.kind == PlsqlUnitKind::AnonymousBlock)
    {
        return runnable();
    }
    let Some(unit) = units.first() else {
        return runnable();
    };
    let owner = unit.owner.as_deref();
    let harness = |target: PlsqlHarnessTarget<'_>| generate_plsql_test_harness_for(&target);
    let routines = if unit.members.is_empty()
        && matches!(
            unit.kind,
            PlsqlUnitKind::Procedure | PlsqlUnitKind::Function
        ) {
        vec![Routine {
            name: unit.name.clone(),
            call: harness(PlsqlHarnessTarget {
                owner,
                package: None,
                name: &unit.name,
                params: &unit.params,
                return_type: unit.return_type.as_deref(),
                pipelined: unit.pipelined,
                ..Default::default()
            }),
        }]
    } else {
        unit.members
            .iter()
            .filter(|member| member.kind.is_subprogram())
            .map(|member| Routine {
                name: member.name.clone(),
                call: harness(PlsqlHarnessTarget {
                    owner,
                    package: Some(&unit.name),
                    name: &member.name,
                    params: &member.params,
                    return_type: member.return_type.as_deref(),
                    pipelined: member.pipelined,
                    ..Default::default()
                }),
            })
            .collect()
    };
    Program::Definition {
        owner: owner.map(plsql_name_key),
        name: plsql_name_key(&unit.name),
        routines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_engines::oracle::debug::DebugUnitKind;

    #[test]
    fn a_line_that_cannot_be_run_to_is_reported() {
        let mut model = DebuggerModel::default();
        model.put_source(source(true));
        model.show(Place::Unit(unit()));
        model.line = 1;
        let breakpoint = model.run_to_line().unwrap();
        assert_eq!(
            model.apply(DebugEvent::Breakpoint(
                breakpoint,
                BreakpointStatus::NoCodeOnLine
            )),
            [Effect::CannotRunTo(BreakpointStatus::NoCodeOnLine)]
        );
        assert_eq!(model.temporary, None);
    }

    #[test]
    fn a_lost_run_claims_no_rollback() {
        let mut model = DebuggerModel::default();
        model.apply(DebugEvent::Ended {
            end: RunEnd::Stopped,
            output: Vec::new(),
            output_complete: false,
        });
        assert_eq!(model.outcome, Some(Outcome::Stopped));
        model.apply(DebugEvent::Lost(sqlly_core::DisplayMessage::raw("gone")));
        assert_eq!(model.outcome, None);
    }

    fn unit() -> DebugUnit {
        DebugUnit {
            owner: "APP".into(),
            name: "PKG".into(),
            kind: DebugUnitKind::PackageBody,
        }
    }

    fn source(compiled_for_debug: bool) -> DebugSource {
        DebugSource {
            unit: unit(),
            program_type: "PACKAGE BODY".into(),
            text: "PACKAGE BODY pkg AS\n  PROCEDURE p(a NUMBER) IS\n    b NUMBER;\n  BEGIN\n    b := a;\n  END;\nEND;\n".into(),
            compiled_for_debug,
            valid: true,
            optimize_level: Some(2),
            wrapped: false,
        }
    }

    fn stopped(unit: Option<DebugUnit>, line: usize) -> DebugEvent {
        DebugEvent::Stopped(DebugStop {
            reason: StopReason::Step,
            frames: vec![DebugFrame {
                number: 2,
                unit,
                line,
                routine: "P".into(),
            }],
        })
    }

    #[test]
    fn breakpoints_belong_to_stored_code() {
        let mut model = DebuggerModel::default();
        assert_eq!(model.toggle_breakpoint(1), None);
        model.put_source(source(false));
        model.show(Place::Unit(unit()));
        assert_eq!(model.toggle_breakpoint(99), None);
        assert!(model.units_to_compile().is_empty());
        assert!(model.toggle_breakpoint(5).unwrap().1);
        assert!(model.marks_on(5).is_some());
        assert_eq!(model.units_to_compile().len(), 1);
        model.put_source(source(true));
        assert!(model.units_to_compile().is_empty());
        assert!(!model.toggle_breakpoint(5).unwrap().1);
        assert!(model.marks.is_empty());
    }

    #[test]
    fn run_to_line_is_not_called_a_breakpoint() {
        let mut model = DebuggerModel::default();
        model.put_source(source(true));
        model.show(Place::Unit(unit()));
        model.toggle_breakpoint(5);
        let at = |line| DebugStop {
            reason: StopReason::Breakpoint,
            frames: vec![DebugFrame {
                number: 2,
                unit: Some(unit()),
                line,
                routine: "P".into(),
            }],
        };
        assert_eq!(model.stop_reason(&at(5)), StopReason::Breakpoint);
        assert_eq!(model.stop_reason(&at(4)), StopReason::Step);
    }

    #[test]
    fn a_stop_shows_its_code_and_reads_what_is_in_scope() {
        let mut model = DebuggerModel::default();
        model.begin();
        assert_eq!(
            model.apply(stopped(Some(unit()), 5)),
            [Effect::LoadSource(unit())]
        );
        assert_eq!(model.shown, Place::Unit(unit()));
        assert_eq!(model.execution_line(), Some(5));
        model.put_source(source(true));
        assert!(model.add_watch("g_x"));
        assert!(!model.add_watch(" G_X; "));
        let names = model.variables_to_read("");
        let words: Vec<_> = names.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(words, ["a", "b", "g_x"]);

        let value = |text: &str| DebugValue::Text {
            text: text.into(),
            truncated: false,
        };
        model.set_values(
            names.clone(),
            vec![value("1"), DebugValue::Null, value("9")],
        );
        assert!(model.rows.iter().all(|row| !row.changed));
        assert!(model.rows[2].watched);
        model.apply(stopped(Some(unit()), 6));
        model.set_values(names, vec![value("1"), value("1"), value("9")]);
        let changed: Vec<_> = model.rows.iter().map(|row| row.changed).collect();
        assert_eq!(changed, [false, true, false]);
        model.show(Place::Block);
        assert_eq!(model.execution_line(), None);
    }

    #[test]
    fn values_that_arrive_late_are_dropped() {
        let mut model = DebuggerModel::default();
        model.apply(stopped(None, 1));
        let names = vec![VariableRef {
            name: "a".into(),
            package: None,
        }];
        model.set_values(names.clone(), Vec::new());
        assert!(model.rows.is_empty());
        model.apply(DebugEvent::Running);
        model.set_values(names, vec![DebugValue::Null]);
        assert!(model.rows.is_empty());
    }

    #[test]
    fn a_completed_run_waits_and_a_failed_one_does_not() {
        let mut model = DebuggerModel::default();
        model.begin();
        model.apply(DebugEvent::Ended {
            end: RunEnd::Completed,
            output: vec!["hi".into()],
            output_complete: true,
        });
        assert_eq!(model.phase, Phase::Deciding);
        model.apply(DebugEvent::Closed {
            committed: false,
            transaction_ended: false,
        });
        assert_eq!(model.phase, Phase::Idle);
        assert_eq!(model.outcome, Some(Outcome::RolledBack));
        assert_eq!(model.output, ["hi"]);

        model.begin();
        model.apply(DebugEvent::Ended {
            end: RunEnd::Failed("ORA-01403".into()),
            output: Vec::new(),
            output_complete: true,
        });
        model.apply(DebugEvent::Closed {
            committed: false,
            transaction_ended: false,
        });
        assert_eq!(model.outcome, Some(Outcome::Failed("ORA-01403".into())));
    }

    #[test]
    fn run_to_line_cleans_up_after_itself() {
        let mut model = DebuggerModel::default();
        model.put_source(source(true));
        model.show(Place::Unit(unit()));
        assert_eq!(model.run_to_line(), None);
        model.line = 5;
        let breakpoint = model.run_to_line().unwrap();
        let effects = model.apply(stopped(Some(unit()), 5));
        assert_eq!(
            effects,
            [
                Effect::ClearTemporary(breakpoint),
                Effect::ReadVariables,
                Effect::RefreshSource(unit())
            ]
        );
        model.toggle_breakpoint(5);
        // The user's own breakpoint is used as it is, and stays afterwards.
        assert_eq!(model.run_to_line().map(|b| b.line), Some(5));
        assert_eq!(model.temporary, None);
    }

    #[test]
    fn stored_code_needs_a_caller() {
        assert_eq!(classify_program("  \n"), Program::Empty);
        assert_eq!(classify_program("BEGIN p(1); END;\n/"), Program::Runnable);
        assert_eq!(classify_program("UPDATE t SET a = 1"), Program::Runnable);
        let Program::Definition {
            owner,
            name,
            routines,
        } = classify_program(
            "CREATE OR REPLACE PACKAGE BODY app.pkg AS\n  PROCEDURE p(a NUMBER) IS\n  BEGIN\n    NULL;\n  END;\nEND;\n/",
        )
        else {
            panic!("a definition");
        };
        assert_eq!((owner.as_deref(), name.as_str()), (Some("APP"), "PKG"));
        assert_eq!(routines.len(), 1);
        assert_eq!(classify_program(&routines[0].call), Program::Runnable);
    }

    #[test]
    fn ddl_is_not_offered_to_the_debugger() {
        for ddl in [
            "DROP TABLE t",
            "TRUNCATE TABLE t;",
            "ALTER TABLE t ADD b NUMBER",
        ] {
            assert!(
                matches!(classify_program(ddl), Program::Refused(_)),
                "{ddl}"
            );
        }
        assert_eq!(classify_program("DELETE FROM t"), Program::Runnable);
    }

    #[test]
    fn a_breakpoint_whose_line_changed_is_noted() {
        let mut model = DebuggerModel::default();
        model.put_source(source(true));
        model.show(Place::Unit(unit()));
        model.toggle_breakpoint(5);
        let edit = |line: usize| {
            let mut changed = source(true);
            let mut lines: Vec<&str> = changed.text.lines().collect();
            lines[line - 1] = "  something_else;";
            changed.text = lines.join("\n");
            changed
        };
        model.put_source(edit(3));
        assert!(model.changed_units.is_empty());
        model.put_source(source(true));
        model.put_source(edit(5));
        assert_eq!(model.changed_units.len(), 1);
    }

    #[test]
    fn code_that_could_not_be_read_again_is_marked_until_it_is() {
        let mut model = DebuggerModel::default();
        model.put_source(source(true));
        let shown = unit();
        model.mark_stale("OTHER", &shown.name);
        assert!(!model.is_stale(&shown));
        model.mark_stale(&shown.owner, &shown.name);
        assert!(model.is_stale(&shown));
        model.put_source(source(true));
        assert!(!model.is_stale(&shown));
    }

    #[test]
    fn code_entered_again_is_fetched_again() {
        let mut model = DebuggerModel::default();
        model.put_source(source(true));
        let refresh = Effect::RefreshSource(unit());
        assert!(model.apply(stopped(Some(unit()), 5)).contains(&refresh));
        let step = |line| {
            let DebugEvent::Stopped(mut stop) = stopped(Some(unit()), line) else {
                unreachable!()
            };
            stop.reason = StopReason::Step;
            DebugEvent::Stopped(stop)
        };
        assert!(!model.apply(step(6)).contains(&refresh));
        model.apply(stopped(None, 1));
        assert!(model.apply(step(5)).contains(&refresh));
    }

    #[test]
    fn wrapped_code_takes_no_breakpoint_and_is_never_compiled_for_one() {
        let mut model = DebuggerModel::default();
        let mut wrapped = source(false);
        wrapped.wrapped = true;
        model.put_source(wrapped);
        model.show(Place::Unit(unit()));
        assert_eq!(model.toggle_breakpoint(5), None);
        model.marks.push(Mark {
            breakpoint: Breakpoint {
                unit: unit(),
                line: 5,
            },
            status: None,
        });
        assert!(model.units_to_compile().is_empty());
    }
}
