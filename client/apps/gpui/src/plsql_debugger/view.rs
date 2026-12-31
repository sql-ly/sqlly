//! The panel view: controls, the question or status in progress, the source
//! viewer and the Variables | Call Stack | Output tabs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, FocusHandle, MouseButton, MouseMoveEvent,
    MouseUpEvent, Render, ScrollStrategy, Subscription, UniformListScrollHandle, Window, div, px,
    uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{Disableable as _, IconName, Sizable as _};
use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError, StudioResult};
use sqlly_engines::oracle::debug::{
    Breakpoint, BreakpointStatus, CompileFor, DebugEvent, DebugLaunch, DebugSource, DebugUnit,
    DebugValue, PlsqlDebugger, Step, VariableRef, compile_statement, compile_units, database_name,
    debug_refusal, load_debug_source,
};
use sqlly_intel::query::safety::ProductionDecision;
use sqlly_lang::sqlmodel::DatabaseType;

use super::keys::{self, DebugCommand};
use super::levels::{self, Levels, SavedLevel};
use super::model::{DebuggerModel, Effect, Phase, Place, Program, classify_program};
use super::text;
use crate::chosen_button::ChosenButton as _;
use crate::editor::SqlEditor;
use crate::localization;
use crate::pane_divider::{CollapseDirection, PaneDivider};
use crate::sql_syntax::{CommentState, SyntaxTokenKind};
use crate::theme::Theme;
use crate::tool_dialog::ProductionCheck;
use crate::tooltip::AppTooltip as _;

pub enum PlsqlDebuggerEvent {
    /// Open a new query tab holding this caller block, with the debugger
    /// beside it carrying this one's code and breakpoints.
    OpenCaller(String),
    /// Put this program through the checks and questions a normal run gets,
    /// then answer with [`PlsqlDebuggerPanel::reviewed`].
    ReviewRun(String),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LowerTab {
    Variables,
    Stack,
    Output,
}

/// Something that changes the server, waiting for the user's yes.
#[derive(Clone, Debug)]
enum Action {
    Start,
    Compile {
        units: Vec<(DebugUnit, String)>,
        compile: CompileFor,
        then_start: bool,
    },
}

#[derive(Clone, Debug)]
enum Question {
    /// Unlocked production: say what debugging does there.
    Production(Action),
    Compile(Action),
}

/// The levels to choose from when debug information is removed.
#[derive(Clone, Debug)]
struct LevelPrompt {
    /// Where the saved level is filed; see [`levels::place`].
    place: String,
    source: DebugSource,
    saved: Option<SavedLevel>,
}

impl LevelPrompt {
    /// The level to start from: the saved one, when debugging left a lower one.
    fn suggested(&self) -> Option<i64> {
        let saved = self.saved.as_ref()?.level;
        self.source
            .optimize_level
            .is_none_or(|now| now < saved)
            .then_some(saved)
    }

    /// Nothing to choose while the unit still has the level SQLly saved.
    fn needs_answer(&self) -> bool {
        self.saved.as_ref().map(|saved| saved.level) != self.source.optimize_level
            || self.saved.is_none()
    }
}

/// Write down the level each unit has now, before a debug compile can change
/// it. Without that, nothing is compiled. The server answers first: nothing
/// waits between reading the file and writing it.
async fn remember_levels<F>(
    path: &Path,
    place: &str,
    units: &[(DebugUnit, String)],
    load: impl Fn(DebugUnit) -> F,
) -> StudioResult<()>
where
    F: Future<Output = StudioResult<Vec<DebugSource>>>,
{
    let mut sources = Vec::new();
    for (unit, _) in units {
        let found = load(unit.clone()).await?;
        sources.extend(found.into_iter().filter(|source| source.unit == *unit));
    }
    let now = chrono::Utc::now();
    Levels::update(path, |levels| {
        for source in &sources {
            levels.remember(place, source, now);
        }
    })
}

type SourceLine = (String, Vec<(std::ops::Range<usize>, SyntaxTokenKind)>);

const MIN_SOURCE: f32 = 120.0;
const MIN_LOWER: f32 = 110.0;
const DEFAULT_LOWER: f32 = 220.0;

pub struct PlsqlDebuggerPanel {
    model: DebuggerModel,
    editor: Entity<SqlEditor>,
    profile: Option<ConnectionProfile>,
    production: Option<ProductionCheck>,
    /// Production was confirmed for this panel's connection.
    production_confirmed: bool,
    focus: FocusHandle,
    /// Dropping it stops the program and rolls back.
    debugger: Option<Arc<PlsqlDebugger>>,
    question: Option<Question>,
    /// The program sent for review. Only this text may start.
    in_review: Option<String>,
    problem: Option<DisplayMessage>,
    /// Why the file with the saved levels cannot be read. It is never written
    /// over; the user can rename it.
    unread_levels: Option<DisplayMessage>,
    levels_path: PathBuf,
    /// For the unit whose debug information is to go.
    level_prompt: Option<LevelPrompt>,
    /// A compile is running. It cannot be taken back, so Stop only keeps the
    /// program from starting after it.
    compiling: bool,
    start_after_compile: bool,
    stop_at_start: bool,
    stop_on_exception: bool,
    /// The block as it was sent; stops in it refer to these lines.
    running_block: String,
    program: Program,
    program_revision: u64,
    lower_tab: LowerTab,
    lower_height: f32,
    drag: Option<(f32, f32)>,
    source_scroll: UniformListScrollHandle,
    lines: std::cell::RefCell<Option<(String, std::rc::Rc<Vec<SourceLine>>)>>,
    unit_input: Entity<InputState>,
    watch_input: Entity<InputState>,
    value_input: Entity<InputState>,
    /// The variable whose value is being edited.
    editing: Option<VariableRef>,
    /// Distinguishes this run's late answers from the next run's.
    generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PlsqlDebuggerEvent> for PlsqlDebuggerPanel {}

impl PlsqlDebuggerPanel {
    pub fn new(
        editor: Entity<SqlEditor>,
        profile: Option<ConnectionProfile>,
        production: Option<ProductionCheck>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |key: &'static str, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(localization::input_placeholder(window, cx, key))
            })
        };
        let unit_input = input("plsql_debugger.source.open_placeholder", cx);
        let watch_input = input("plsql_debugger.variables.watch_placeholder", cx);
        let value_input = input("plsql_debugger.variables.value_placeholder", cx);
        let enter = |event: &InputEvent| matches!(event, InputEvent::PressEnter { .. });
        let subscriptions = vec![
            cx.observe(&editor, |this, _, cx| this.sync_program(cx)),
            cx.subscribe_in(&unit_input, window, move |this, _, event, window, cx| {
                if enter(event) {
                    this.open_typed_unit(window, cx);
                }
            }),
            cx.subscribe_in(&watch_input, window, move |this, _, event, window, cx| {
                if enter(event) {
                    this.add_typed_watch(window, cx);
                }
            }),
            cx.subscribe_in(&value_input, window, move |this, _, event, _, cx| {
                if enter(event) {
                    this.assign_typed_value(cx);
                }
            }),
        ];
        let mut panel = Self {
            model: DebuggerModel::default(),
            editor,
            profile,
            production,
            production_confirmed: false,
            focus: cx.focus_handle(),
            debugger: None,
            question: None,
            in_review: None,
            problem: None,
            unread_levels: None,
            levels_path: crate::preferences::plsql_levels_path(),
            level_prompt: None,
            compiling: false,
            start_after_compile: false,
            stop_at_start: true,
            stop_on_exception: true,
            running_block: String::new(),
            program: Program::Empty,
            program_revision: u64::MAX,
            lower_tab: LowerTab::Variables,
            lower_height: DEFAULT_LOWER,
            drag: None,
            source_scroll: UniformListScrollHandle::new(),
            lines: Default::default(),
            unit_input,
            watch_input,
            value_input,
            editing: None,
            generation: 0,
            _subscriptions: subscriptions,
        };
        panel.sync_program(cx);
        panel.load_called_units(cx);
        panel
    }

    pub fn available_for(profile: Option<&ConnectionProfile>) -> bool {
        profile.is_some_and(|p| p.database_type == DatabaseType::Oracle)
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Sources, breakpoints and watches, to carry over to a caller tab.
    pub fn carry_over(&self) -> DebuggerModel {
        DebuggerModel {
            sources: self.model.sources.clone(),
            shown: self.model.shown.clone(),
            line: self.model.line,
            marks: self.model.marks.clone(),
            watches: self.model.watches.clone(),
            ..Default::default()
        }
    }

    pub fn adopt(&mut self, model: DebuggerModel, cx: &mut Context<Self>) {
        self.model = model;
        cx.notify();
    }

    pub fn is_live(&self) -> bool {
        self.model.phase.is_live()
    }

    pub fn profile(&self) -> Option<&ConnectionProfile> {
        self.profile.as_ref()
    }

    pub fn editor(&self) -> &Entity<SqlEditor> {
        &self.editor
    }

    #[cfg(test)]
    pub fn running_block(&self) -> &str {
        &self.running_block
    }

    #[cfg(test)]
    pub fn problem(&self) -> Option<&DisplayMessage> {
        self.problem.as_ref()
    }

    pub fn connection_is(&self, profile: Option<&ConnectionProfile>) -> bool {
        self.profile.as_ref() == profile
    }

    /// The tab moved to another connection: a run on the old one stops, and
    /// nothing read there may pass for the new one's.
    pub fn set_connection(
        &mut self,
        profile: Option<ConnectionProfile>,
        production: Option<ProductionCheck>,
        cx: &mut Context<Self>,
    ) {
        let target = |p: &ConnectionProfile| {
            (
                p.id,
                p.server.clone(),
                p.port,
                p.database.clone(),
                p.authentication.clone(),
            )
        };
        let moved = self.profile.as_ref().map(target) != profile.as_ref().map(target);
        if self.profile != profile {
            // Its protection may have changed: ask again.
            self.production_confirmed = false;
            self.question = None;
            self.in_review = None;
        }
        self.profile = profile;
        self.production = production;
        if moved {
            self.generation += 1;
            self.debugger = None;
            self.model = DebuggerModel::default();
            self.compiling = false;
            self.problem = None;
            self.level_prompt = None;
            self.load_called_units(cx);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn pretend_paused(&mut self) {
        self.model.phase = Phase::Paused;
    }

    fn sync_program(&mut self, cx: &mut Context<Self>) {
        let revision = self.editor.read(cx).content_revision();
        if revision != self.program_revision {
            self.program_revision = revision;
            self.program = classify_program(self.editor.read(cx).text());
            cx.notify();
        }
    }

    // ---- talking to the server ---------------------------------------------

    /// Run `work` on the tokio runtime and hand its answer back to the panel,
    /// unless the panel has moved on to another connection or run.
    fn on_server<T: Send + 'static>(
        &mut self,
        work: impl Future<Output = StudioResult<T>> + Send + 'static,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, StudioResult<T>, &mut Context<Self>) + 'static,
    ) {
        let generation = self.generation;
        let (send, answer) = tokio::sync::oneshot::channel();
        crate::tokio_handle().spawn(async move {
            // Tests reach no server, and an answer from this other thread
            // would wake their panel at a random moment, even after its end.
            if cfg!(test) {
                std::future::pending::<()>().await;
            }
            // Nobody waiting means the panel is gone; dropping the answer
            // drops a debugger in it, which stops the program.
            let _ = send.send(work.await);
        });
        cx.spawn(async move |this, cx| {
            let result = answer.await.unwrap_or(Err(StudioError::QueryCancelled));
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    done(this, result, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Fetch the code this tab defines or calls, so breakpoints can be set
    /// before the first run. Names that are not found are not a problem.
    fn load_called_units(&mut self, cx: &mut Context<Self>) {
        const MAX_LOOKUPS: usize = 6;
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let names = match &self.program {
            Program::Definition { owner, name, .. } => vec![(owner.clone(), name.clone())],
            Program::Runnable => {
                sqlly_intel::oracle::scope::called_units(self.editor.read(cx).text())
            }
            Program::Empty | Program::Refused(_) => Vec::new(),
        };
        if names.is_empty() {
            return;
        }
        let work = async move {
            let mut found: Vec<DebugSource> = Vec::new();
            for (owner, name) in names.into_iter().take(MAX_LOOKUPS) {
                if let Ok(sources) = load_debug_source(&profile, owner.as_deref(), &name).await {
                    found.extend(sources);
                }
            }
            Ok(found)
        };
        self.on_server(
            work,
            cx,
            |this, found: StudioResult<Vec<DebugSource>>, _| {
                let found = found.unwrap_or_default();
                let first = found.first().map(|source| source.unit.clone());
                for source in found {
                    this.model.put_source(source);
                }
                if let Some(unit) = first
                    && this.model.shown == Place::Block
                    && !this.model.phase.is_live()
                {
                    this.model.show(Place::Unit(unit));
                }
            },
        );
    }

    fn open_unit(
        &mut self,
        owner: Option<String>,
        name: String,
        then_read: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile.clone() else {
            return self.fail(not_connected());
        };
        self.problem = None;
        self.on_server(
            async move { load_debug_source(&profile, owner.as_deref(), &name).await },
            cx,
            move |this, found, cx| match found {
                Ok(found) => {
                    let first = found.first().map(|source| source.unit.clone());
                    for source in found {
                        this.model.put_source(source);
                    }
                    this.report_changed_code();
                    if then_read {
                        this.scroll_to_line();
                        this.read_variables(cx);
                    } else if let Some(unit) = first {
                        this.model.show(Place::Unit(unit));
                    }
                }
                // The call stack still shows where the program is.
                Err(_) if then_read => this.read_variables(cx),
                Err(error) => this.fail(error.message()),
            },
        );
    }

    fn open_typed_unit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.unit_input.read(cx).value().trim().to_string();
        let key = |part: &str| sqlly_intel::query::oracle_plsql::plsql_name_key(part.trim());
        let (owner, name) = match typed.split_once('.') {
            Some((owner, name)) => (Some(key(owner)), key(name)),
            None => (None, key(&typed)),
        };
        if name.is_empty() {
            return;
        }
        self.unit_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.open_unit(owner, name, false, cx);
        cx.notify();
    }

    fn fail(&mut self, message: DisplayMessage) {
        self.problem = Some(message);
    }

    // ---- starting ----------------------------------------------------------

    /// The connection to write on, and whether it is production; or why it may
    /// not be written on right now.
    fn writable(
        &self,
        cx: &mut Context<Self>,
    ) -> Result<(ConnectionProfile, bool), DisplayMessage> {
        let Some(profile) = self.profile.clone() else {
            return Err(not_connected());
        };
        // The panel hears of edited settings only while its tab is the active
        // one, so ask the store, which answers from memory.
        let store = crate::connection::ConnectionStore::global();
        let Some(saved) = store.get(profile.id.0) else {
            return Err(localization::deferred_text(
                "plsql_debugger.problem.connection_deleted",
            ));
        };
        if [&profile, &saved].iter().any(|p| {
            matches!(
                p.route,
                sqlly_core::connection::ConnectionRoute::ViaRelay { .. }
            )
        }) {
            return Err(localization::deferred_text(
                "plsql_debugger.problem.relay_connection",
            ));
        }
        // The client, project and environment can protect it too.
        let safety = crate::mutation_review::SafetyFeatures::effective_for_profile(&saved, store);
        let mut decision = self
            .production
            .as_ref()
            .map_or(ProductionDecision::NotProduction, |check| check(cx));
        if safety.is_production && decision == ProductionDecision::NotProduction {
            decision = ProductionDecision::ReadOnly;
        }
        let production = decision != ProductionDecision::NotProduction;
        let unlocked = decision == ProductionDecision::WritesUnlocked;
        let mut protected = profile.clone();
        protected.block_all_but_select |= saved.block_all_but_select || safety.only_allow_select;
        protected.enforce_read_only |= saved.enforce_read_only;
        protected.auto_wrap_rollback |=
            saved.auto_wrap_rollback || safety.use_outer_transaction_rollback_scope;
        protected.require_approved_changes |= safety.require_approved_changes;
        if let Some(refusal) = debug_refusal(&protected, production, unlocked) {
            // Only the production lock can be lifted from here, so say how.
            return Err(if debug_refusal(&protected, false, false).is_none() {
                localization::deferred_text("plsql_debugger.problem.production_locked")
            } else {
                refusal.message()
            });
        }
        Ok((profile, production))
    }

    /// The one way to anything that writes: refuse, ask, or do it.
    fn request(&mut self, action: Action, cx: &mut Context<Self>) {
        self.problem = None;
        self.question = None;
        let (profile, production) = match self.writable(cx) {
            Ok(allowed) => allowed,
            Err(message) => return self.fail(message),
        };
        if production && !self.production_confirmed {
            self.question = Some(Question::Production(action));
            return;
        }
        match action {
            Action::Start => self.refresh_and_start(profile, cx),
            compile @ Action::Compile { .. } => self.question = Some(Question::Compile(compile)),
        }
    }

    /// Fetch the known code again before a start: someone may have recompiled
    /// it, and breakpoints and debug information go by what is stored now.
    fn refresh_and_start(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        let mut names: Vec<(String, String)> = Vec::new();
        for source in &self.model.sources {
            let name = (source.unit.owner.clone(), source.unit.name.clone());
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return self.compile_or_review(cx);
        }
        self.model.phase = Phase::Starting;
        let work = async move {
            let mut found = Vec::new();
            for (owner, name) in names {
                let sources = load_debug_source(&profile, Some(&owner), &name).await;
                found.push(((owner, name), sources));
            }
            Ok(found)
        };
        self.on_server(work, cx, |this, found: StudioResult<Vec<_>>, cx| {
            this.model.phase = Phase::Idle;
            for ((owner, name), sources) in found.unwrap_or_default() {
                match sources {
                    Ok(sources) => {
                        for source in sources {
                            this.model.put_source(source);
                        }
                    }
                    Err(error) => {
                        let marked = this.model.marks.iter().any(|mark| {
                            mark.breakpoint.unit.owner == owner && mark.breakpoint.unit.name == name
                        });
                        this.model.mark_stale(&owner, &name);
                        if marked {
                            return this.fail(error.message());
                        }
                    }
                }
            }
            if !this.report_changed_code() {
                this.compile_or_review(cx);
            }
        });
    }

    fn compile_or_review(&mut self, cx: &mut Context<Self>) {
        let units = self.model.units_to_compile();
        if !units.is_empty() {
            self.question = Some(Question::Compile(Action::Compile {
                units,
                compile: CompileFor::Debugging,
                then_start: true,
            }));
            return;
        }
        let program = self.editor.read(cx).text().to_string();
        self.in_review = Some(program.clone());
        cx.emit(PlsqlDebuggerEvent::ReviewRun(program));
    }

    /// The answer to [`PlsqlDebuggerEvent::ReviewRun`]: start it, or say why
    /// not.
    pub fn reviewed(
        &mut self,
        program: &str,
        answer: Result<(), DisplayMessage>,
        cx: &mut Context<Self>,
    ) {
        if self.in_review.as_deref() != Some(program) || self.model.phase.is_live() {
            return;
        }
        let Some(program) = self.in_review.take() else {
            return;
        };
        // The connection may have been locked while the question was open.
        match answer.and_then(|()| self.writable(cx)) {
            Ok((profile, _)) => self.launch(profile, program, cx),
            Err(message) => self.fail(message),
        }
        cx.notify();
    }

    /// Say that code under a breakpoint changed, once.
    fn report_changed_code(&mut self) -> bool {
        let units = std::mem::take(&mut self.model.changed_units);
        if units.is_empty() {
            return false;
        }
        self.fail(localization::deferred(
            "plsql_debugger.problem.code_changed",
            &[("units", units.join(", "))],
        ));
        true
    }

    pub(crate) fn answer_yes(&mut self, cx: &mut Context<Self>) {
        let question = self.question.take();
        if question.is_some() && self.model.phase.is_live() {
            self.fail(still_running());
            return cx.notify();
        }
        match question {
            Some(Question::Production(action)) => {
                self.production_confirmed = true;
                self.request(action, cx);
            }
            // The connection may have been locked since the question came up.
            Some(Question::Compile(Action::Compile {
                units,
                compile,
                then_start,
            })) => match self.writable(cx) {
                Ok((profile, _)) => self.compile(profile, units, compile, then_start, cx),
                Err(message) => self.fail(message),
            },
            Some(Question::Compile(Action::Start)) | None => {}
        }
        cx.notify();
    }

    /// Read the unit's level as it is now, so the question can name the one
    /// it goes back to.
    fn ask_to_remove_debug_info(&mut self, target: (DebugUnit, String), cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            return self.fail(not_connected());
        };
        let unit = target.0.clone();
        let work = async move {
            let sources = load_debug_source(&profile, Some(&unit.owner), &unit.name).await?;
            // Without the name no saved level can be looked up, which is no
            // reason to keep debug code: the user picks the level.
            let database = database_name(&profile).await;
            Ok((removal_place(&profile, database), sources))
        };
        self.on_server(work, cx, move |this, found, cx| {
            this.offer_removal(target, found, cx)
        });
    }

    fn offer_removal(
        &mut self,
        target: (DebugUnit, String),
        found: StudioResult<(Option<String>, Vec<DebugSource>)>,
        cx: &mut Context<Self>,
    ) {
        let (place, sources) = match found {
            Ok(found) => found,
            Err(error) => {
                self.model.mark_stale(&target.0.owner, &target.0.name);
                return self.fail(error.message());
            }
        };
        for source in sources {
            self.model.put_source(source);
        }
        if self.model.phase.is_live() {
            return;
        }
        // Leaving debug code in place is worse than an unknown level, so an
        // unreadable file does not stop this.
        let (levels, unread) = match Levels::load(&self.levels_path) {
            Ok(levels) => (levels, None),
            Err(message) => (Levels::default(), Some(message)),
        };
        self.unread_levels = unread;
        self.level_prompt = self.model.source(&target.0).map(|source| LevelPrompt {
            saved: place
                .as_ref()
                .and_then(|place| levels.saved(place, source).cloned()),
            source: source.clone(),
            place: place.unwrap_or_default(),
        });
        let level = self.level_prompt.as_ref().and_then(LevelPrompt::suggested);
        let remove = Action::Compile {
            units: vec![target],
            compile: CompileFor::Use { level },
            then_start: false,
        };
        self.request(remove, cx);
    }

    fn choose_level(&mut self, level: Option<i64>, cx: &mut Context<Self>) {
        if let Some(Question::Compile(Action::Compile { compile, .. })) = &mut self.question
            && *compile != CompileFor::Debugging
        {
            *compile = CompileFor::Use { level };
            cx.notify();
        }
    }

    fn rename_levels_file(&mut self, cx: &mut Context<Self>) {
        match levels::rename_aside(&self.levels_path) {
            Ok(_) => {
                self.unread_levels = None;
                self.problem = None;
            }
            Err(error) => self.fail(StudioError::from(error).message()),
        }
        cx.notify();
    }

    fn compile(
        &mut self,
        profile: ConnectionProfile,
        units: Vec<(DebugUnit, String)>,
        compile: CompileFor,
        then_start: bool,
        cx: &mut Context<Self>,
    ) {
        if self.model.phase.is_live() {
            return self.fail(still_running());
        }
        if compile == CompileFor::Debugging
            && let Err(message) = Levels::load(&self.levels_path)
        {
            self.unread_levels = Some(message);
            return self.fail(localization::deferred_text(
                "plsql_debugger.levels.not_compiled",
            ));
        }
        self.model.phase = Phase::Starting;
        self.compiling = true;
        self.start_after_compile = then_start;
        let path = self.levels_path.clone();
        // An unreadable file was reported with the question, and stays as it is.
        let to_forget = self
            .level_prompt
            .take()
            .filter(|_| compile != CompileFor::Debugging && self.unread_levels.is_none());
        let work = async move {
            if compile == CompileFor::Debugging {
                let database = database_name(&profile).await.map_err(level_not_saved)?;
                let place = levels::place(&profile, &database);
                let load = |unit: DebugUnit| {
                    let profile = &profile;
                    async move { load_debug_source(profile, Some(&unit.owner), &unit.name).await }
                };
                remember_levels(&path, &place, &units, load)
                    .await
                    .map_err(level_not_saved)?;
            }
            let compiled = compile_units(&profile, &units, compile).await;
            let forgotten = match &compiled {
                Ok(()) => forget_level(&path, to_forget.as_ref()),
                Err(_) => Ok(()),
            };
            let (mut sources, mut unread) = (Vec::new(), Ok(()));
            for (unit, _) in &units {
                match load_debug_source(&profile, Some(&unit.owner), &unit.name).await {
                    Ok(found) => sources.extend(found),
                    Err(error) => unread = Err(error),
                }
            }
            Ok((compiled_result(compiled, forgotten, unread), sources))
        };
        self.on_server(work, cx, move |this, result, cx| {
            this.model.phase = Phase::Idle;
            this.compiling = false;
            match result {
                Ok((compiled, sources)) => {
                    for source in sources {
                        this.model.put_source(source);
                    }
                    if compiled.is_ok() && this.report_changed_code() {
                        return;
                    }
                    match compiled {
                        Ok(()) if this.start_after_compile => this.request(Action::Start, cx),
                        Ok(()) => {}
                        Err(error) => this.fail(error.message()),
                    }
                }
                Err(error) => this.fail(error.message()),
            }
        });
    }

    fn launch(&mut self, profile: ConnectionProfile, program: String, cx: &mut Context<Self>) {
        self.running_block = program;
        // A late yes must not compile under the running program.
        self.question = None;
        self.level_prompt = None;
        self.model.begin();
        self.lower_tab = LowerTab::Variables;
        self.editing = None;
        self.generation += 1;
        let launch = DebugLaunch {
            program: self.running_block.clone(),
            breakpoints: self
                .model
                .marks
                .iter()
                .map(|m| m.breakpoint.clone())
                .collect(),
            stop_at_start: self.stop_at_start,
            stop_on_exception: self.stop_on_exception,
        };
        self.on_server(
            async move { PlsqlDebugger::start(&profile, launch).await },
            cx,
            |this, started, cx| match started {
                Ok((debugger, mut events)) => {
                    this.debugger = Some(Arc::new(debugger));
                    let generation = this.generation;
                    cx.spawn(async move |this, cx| {
                        while let Some(event) = events.recv().await {
                            let more = this.update(cx, |this, cx| {
                                let current = this.generation == generation;
                                if current {
                                    this.on_event(event, cx);
                                }
                                current
                            });
                            if !more.unwrap_or(false) {
                                return;
                            }
                        }
                        // The last event always closes the run.
                        let _ = this.update(cx, |this, cx| {
                            if this.generation == generation && this.model.phase.is_live() {
                                let lost = localization::deferred_text(
                                    "services.plsql_debug.ended_without_answer",
                                );
                                this.on_event(DebugEvent::Lost(lost), cx);
                            }
                        });
                    })
                    .detach();
                }
                Err(error) => {
                    this.model.abandon();
                    this.fail(error.message());
                }
            },
        );
    }

    fn on_event(&mut self, event: DebugEvent, cx: &mut Context<Self>) {
        match &event {
            DebugEvent::Lost(message) => {
                self.problem = Some(message.clone());
                self.debugger = None;
            }
            DebugEvent::Closed { .. } => self.debugger = None,
            DebugEvent::Ended { output, .. } if !output.is_empty() => {
                self.lower_tab = LowerTab::Output;
            }
            DebugEvent::Running => self.editing = None,
            _ => {}
        }
        for effect in self.model.apply(event) {
            self.perform(effect, cx);
        }
        self.scroll_to_line();
        cx.notify();
    }

    fn perform(&mut self, effect: Effect, cx: &mut Context<Self>) {
        match effect {
            Effect::LoadSource(unit) => self.open_unit(Some(unit.owner), unit.name, true, cx),
            Effect::RefreshSource(unit) => self.refresh_unit(unit, cx),
            Effect::ReadVariables => self.read_variables(cx),
            Effect::ClearTemporary(breakpoint) => self.with_debugger(|d| {
                d.clear_breakpoint(breakpoint);
            }),
            Effect::CannotRunTo(status) => {
                self.fail(DisplayMessage::raw(text::breakpoint(Some(status))));
            }
        }
    }

    fn refresh_unit(&mut self, unit: DebugUnit, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let name = unit.clone();
        self.on_server(
            async move { load_debug_source(&profile, Some(&name.owner), &name.name).await },
            cx,
            move |this, found, cx| {
                // The code already shown stays when it cannot be read again,
                // marked as possibly old.
                if found.is_err() {
                    this.model.mark_stale(&unit.owner, &unit.name);
                }
                let text = |this: &Self| this.model.source(&unit).map(|s| s.text.clone());
                let before = text(this);
                for source in found.unwrap_or_default() {
                    this.model.put_source(source);
                }
                if text(this) != before {
                    this.report_changed_code();
                    this.read_variables(cx);
                }
            },
        );
    }

    fn with_debugger(&self, act: impl FnOnce(&PlsqlDebugger)) {
        if let Some(debugger) = &self.debugger {
            act(debugger);
        }
    }

    fn read_variables(&mut self, cx: &mut Context<Self>) {
        let (Some(debugger), Some(frame)) = (self.debugger.clone(), self.model.current_frame())
        else {
            return;
        };
        let frame = frame.clone();
        let names = self.model.variables_to_read(&self.running_block);
        cx.spawn(async move |this, cx| {
            let values = debugger.values(&frame, names.clone()).await;
            drop(debugger);
            let _ = this.update(cx, |this, cx| {
                if this.model.current_frame() == Some(&frame) {
                    this.model.set_values(names, values);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---- commands ----------------------------------------------------------

    pub fn run_command(
        &mut self,
        command: DebugCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paused = self.model.phase == Phase::Paused;
        let resumes = matches!(
            command,
            DebugCommand::Continue
                | DebugCommand::StepOver
                | DebugCommand::StepInto
                | DebugCommand::StepOut
                | DebugCommand::RunToCursor
        );
        // Going on runs more of the program, so a connection locked since it
        // stopped keeps it where it is. Stop always works.
        if paused && resumes {
            self.problem = None;
            if let Err(message) = self.writable(cx) {
                self.fail(message);
                return cx.notify();
            }
        }
        match command {
            DebugCommand::Continue if !self.model.phase.is_live() => self.start(cx),
            DebugCommand::Continue if paused => self.with_debugger(|d| d.step(Step::Run)),
            DebugCommand::StepOver if paused => self.with_debugger(|d| d.step(Step::Over)),
            DebugCommand::StepInto if paused => self.with_debugger(|d| d.step(Step::Into)),
            DebugCommand::StepOut if paused => self.with_debugger(|d| d.step(Step::Out)),
            DebugCommand::RunToCursor if paused => {
                // A breakpoint of the user's that Oracle refused stops nothing.
                if let Some(refused) = self
                    .model
                    .marks_on(self.model.line)
                    .and_then(|mark| mark.status)
                    .filter(|status| *status != BreakpointStatus::Set)
                {
                    self.fail(DisplayMessage::raw(text::breakpoint(Some(refused))));
                    return cx.notify();
                }
                match self.model.run_to_line() {
                    Some(breakpoint) => self.with_debugger(|d| d.run_to(breakpoint)),
                    None => self.fail(self.no_breakpoint_here()),
                }
            }
            DebugCommand::ToggleBreakpoint => self.toggle_breakpoint(window, cx),
            DebugCommand::AddWatch => self.watch_selection(window, cx),
            DebugCommand::Stop => self.stop(),
            _ => {}
        }
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.sync_program(cx);
        match &self.program {
            Program::Runnable => self.request(Action::Start, cx),
            Program::Refused(why) => self.fail(why.clone()),
            Program::Empty => self.fail(localization::deferred_text(
                "plsql_debugger.problem.nothing_to_run",
            )),
            Program::Definition { .. } => self.fail(localization::deferred_text(
                "plsql_debugger.problem.needs_a_caller",
            )),
        }
    }

    fn stop(&mut self) {
        match self.model.phase {
            Phase::Deciding => self.with_debugger(|d| d.finish(false)),
            Phase::Starting if self.compiling => self.start_after_compile = false,
            // The sessions are still opening: dropping the answer stops them.
            Phase::Starting => {
                self.generation += 1;
                self.model.abandon();
            }
            _ => self.with_debugger(PlsqlDebugger::stop),
        }
    }

    /// Commit is a write like any other: a connection locked since the program
    /// ran keeps it waiting. Rolling back is always allowed.
    fn commit(&mut self, cx: &mut Context<Self>) {
        match self.writable(cx) {
            Ok(_) => self.with_debugger(|d| d.finish(true)),
            Err(message) => self.fail(message),
        }
        cx.notify();
    }

    /// From the viewer, the picked line. From the editor, the caret's line in
    /// the code the tab defines, when the server stores the same code.
    fn toggle_breakpoint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_editor = !self.focus.contains_focused(window, cx);
        if from_editor && let Program::Definition { owner, name, .. } = &self.program {
            let (text, cursor) = {
                let editor = self.editor.read(cx);
                (editor.text().to_string(), editor.cursor())
            };
            let start = sqlly_intel::oracle::scope::stored_source_start(&text);
            let unit = self
                .model
                .sources
                .iter()
                .find(|s| {
                    s.unit.name == *name
                        && owner.as_ref().is_none_or(|owner| s.unit.owner == *owner)
                        && same_code(&text[start..], &s.text)
                })
                .map(|s| s.unit.clone());
            let Some(unit) = unit.filter(|_| cursor >= start) else {
                return self.fail(localization::deferred_text(
                    "plsql_debugger.problem.code_differs",
                ));
            };
            self.model.show(Place::Unit(unit));
            self.model.line = text[start..cursor].matches('\n').count() + 1;
            self.scroll_to_line();
        }
        self.toggle_breakpoint_on(self.model.line);
    }

    fn toggle_breakpoint_on(&mut self, line: usize) {
        match self.model.toggle_breakpoint(line) {
            Some((breakpoint, true)) => self.with_debugger(|d| d.set_breakpoint(breakpoint)),
            Some((breakpoint, false)) => self.with_debugger(|d| d.clear_breakpoint(breakpoint)),
            None => self.fail(self.no_breakpoint_here()),
        }
    }

    fn no_breakpoint_here(&self) -> DisplayMessage {
        let wrapped = matches!(&self.model.shown, Place::Unit(unit)
            if self.model.source(unit).is_some_and(|source| source.wrapped));
        localization::deferred_text(if wrapped {
            "plsql_debugger.source.wrapped"
        } else {
            "plsql_debugger.problem.no_breakpoint_here"
        })
    }

    fn remove_breakpoint(&mut self, breakpoint: &Breakpoint) {
        self.model.marks.retain(|m| m.breakpoint != *breakpoint);
        self.with_debugger(|d| d.clear_breakpoint(breakpoint.clone()));
    }

    fn watch_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.editor.read(cx).selected_text();
        self.lower_tab = LowerTab::Variables;
        match selected.filter(|s| !s.trim().is_empty() && !s.contains('\n')) {
            Some(name) if self.model.add_watch(&name) => self.read_variables(cx),
            _ => self
                .watch_input
                .update(cx, |input, cx| input.focus(window, cx)),
        }
    }

    fn add_typed_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.watch_input.read(cx).value().to_string();
        if self.model.add_watch(&typed) {
            self.watch_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.read_variables(cx);
        }
        cx.notify();
    }

    fn edit_value(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.model.rows.get(at) else {
            return;
        };
        self.editing = Some(row.variable.clone());
        self.problem = None;
        self.value_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn assign_typed_value(&mut self, cx: &mut Context<Self>) {
        if let Err(message) = self.writable(cx) {
            self.fail(message);
            return cx.notify();
        }
        let (Some(variable), Some(debugger), Some(frame)) = (
            self.editing.clone(),
            self.debugger.clone(),
            self.model.current_frame().cloned(),
        ) else {
            return;
        };
        let value = self.value_input.read(cx).value().to_string();
        if value.trim().is_empty() {
            return;
        }
        self.problem = None;
        cx.spawn(async move |this, cx| {
            let result = debugger.assign(&frame, &variable, &value).await;
            drop(debugger);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.editing = None;
                        this.read_variables(cx);
                    }
                    Err(error) => this.fail(error.message()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_frame(&mut self, at: usize, cx: &mut Context<Self>) {
        self.model.frame = at;
        self.editing = None;
        if let Some(effect) = self.model.follow_frame() {
            self.perform(effect, cx);
        }
        self.scroll_to_line();
        cx.notify();
    }

    fn show(&mut self, place: Place, cx: &mut Context<Self>) {
        self.model.show(place);
        if let Some(line) = self.model.execution_line() {
            self.model.line = line;
        }
        self.scroll_to_line();
        cx.notify();
    }

    fn scroll_to_line(&self) {
        if self.model.line > 0 {
            self.source_scroll
                .scroll_to_item(self.model.line - 1, ScrollStrategy::Center);
        }
    }

    // ---- render ------------------------------------------------------------

    fn small_text(&self) -> gpui::Pixels {
        px(Theme::font_size_ratio(0.85))
    }

    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let (status, color) = match (&self.model.stop, &self.model.outcome) {
            (Some(stop), _) => (text::stop(self.model.stop_reason(stop)), Theme::warning()),
            (None, Some(outcome)) if !self.model.phase.is_live() => (
                text::outcome(outcome, self.model.transaction_ended),
                if self.model.transaction_ended {
                    Theme::warning()
                } else {
                    Theme::text_dim()
                },
            ),
            _ => (text::phase(self.model.phase), Theme::text_dim()),
        };
        let close = localization::text("plsql_debugger.panel.close_tooltip");
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .px(px(s(12.0)))
            .py(px(s(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(s(2.0)))
                    .child(localization::text("plsql_debugger.panel.title"))
                    .child(
                        div()
                            .whitespace_normal()
                            .text_size(self.small_text())
                            .text_color(color)
                            .child(status),
                    ),
            )
            .child(
                Button::new("plsql-debugger-close")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .accessibility_label(close.clone())
                    .app_tooltip_text(close)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PlsqlDebuggerEvent::Closed))),
            )
    }

    fn command_button(
        &self,
        id: &'static str,
        label: String,
        command: DebugCommand,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let command_id = keys::COMMANDS
            .iter()
            .find(|(_, c)| *c == command)
            .map_or("", |(id, _)| *id);
        let hint = crate::keybindings::shortcut_hint(command_id);
        let tooltip = if hint.is_empty() {
            label.clone()
        } else {
            format!("{label} ({hint})")
        };
        Button::new(id)
            .label(label)
            .outline()
            .small()
            .disabled(!enabled)
            .app_tooltip_text(tooltip)
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus, cx);
                this.run_command(command, window, cx);
            }))
    }

    fn render_controls(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let phase = self.model.phase;
        let paused = phase == Phase::Paused;
        let idle = !phase.is_live();
        let run = localization::text(if idle {
            "plsql_debugger.toolbar.start"
        } else {
            "plsql_debugger.toolbar.continue"
        });
        // A refused program keeps Start, which says why.
        let runnable = idle
            && matches!(self.program, Program::Runnable | Program::Refused(_))
            && self.profile.is_some();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .child(self.command_button(
                "plsql-debugger-run",
                run,
                DebugCommand::Continue,
                runnable || paused,
                cx,
            ))
            .child(self.command_button(
                "plsql-debugger-over",
                localization::text("plsql_debugger.toolbar.step_over"),
                DebugCommand::StepOver,
                paused,
                cx,
            ))
            .child(self.command_button(
                "plsql-debugger-into",
                localization::text("plsql_debugger.toolbar.step_into"),
                DebugCommand::StepInto,
                paused,
                cx,
            ))
            .child(self.command_button(
                "plsql-debugger-out",
                localization::text("plsql_debugger.toolbar.step_out"),
                DebugCommand::StepOut,
                paused,
                cx,
            ))
            .child(self.command_button(
                "plsql-debugger-to-line",
                localization::text("plsql_debugger.toolbar.run_to_line"),
                DebugCommand::RunToCursor,
                paused && self.model.line > 0,
                cx,
            ))
            .child(self.command_button(
                "plsql-debugger-stop",
                localization::text("plsql_debugger.toolbar.stop"),
                DebugCommand::Stop,
                phase.is_live() && phase != Phase::Deciding,
                cx,
            ))
            .child(
                Checkbox::new("plsql-debugger-at-start")
                    .small()
                    .label(localization::text("plsql_debugger.toolbar.stop_at_start"))
                    .checked(self.stop_at_start)
                    .disabled(!idle)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.stop_at_start = *checked;
                        cx.notify();
                    })),
            )
            .child(
                Checkbox::new("plsql-debugger-exceptions")
                    .small()
                    .label(localization::text(
                        "plsql_debugger.toolbar.stop_on_exceptions",
                    ))
                    .checked(self.stop_on_exception)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.stop_on_exception = *checked;
                        this.with_debugger(|d| d.stop_on_exception(*checked));
                        cx.notify();
                    })),
            )
    }

    /// A framed notice with its buttons.
    fn notice(&self, title: String, body: Option<String>, buttons: Vec<Button>) -> Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .mx(px(s(12.0)))
            .mb(px(s(6.0)))
            .p(px(s(8.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(4.0)))
            .child(div().whitespace_normal().child(title))
            .children(body.map(|body| {
                div()
                    .whitespace_normal()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(body)
            }))
            .when(!buttons.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(s(6.0)))
                        .children(buttons),
                )
            })
    }

    /// What SQLly saved and when, and the levels to pick from. The unit may
    /// have been recompiled by others since, so nothing more is claimed.
    fn render_level_prompt(
        &self,
        prompt: &LevelPrompt,
        chosen: Option<i64>,
        cx: &mut Context<Self>,
    ) -> Div {
        let now = prompt.source.optimize_level;
        let button = |level: Option<i64>, label: String| {
            let shown = level.map_or("keep".to_string(), |level| level.to_string());
            Button::new(format!("plsql-debugger-level-{shown}"))
                .debug_selector(move || format!("plsql-level-{shown}"))
                .label(label)
                .small()
                .chosen(chosen == level)
                .on_click(cx.listener(move |this, _, _, cx| this.choose_level(level, cx)))
        };
        let keep = match now {
            Some(now) => {
                localization::format("plsql_debugger.levels.keep", &[("level", now.to_string())])
            }
            None => localization::text("plsql_debugger.levels.keep_unknown"),
        };
        let mut buttons = vec![button(None, keep)];
        for level in (0..=3).filter(|level| Some(*level) != now) {
            let label =
                localization::format("plsql_debugger.levels.use", &[("level", level.to_string())]);
            buttons.push(button(Some(level), label));
        }
        let title = match now {
            Some(now) => localization::format(
                "plsql_debugger.levels.choose",
                &[("level", now.to_string())],
            ),
            None => localization::text("plsql_debugger.levels.choose_unknown"),
        };
        let saved = prompt.saved.as_ref().map(|saved| {
            localization::format(
                "plsql_debugger.levels.saved",
                &[("level", saved.level.to_string()), ("date", saved.date())],
            )
        });
        self.notice(title, saved, buttons)
    }

    fn render_notices(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let mut out = Vec::new();
        if let Some(problem) = &self.problem {
            out.push(
                self.notice(localization::message(problem), None, Vec::new())
                    .text_color(Theme::error()),
            );
        }
        if let Some(message) = &self.unread_levels {
            out.push(self.notice(
                localization::text("plsql_debugger.levels.unreadable"),
                Some(localization::message(message)),
                vec![
                    Button::new("plsql-debugger-rename-levels")
                        .debug_selector(|| "plsql-rename-levels".to_string())
                        .label(localization::text("plsql_debugger.levels.rename"))
                        .outline()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.rename_levels_file(cx))),
                ],
            ));
        }
        if let Some(prompt) = self.level_prompt.as_ref().filter(|p| p.needs_answer())
            && let Some(Question::Compile(Action::Compile {
                compile: CompileFor::Use { level: chosen },
                ..
            })) = &self.question
        {
            out.push(self.render_level_prompt(prompt, *chosen, cx));
        }
        if let Some(question) = &self.question {
            let (title, body, yes) = match question {
                Question::Production(_) => (
                    localization::text("plsql_debugger.production.title"),
                    localization::text("plsql_debugger.production.body"),
                    "plsql_debugger.production.confirm",
                ),
                Question::Compile(Action::Compile {
                    units,
                    compile,
                    then_start,
                }) => (
                    localization::text(if *compile == CompileFor::Debugging {
                        "plsql_debugger.compile.title"
                    } else {
                        "plsql_debugger.compile.title_without"
                    }),
                    units
                        .iter()
                        .map(|(unit, kind)| format!("{};", compile_statement(unit, kind, *compile)))
                        .chain([localization::text("plsql_debugger.compile.body")])
                        .collect::<Vec<_>>()
                        .join("\n"),
                    if *then_start {
                        "plsql_debugger.compile.confirm_and_start"
                    } else {
                        "plsql_debugger.compile.confirm"
                    },
                ),
                Question::Compile(Action::Start) => return out,
            };
            out.push(self.notice(
                title,
                Some(body),
                vec![
                    Button::new("plsql-debugger-yes")
                        .label(localization::text(yes))
                        .primary()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.answer_yes(cx))),
                    Button::new("plsql-debugger-no")
                        .label(localization::text("plsql_debugger.compile.cancel"))
                        .outline()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.question = None;
                            cx.notify();
                        })),
                ],
            ));
        }
        if self.model.phase == Phase::Deciding {
            out.push(self.notice(
                localization::text("plsql_debugger.decide.title"),
                Some(localization::text("plsql_debugger.decide.body")),
                vec![
                    Button::new("plsql-debugger-rollback")
                        .label(localization::text("plsql_debugger.decide.roll_back"))
                        .outline()
                        .small()
                        .on_click(cx.listener(|this, _, _, _| this.stop())),
                    Button::new("plsql-debugger-commit")
                        .label(localization::text("plsql_debugger.decide.commit"))
                        .outline()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.commit(cx))),
                ],
            ));
        }
        if let Program::Definition { name, routines, .. } = &self.program
            && !self.model.phase.is_live()
        {
            let buttons = routines
                .iter()
                .take(12)
                .enumerate()
                .map(|(at, routine)| {
                    let call = routine.call.clone();
                    Button::new(("plsql-debugger-call", at))
                        .label(routine.name.clone())
                        .outline()
                        .small()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PlsqlDebuggerEvent::OpenCaller(call.clone()));
                        }))
                })
                .collect();
            out.push(self.notice(
                localization::format("plsql_debugger.caller.title", &[("name", name)]),
                Some(localization::text(if routines.is_empty() {
                    "plsql_debugger.caller.trigger_body"
                } else {
                    "plsql_debugger.caller.body"
                })),
                buttons,
            ));
        }
        out
    }

    /// The code shown, as classified lines; kept until the text changes.
    fn source_lines(&self, cx: &Context<Self>) -> std::rc::Rc<Vec<SourceLine>> {
        let code = match &self.model.shown {
            Place::Unit(unit) => self
                .model
                .source(unit)
                .map(|source| source.text.clone())
                .unwrap_or_default(),
            Place::Block if self.model.phase.is_live() => self.running_block.clone(),
            Place::Block => self.editor.read(cx).text().to_string(),
        };
        let mut cache = self.lines.borrow_mut();
        if let Some((text, lines)) = cache.as_ref()
            && *text == code
        {
            return lines.clone();
        }
        let mut state = CommentState::default();
        let lines: std::rc::Rc<Vec<SourceLine>> = std::rc::Rc::new(
            code.lines()
                .map(|line| {
                    let line = line.replace('\t', "    ");
                    let (tokens, next) =
                        crate::sql_syntax::classify_line_for(DatabaseType::Oracle, &line, state);
                    state = next;
                    let spans = tokens
                        .into_iter()
                        .map(|token| (token.start..token.end, token.kind))
                        .collect();
                    (line, spans)
                })
                .collect(),
        );
        *cache = Some((code, lines.clone()));
        lines
    }

    fn render_source_bar(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let mut places = vec![Place::Block];
        places.extend(
            self.model
                .sources
                .iter()
                .map(|s| Place::Unit(s.unit.clone())),
        );
        let selected = places
            .iter()
            .position(|p| *p == self.model.shown)
            .unwrap_or(0);
        let this = cx.entity();
        let order = places.clone();
        let mut tabs = TabBar::new("plsql-debugger-sources")
            .small()
            .selected_index(selected)
            .on_click(move |index: &usize, _, app| {
                let place = order.get(*index).cloned().unwrap_or_default();
                this.update(app, |v, cx| v.show(place, cx));
            });
        for place in &places {
            tabs = tabs.child(Tab::new().label(match place {
                Place::Block => localization::text("plsql_debugger.source.block"),
                Place::Unit(unit) => unit.name.clone(),
            }));
        }
        div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(Theme::border())
            .child(
                div()
                    .id("plsql-debugger-source-tabs")
                    .overflow_x_scroll()
                    .child(tabs),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .px(px(s(12.0)))
                    .py(px(s(4.0)))
                    .child(
                        div()
                            .w(px(s(220.0)))
                            .flex_none()
                            .child(Input::new(&self.unit_input).small()),
                    )
                    .child(div().flex_1())
                    .children(self.render_debug_info(cx)),
            )
    }

    /// Whether the unit shown can be stepped through, and the way to change it.
    fn render_debug_info(&self, cx: &mut Context<Self>) -> Option<Div> {
        let Place::Unit(unit) = &self.model.shown else {
            return None;
        };
        let source = self.model.source(unit)?;
        let has_debug = source.compiled_for_debug;
        let state = match (source.valid, has_debug, source.optimize_level) {
            _ if source.wrapped => localization::text("plsql_debugger.source.wrapped"),
            (false, _, _) => localization::text("plsql_debugger.source.invalid"),
            (true, true, _) if source.is_compound_trigger() => {
                localization::text("plsql_debugger.source.compound_trigger")
            }
            (true, true, _) => localization::text("plsql_debugger.source.has_debug"),
            // Level 2 is Oracle's default; tools that debug often leave 1.
            (true, false, Some(level @ (0 | 1))) => localization::format(
                "plsql_debugger.source.low_level",
                &[("level", level.to_string())],
            ),
            (true, false, _) => localization::text("plsql_debugger.source.no_debug"),
        };
        let wrapped = source.wrapped;
        let target = (source.unit.clone(), source.program_type.clone());
        let stale = self.model.is_stale(unit);
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(6.0)))
                .when(stale, |d| {
                    d.child(
                        div()
                            .text_size(self.small_text())
                            .text_color(Theme::error())
                            .child(localization::text("plsql_debugger.source.stale")),
                    )
                })
                .child(
                    div()
                        .text_size(self.small_text())
                        .text_color(Theme::text_dim())
                        .child(state),
                )
                .when(!wrapped, |d| {
                    d.child(
                        Button::new("plsql-debugger-compile")
                            .label(localization::text(if has_debug {
                                "plsql_debugger.source.compile_without"
                            } else {
                                "plsql_debugger.source.compile_with"
                            }))
                            .outline()
                            .small()
                            .disabled(self.model.phase.is_live())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if has_debug {
                                    this.ask_to_remove_debug_info(target.clone(), cx);
                                } else {
                                    let compile = Action::Compile {
                                        units: vec![target.clone()],
                                        compile: CompileFor::Debugging,
                                        then_start: false,
                                    };
                                    this.request(compile, cx);
                                }
                                cx.notify();
                            })),
                    )
                }),
        )
    }

    fn render_source(&self, cx: &mut Context<Self>) -> AnyElement {
        let lines = self.source_lines(cx);
        if lines.is_empty() {
            return self
                .hint(localization::text("plsql_debugger.source.empty"))
                .into_any_element();
        }
        let widest = (0..lines.len())
            .max_by_key(|index| lines[*index].0.len())
            .unwrap_or_default();
        let digits = lines.len().to_string().len().max(3);
        let number_width = px(Theme::editor_font_size() * 0.65 * digits as f32);
        let can_break = matches!(self.model.shown, Place::Unit(_));
        let count = lines.len();
        let list = uniform_list(
            "plsql-debugger-source",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let execution = this.model.execution_line();
                range
                    .map(|index| {
                        this.render_line(
                            index + 1,
                            &lines[index],
                            execution,
                            can_break,
                            number_width,
                            cx,
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.source_scroll)
        .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
        .with_width_from_item(Some(widest))
        .size_full()
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::editor_font_size()));
        div()
            .flex_1()
            .min_h(px(MIN_SOURCE))
            .bg(Theme::bg())
            .border_t_1()
            .border_color(Theme::border())
            .child(list)
            .into_any_element()
    }

    fn render_line(
        &self,
        number: usize,
        line: &SourceLine,
        execution: Option<usize>,
        can_break: bool,
        number_width: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let mark = self.model.marks_on(number);
        let here = execution == Some(number);
        let (code, spans) = line;
        let mut text_row = div().flex().flex_row().whitespace_nowrap();
        let mut at = 0;
        for (range, kind) in spans {
            let (Some(gap), Some(token)) = (code.get(at..range.start), code.get(range.clone()))
            else {
                continue;
            };
            if !gap.is_empty() {
                text_row = text_row.child(gap.to_string());
            }
            text_row = text_row.child(
                div()
                    .text_color(Theme::syntax_color(*kind))
                    .child(token.to_string()),
            );
            at = range.end;
        }
        if let Some(tail) = code.get(at..).filter(|tail| !tail.is_empty()) {
            text_row = text_row.child(tail.to_string());
        }
        let broken = mark.is_some_and(|m| {
            m.status
                .is_some_and(|s| s != sqlly_engines::oracle::debug::BreakpointStatus::Set)
        });
        let dot = div()
            .size(px(s(9.0)))
            .rounded_full()
            .when(mark.is_some() && !broken, |d| d.bg(Theme::error()))
            .when(broken, |d| d.border_1().border_color(Theme::error()));
        // The whole gutter sets a breakpoint, line number included.
        let gutter = div()
            .id(("plsql-debugger-gutter", number))
            .h_full()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .when(can_break, |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(Theme::row_hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.problem = None;
                        this.model.line = number;
                        this.toggle_breakpoint_on(number);
                        cx.notify();
                    }))
            })
            .when_some(mark, |d, mark| {
                d.app_tooltip_text(text::breakpoint(mark.status))
            })
            .child(
                div()
                    .w(px(s(18.0)))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .child(dot),
            )
            .child(
                div()
                    .w(px(s(14.0)))
                    .flex_none()
                    .text_color(Theme::warning())
                    .child(if here { "▶" } else { "" }),
            )
            .child(
                div()
                    .w(number_width)
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(number.to_string()),
            );
        div()
            .id(("plsql-debugger-line", number))
            .flex()
            .flex_row()
            .items_center()
            .h(px(Theme::line_height()))
            .w_full()
            .when(self.model.line == number, |d| d.bg(Theme::row_hover()))
            .when(here, |d| d.bg(Theme::selection()))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus, cx);
                this.model.line = number;
                cx.notify();
            }))
            .child(gutter)
            .child(div().pl(px(s(10.0))).pr(px(s(12.0))).child(text_row))
            .into_any_element()
    }

    fn hint(&self, words: String) -> Div {
        div()
            .p(px(Theme::scaled(12.0)))
            .whitespace_normal()
            .text_size(self.small_text())
            .text_color(Theme::text_dim())
            .child(words)
    }

    fn render_variables(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let mono = Theme::editor_font_family();
        let mut list = div().flex().flex_col();
        if self.model.stop.is_none() {
            list = list.child(self.hint(localization::text("plsql_debugger.variables.not_paused")));
        } else if self.model.rows.is_empty() {
            list = list.child(self.hint(localization::text("plsql_debugger.variables.none")));
        }
        for (at, row) in self.model.rows.iter().enumerate() {
            let editing = self.editing.as_ref() == Some(&row.variable);
            let name = row.variable.name.clone();
            let value_color = if row.changed {
                Theme::warning()
            } else if text::is_plain(&row.value) {
                Theme::text()
            } else {
                Theme::text_dim()
            };
            let mut line = div()
                .id(("plsql-debugger-variable", at))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .px(px(s(12.0)))
                .min_h(px(Theme::line_height()))
                .hover(|d| d.bg(Theme::row_hover()))
                .child(
                    div()
                        .id(("plsql-debugger-variable-name", at))
                        .w(px(s(200.0)))
                        .flex_none()
                        .truncate()
                        .app_tooltip_text(name.clone())
                        .font_family(mono.clone())
                        .child(name.clone()),
                );
            line = if editing {
                line.child(div().flex_1().child(Input::new(&self.value_input).small()))
                    .child(
                        Button::new("plsql-debugger-assign")
                            .label(localization::text("plsql_debugger.variables.set"))
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.assign_typed_value(cx))),
                    )
                    .child(
                        Button::new("plsql-debugger-assign-cancel")
                            .label(localization::text("plsql_debugger.variables.cancel"))
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editing = None;
                                cx.notify();
                            })),
                    )
            } else {
                line.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(mono.clone())
                        .text_color(value_color)
                        .child(text::row_value(row)),
                )
                .when(row.value != DebugValue::Unavailable, |d| {
                    d.child(
                        Button::new(("plsql-debugger-change", at))
                            .label(localization::text("plsql_debugger.variables.change"))
                            .outline()
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_value(at, window, cx)
                            })),
                    )
                })
            };
            if row.watched {
                line = line.child(
                    Button::new(("plsql-debugger-unwatch", at))
                        .icon(IconName::Close)
                        .ghost()
                        .small()
                        .app_tooltip_text(localization::text(
                            "plsql_debugger.variables.remove_watch",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.model.remove_watch(&name);
                            cx.notify();
                        })),
                );
            }
            list = list.child(line);
        }
        list.child(
            div()
                .px(px(s(12.0)))
                .py(px(s(6.0)))
                .child(Input::new(&self.watch_input).small()),
        )
    }

    fn render_stack(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let mut list = div().flex().flex_col();
        match &self.model.stop {
            None => {
                list = list.child(self.hint(localization::text("plsql_debugger.stack.not_paused")));
            }
            Some(stop) => {
                for (at, frame) in stop.frames.iter().enumerate() {
                    let selected = at == self.model.frame;
                    let place = match &frame.unit {
                        Some(unit) => format!("{}.{}", unit.owner, unit.name),
                        None => localization::text("plsql_debugger.source.block"),
                    };
                    list = list.child(
                        div()
                            .id(("plsql-debugger-frame", at))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(s(8.0)))
                            .px(px(s(12.0)))
                            .min_h(px(Theme::line_height()))
                            .cursor_pointer()
                            .when(selected, |d| d.bg(Theme::selection_fill()))
                            .when(!selected, |d| d.hover(|d| d.bg(Theme::row_hover())))
                            .text_color(Theme::selection_fg(selected, Theme::text()))
                            .on_click(cx.listener(move |this, _, _, cx| this.select_frame(at, cx)))
                            .child(place)
                            .child(frame.routine.clone())
                            .child(div().flex_1())
                            .child(localization::format(
                                "plsql_debugger.stack.line",
                                &[("line", frame.line.to_string())],
                            )),
                    );
                }
                let hidden = stop.outer_calls_not_shown();
                if hidden > 0 {
                    list = list.child(self.hint(localization::format(
                        "plsql_debugger.stack.outer_not_shown",
                        &[("count", hidden.to_string())],
                    )));
                }
            }
        }
        let marks = self.model.marks.iter().enumerate().map(|(at, mark)| {
            let breakpoint = mark.breakpoint.clone();
            let place = Place::Unit(breakpoint.unit.clone());
            let line = breakpoint.line;
            div()
                .id(("plsql-debugger-mark", at))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .px(px(s(12.0)))
                .min_h(px(Theme::line_height()))
                .cursor_pointer()
                .hover(|d| d.bg(Theme::row_hover()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.model.show(place.clone());
                    this.model.line = line;
                    this.scroll_to_line();
                    cx.notify();
                }))
                .child(format!(
                    "{}.{}:{}",
                    breakpoint.unit.owner, breakpoint.unit.name, breakpoint.line
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(self.small_text())
                        .text_color(Theme::text_dim())
                        .child(text::breakpoint(mark.status)),
                )
                .child(
                    Button::new(("plsql-debugger-unmark", at))
                        .icon(IconName::Close)
                        .ghost()
                        .small()
                        .app_tooltip_text(localization::text("plsql_debugger.breakpoint.remove"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.remove_breakpoint(&breakpoint);
                            cx.notify();
                        })),
                )
        });
        let marks: Vec<_> = marks.collect();
        list.when(!marks.is_empty(), |list| {
            list.child(
                div()
                    .px(px(s(12.0)))
                    .pt(px(s(10.0)))
                    .pb(px(s(2.0)))
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(localization::text("plsql_debugger.breakpoint.heading")),
            )
            .children(marks)
        })
    }

    fn render_output(&self) -> Div {
        if self.model.output.is_empty() && !self.model.output_cut {
            return self.hint(localization::text(if self.model.phase.is_live() {
                "plsql_debugger.output.later"
            } else {
                "plsql_debugger.output.none"
            }));
        }
        div()
            .flex()
            .flex_col()
            .px(px(Theme::scaled(12.0)))
            .font_family(Theme::editor_font_family())
            .children(self.model.output.iter().map(|line| {
                div()
                    .min_h(px(Theme::line_height()))
                    .whitespace_normal()
                    .child(line.clone())
            }))
            .when(self.model.output_cut, |d| {
                d.child(
                    div()
                        .font_family(Theme::font_family())
                        .text_color(Theme::warning())
                        .child(localization::text("plsql_debugger.output.incomplete")),
                )
            })
    }

    fn render_lower(&self, cx: &mut Context<Self>) -> Div {
        const TABS: [(LowerTab, &str); 3] = [
            (LowerTab::Variables, "plsql_debugger.tabs.variables"),
            (LowerTab::Stack, "plsql_debugger.tabs.stack"),
            (LowerTab::Output, "plsql_debugger.tabs.output"),
        ];
        let this = cx.entity();
        let mut tabs = TabBar::new("plsql-debugger-lower-tabs")
            .segmented()
            .small()
            .selected_index(
                TABS.iter()
                    .position(|(tab, _)| *tab == self.lower_tab)
                    .unwrap_or(0),
            )
            .on_click(move |index: &usize, _, app| {
                let tab = TABS
                    .get(*index)
                    .map_or(LowerTab::Variables, |(tab, _)| *tab);
                this.update(app, |v, cx| {
                    v.lower_tab = tab;
                    cx.notify();
                });
            });
        for (_, label) in TABS {
            tabs = tabs.child(Tab::new().label(localization::text(label)));
        }
        let body = match self.lower_tab {
            LowerTab::Variables => self.render_variables(cx),
            LowerTab::Stack => self.render_stack(cx),
            LowerTab::Output => self.render_output(),
        };
        let s = Theme::scaled;
        div()
            .h(px(self.lower_height))
            .flex_none()
            .flex()
            .flex_col()
            .child(div().px(px(s(12.0))).py(px(s(6.0))).child(tabs))
            .child(
                div()
                    .id("plsql-debugger-lower")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
    }
}

/// The unit is back to normal use, so its saved level has done its job.
fn forget_level(path: &Path, prompt: Option<&LevelPrompt>) -> StudioResult<()> {
    match prompt {
        Some(prompt) if prompt.saved.is_some() => {
            Levels::update(path, |levels| levels.forget(&prompt.place, &prompt.source))
        }
        _ => Ok(()),
    }
}

/// Where the unit's saved level is filed, when the database told its name.
fn removal_place(profile: &ConnectionProfile, database: StudioResult<String>) -> Option<String> {
    Some(levels::place(profile, &database.ok()?))
}

/// `key` with the reason inside. This runs off the UI thread, so the reason
/// is translated only when it is shown.
fn failed_because(key: &'static str, error: &StudioError) -> StudioError {
    let reason = error.message();
    let shown = localization::deferred(key, &[("error", reason.fallback())]);
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(key, shown.fallback()).with_message_arg("error", reason),
    )
}

/// Why a debug compile was not even tried.
fn level_not_saved(error: StudioError) -> StudioError {
    failed_because("plsql_debugger.levels.not_saved", &error)
}

/// What to report after a compile: a level that could not be cleared must not
/// read as if Oracle had refused.
fn compiled_result(
    compiled: StudioResult<()>,
    forgotten: StudioResult<()>,
    read_again: StudioResult<()>,
) -> StudioResult<()> {
    compiled?;
    forgotten.map_err(|error| failed_because("plsql_debugger.levels.not_cleared", &error))?;
    read_again
}

fn still_running() -> DisplayMessage {
    localization::deferred_text("plsql_debugger.problem.still_running")
}

fn not_connected() -> DisplayMessage {
    localization::deferred_text("plsql_debugger.problem.not_connected")
}

/// Editor text against stored text: line ends, the final `;` and `/` and the
/// owner prefix Oracle removes from the header do not count.
fn same_code(edited: &str, stored: &str) -> bool {
    let normal = |text: &str| -> Vec<String> {
        text.trim_end()
            .trim_end_matches('/')
            .lines()
            .skip(1)
            .map(|line| line.trim_end().to_string())
            .collect()
    };
    let (mut edited, mut stored) = (normal(edited), normal(stored));
    for lines in [&mut edited, &mut stored] {
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
    }
    edited == stored
}

impl Render for PlsqlDebuggerPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        div()
            .id("plsql-debugger")
            .key_context(keys::KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some((from, height)) = this.drag {
                    this.lower_height =
                        (height + from - f32::from(event.position.y)).clamp(MIN_LOWER, 700.0);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| this.drag = None),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::panel_bg())
            .border_l_1()
            .border_color(Theme::border())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(self.render_header(cx))
            .child(self.render_controls(cx))
            .children(self.render_notices(cx))
            .child(self.render_source_bar(cx))
            .child(self.render_source(cx))
            .child(
                PaneDivider::horizontal("plsql-debugger-divider", CollapseDirection::Down)
                    .label(localization::text("plsql_debugger.panel.divider_label"))
                    .on_drag_start(move |at, _, app| {
                        this.update(app, |v, _| v.drag = Some((at, v.lower_height)))
                    }),
            )
            .child(self.render_lower(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_code_matches_what_was_typed() {
        let stored = "PACKAGE BODY pkg AS\n  x NUMBER;\nEND;";
        assert!(same_code(
            "PACKAGE BODY app.pkg AS\r\n  x NUMBER;\r\nEND;\n/\n",
            stored
        ));
        assert!(!same_code("PACKAGE BODY pkg AS\n  y NUMBER;\nEND;", stored));
    }

    fn oracle_profile() -> ConnectionProfile {
        ConnectionProfile {
            database_type: DatabaseType::Oracle,
            block_all_but_select: false,
            auto_wrap_rollback: false,
            ..ConnectionProfile::sql_login(
                "demo",
                "oracle.invalid",
                "app",
                sqlly_core::SecretRef {
                    provider: sqlly_core::SecretProvider::InMemory,
                    key: "pw".into(),
                },
            )
        }
    }

    /// One the connection store knows, for this process only.
    fn saved_profile() -> ConnectionProfile {
        let profile = oracle_profile();
        crate::connection::ConnectionStore::global().add_unsaved(profile.clone());
        profile
    }

    fn compile_question() -> Question {
        let unit = DebugUnit {
            owner: "APP".into(),
            name: "PKG".into(),
            kind: sqlly_engines::oracle::debug::DebugUnitKind::PackageBody,
        };
        Question::Compile(Action::Compile {
            units: vec![(unit, "PACKAGE BODY".into())],
            compile: CompileFor::Debugging,
            then_start: true,
        })
    }

    fn debug_source(name: &str, level: i64, compiled_for_debug: bool) -> DebugSource {
        DebugSource {
            unit: DebugUnit {
                owner: "APP".into(),
                name: name.into(),
                kind: sqlly_engines::oracle::debug::DebugUnitKind::PackageBody,
            },
            program_type: "PACKAGE BODY".into(),
            text: format!("PACKAGE BODY {name} AS\nEND;"),
            compiled_for_debug,
            valid: true,
            optimize_level: Some(level),
            wrapped: false,
        }
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not shown"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    }

    fn chosen(panel: &PlsqlDebuggerPanel) -> CompileFor {
        match &panel.question {
            Some(Question::Compile(Action::Compile { compile, .. })) => *compile,
            other => panic!("{other:?}"),
        }
    }

    fn offer(panel: &mut PlsqlDebuggerPanel, level: i64, cx: &mut Context<PlsqlDebuggerPanel>) {
        let source = debug_source("PKG", level, true);
        let target = (source.unit.clone(), source.program_type.clone());
        panel.offer_removal(target, Ok((Some("db".into()), vec![source])), cx);
        cx.notify();
    }

    fn open_panel(
        cx: &mut gpui::TestAppContext,
        levels_path: PathBuf,
    ) -> (Entity<PlsqlDebuggerPanel>, &mut gpui::VisualTestContext) {
        cx.update(gpui_component::init);
        cx.add_window_view(|window, cx| {
            let editor = cx.new(SqlEditor::new);
            // Nothing listens there, should a test get as far as connecting.
            let mut profile = saved_profile();
            profile.port = 1;
            let mut panel = PlsqlDebuggerPanel::new(editor, Some(profile), None, window, cx);
            panel.levels_path = levels_path;
            panel
        })
    }

    /// An approved-requests rule reaches the panel from any group the
    /// connection belongs to.
    #[gpui::test]
    fn an_inherited_approval_rule_stops_the_debugger(cx: &mut gpui::TestAppContext) {
        use crate::connection::{
            ClientEntity, ConnectionStore, EnvironmentEntity, ProjectEntity, SafetyFeatures,
            TestStoreGuard,
        };
        let dir = tempfile::tempdir().unwrap();
        let _store = TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ));
        let store = ConnectionStore::global();
        let (panel, cx) = open_panel(cx, dir.path().join("levels.json"));
        let id = panel.read_with(cx, |panel, _| panel.profile.as_ref().unwrap().id);
        let mut saved = store.get(id.0).unwrap();
        saved.client = Some("Acme".into());
        saved.project = Some("Shop".into());
        saved.environment = sqlly_core::ConnectionEnvironment::Staging;
        store.change_in_memory(id.0, Some(saved));
        let refusal = |panel: &Entity<PlsqlDebuggerPanel>, cx: &mut gpui::VisualTestContext| {
            panel.update(cx, |panel, cx| {
                panel.writable(cx).err().and_then(|error| error.key())
            })
        };
        let rule = |on| SafetyFeatures {
            require_approved_changes: on,
            ..Default::default()
        };
        let set = |group: usize, on: bool| {
            let (id, color_hex, image_path) = (uuid::Uuid::from_u128(77), None, None);
            let safety = rule(on);
            match group {
                0 => store.upsert_client(ClientEntity {
                    id,
                    name: "Acme".into(),
                    color_hex,
                    image_path,
                    safety,
                }),
                1 => store.upsert_project(ProjectEntity {
                    id,
                    name: "Shop".into(),
                    color_hex,
                    image_path,
                    safety,
                }),
                _ => {
                    let mut staging: EnvironmentEntity = store
                        .environments()
                        .into_iter()
                        .find(|e| e.name == "Staging")
                        .expect("a built-in environment");
                    staging.safety = safety;
                    store.upsert_environment(staging)
                }
            }
        };
        // A name without an entry would allow SELECT only.
        set(0, false);
        set(1, false);
        assert_eq!(refusal(&panel, cx), None);
        for group in 0..3 {
            set(group, true);
            assert_eq!(
                refusal(&panel, cx),
                Some("shell.approved_changes.refusal"),
                "group {group}"
            );
            set(group, false);
            assert_eq!(refusal(&panel, cx), None, "group {group}");
        }
    }

    /// With an unreadable file, debug information can still go at a level the
    /// user picks, a debug compile stops, and the file is only renamed.
    #[gpui::test]
    fn an_unreadable_level_file_leaves_the_choice_to_the_user(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        std::fs::write(&path, "{ broken").unwrap();
        let (panel, cx) = open_panel(cx, path.clone());

        panel.update(cx, |panel, cx| {
            panel.question = Some(compile_question());
            panel.answer_yes(cx);
            assert_eq!(panel.model.phase, Phase::Idle, "nothing is compiled");
            assert_eq!(
                panel.problem.take().and_then(|p| p.key()),
                Some("plsql_debugger.levels.not_compiled")
            );
            assert!(panel.unread_levels.take().is_some());
            offer(panel, 1, cx);
            assert_eq!(chosen(panel), CompileFor::Use { level: None });
        });
        click(cx, "plsql-level-2");
        panel.update(cx, |panel, _| {
            assert_eq!(chosen(panel), CompileFor::Use { level: Some(2) });
        });
        click(cx, "plsql-level-keep");
        panel.update(cx, |panel, _| {
            assert_eq!(chosen(panel), CompileFor::Use { level: None });
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");

        click(cx, "plsql-rename-levels");
        assert!(!path.exists());
        let aside = dir.path().join("levels.unreadable-1.json");
        assert_eq!(std::fs::read_to_string(aside).unwrap(), "{ broken");
        // Renamed: the file is fine now, but the level is still unknown.
        panel.update(cx, |panel, cx| {
            assert!(panel.unread_levels.is_none());
            offer(panel, 1, cx);
        });
        click(cx, "plsql-level-3");
        panel.update(cx, |panel, _| {
            assert_eq!(chosen(panel), CompileFor::Use { level: Some(3) });
        });
    }

    #[gpui::test]
    fn a_saved_level_is_suggested_and_can_be_overruled(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        let own = debug_source("PKG", 2, false);
        Levels::update(&path, |levels| {
            levels.remember("db", &own, chrono::Utc::now());
        })
        .unwrap();
        let (panel, cx) = open_panel(cx, path.clone());
        panel.update(cx, |panel, cx| {
            offer(panel, 1, cx);
            assert_eq!(chosen(panel), CompileFor::Use { level: Some(2) });
        });
        click(cx, "plsql-level-keep");
        let prompt = panel.update(cx, |panel, cx| {
            assert_eq!(chosen(panel), CompileFor::Use { level: None });
            let prompt = panel.level_prompt.clone().unwrap();
            // Raised since: the saved one is shown, not suggested.
            offer(panel, 3, cx);
            assert_eq!(chosen(panel), CompileFor::Use { level: None });
            assert!(panel.level_prompt.as_ref().unwrap().needs_answer());
            offer(panel, 2, cx);
            assert!(!panel.level_prompt.as_ref().unwrap().needs_answer());
            prompt
        });
        forget_level(&path, Some(&prompt)).unwrap();
        assert_eq!(Levels::load(&path).unwrap().saved("db", &own), None);
    }

    /// The database did not tell its name: the code can still be read and its
    /// debug information removed, at a level the user picks.
    #[gpui::test]
    fn an_unnamed_database_does_not_block_removal(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        Levels::update(&path, |levels| {
            levels.remember("db", &debug_source("PKG", 2, false), chrono::Utc::now());
        })
        .unwrap();
        let (panel, cx) = open_panel(cx, path);
        panel.update(cx, |panel, cx| {
            let place = removal_place(&oracle_profile(), Err(StudioError::QueryCancelled));
            assert_eq!(place, None);
            let source = debug_source("PKG", 1, true);
            let target = (source.unit.clone(), source.program_type.clone());
            panel.offer_removal(target.clone(), Ok((place, vec![source])), cx);
            cx.notify();
            assert!(panel.problem.is_none() && !panel.model.is_stale(&target.0));
            assert!(panel.level_prompt.as_ref().unwrap().saved.is_none());
            assert_eq!(chosen(panel), CompileFor::Use { level: None });
        });
        click(cx, "plsql-level-2");
        panel.update(cx, |panel, _| {
            assert_eq!(chosen(panel), CompileFor::Use { level: Some(2) });
        });
    }

    #[test]
    fn a_compile_reports_what_really_failed() {
        let shown = |result: StudioResult<()>| {
            let message = result.unwrap_err().message();
            (message.key(), localization::message(&message))
        };
        let broken = || StudioError::QueryExecutionMessage(DisplayMessage::raw("ORA-01031"));

        // The file breaks between the question and the end of the compile.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        std::fs::write(&path, "{ broken").unwrap();
        let source = debug_source("PKG", 1, true);
        let prompt = LevelPrompt {
            place: "db".into(),
            source,
            saved: Some(SavedLevel {
                level: 2,
                saved: chrono::Utc::now(),
            }),
        };
        let forgotten = forget_level(&path, Some(&prompt));
        assert!(forgotten.is_err());
        let (key, text) = shown(compiled_result(Ok(()), forgotten, Ok(())));
        assert_eq!(key, Some("plsql_debugger.levels.not_cleared"));
        assert!(text.contains("levels.json"), "{text}");

        let (key, text) = shown(compiled_result(Err(broken()), Ok(()), Ok(())));
        assert_eq!((key, text.as_str()), (None, "ORA-01031"));
        assert!(compiled_result(Ok(()), Ok(()), Ok(())).is_ok());

        // The reason is translated when shown, not where it came up.
        let nested = level_not_saved(StudioError::QueryExecutionMessage(not_connected()));
        let reason = localization::text("plsql_debugger.problem.not_connected");
        assert!(shown(Err(nested)).1.contains(&reason));
        let (key, text) = shown(Err(level_not_saved(broken())));
        assert_eq!(key, Some("plsql_debugger.levels.not_saved"));
        assert!(text.contains("ORA-01031"), "{text}");
    }

    /// Two tabs compile at once: both have asked the server before either
    /// writes, and neither level is lost.
    #[test]
    fn overlapping_compiles_keep_both_levels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        let both_asked = tokio::sync::Barrier::new(2);
        let load = |unit: DebugUnit| {
            let both_asked = &both_asked;
            async move {
                both_asked.wait().await;
                Ok(vec![debug_source(&unit.name, 2, false)])
            }
        };
        let units = |name| {
            let source = debug_source(name, 2, false);
            [(source.unit, source.program_type)]
        };
        let (a, b) = (units("A"), units("B"));
        crate::tokio_handle().block_on(async {
            let (a, b) = futures::join!(
                remember_levels(&path, "db", &a, load),
                remember_levels(&path, "db", &b, load)
            );
            a.and(b).unwrap();
        });
        let levels = Levels::load(&path).unwrap();
        for name in ["A", "B"] {
            let source = debug_source(name, 1, true);
            assert!(levels.saved("db", &source).is_some(), "{name} is lost");
        }
    }

    /// A yes that comes after the program started must not compile, nor hide
    /// Commit and Roll Back while its rows are locked.
    #[gpui::test]
    fn a_late_yes_does_not_compile_under_a_run(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (panel, cx) = open_panel(cx, dir.path().join("levels.json"));
        panel.update(cx, |panel, cx| {
            for phase in [Phase::Paused, Phase::Running, Phase::Deciding] {
                offer(panel, 1, cx);
                panel.model.phase = phase;
                panel.answer_yes(cx);
                assert_eq!(panel.model.phase, phase);
                assert!(panel.question.is_none() && !panel.compiling);
                assert_eq!(
                    panel.problem.take().and_then(|p| p.key()),
                    Some("plsql_debugger.problem.still_running")
                );
                panel.model.phase = Phase::Idle;
            }
            offer(panel, 1, cx);
            let profile = panel.profile.clone().unwrap();
            panel.launch(profile, "BEGIN NULL; END;".into(), cx);
            assert!(panel.question.is_none() && panel.level_prompt.is_none());
        });
    }

    /// Yes and Commit act on the connection as it is now, not as it was when
    /// the question came up.
    #[gpui::test]
    fn a_lock_that_comes_back_stops_compile_and_commit(cx: &mut gpui::TestAppContext) {
        let decision = std::rc::Rc::new(std::cell::Cell::new(ProductionDecision::WritesUnlocked));
        let check: ProductionCheck = {
            let decision = decision.clone();
            std::rc::Rc::new(move |_: &gpui::App| decision.get())
        };
        cx.update(gpui_component::init);
        let (panel, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(SqlEditor::new);
            PlsqlDebuggerPanel::new(editor, Some(saved_profile()), Some(check), window, cx)
        });
        panel.update(cx, |panel, cx| {
            assert!(panel.writable(cx).is_ok());
            panel.production_confirmed = true;
            panel.question = Some(compile_question());
            decision.set(ProductionDecision::ReadOnly);
            panel.answer_yes(cx);
            assert_eq!(panel.model.phase, Phase::Idle);
            assert_eq!(
                panel.problem.take().and_then(|p| p.key()),
                Some("plsql_debugger.problem.production_locked")
            );
            panel.assign_typed_value(cx);
            assert!(panel.problem.take().is_some());
            panel.model.phase = Phase::Deciding;
            panel.commit(cx);
            assert_eq!(panel.model.phase, Phase::Deciding);
            assert!(panel.problem.is_some());
        });
    }

    /// Whatever protects the connection, every way to run, compile, change or
    /// commit something is refused, also when it is set while the program is
    /// paused. Without protection each of them goes ahead.
    #[gpui::test]
    fn every_protection_refuses_every_way_to_write(cx: &mut gpui::TestAppContext) {
        type Protect = fn(&mut ConnectionProfile);
        const PROTECTIONS: [Option<Protect>; 4] = [
            None,
            Some(|p| p.block_all_but_select = true),
            Some(|p| p.enforce_read_only = true),
            Some(|p| p.auto_wrap_rollback = true),
        ];
        const RESUME: [DebugCommand; 5] = [
            DebugCommand::Continue,
            DebugCommand::StepOver,
            DebugCommand::StepInto,
            DebugCommand::StepOut,
            DebugCommand::RunToCursor,
        ];
        const REFUSED: Option<&str> = Some("services.plsql_debug.read_only_connection");
        let dir = tempfile::tempdir().unwrap();
        let (panel, cx) = open_panel(cx, dir.path().join("levels.json"));
        for protect in PROTECTIONS {
            let refused = protect.is_some();
            cx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    let problem = |panel: &mut PlsqlDebuggerPanel| {
                        panel.problem.take().and_then(|p| p.key()) == REFUSED
                    };
                    let mut profile = oracle_profile();
                    let open = panel.profile.as_ref().unwrap();
                    (profile.id, profile.port) = (open.id, open.port);
                    profile.authentication = open.authentication.clone();
                    if let Some(protect) = protect {
                        protect(&mut profile);
                    }
                    panel.model.phase = Phase::Paused;
                    panel.set_connection(Some(profile), None, cx);
                    assert_eq!(panel.model.phase, Phase::Paused, "the same database");

                    for command in RESUME {
                        panel.run_command(command, window, cx);
                        assert_eq!(problem(panel), refused);
                    }
                    panel.editing = Some(VariableRef {
                        name: "x".into(),
                        package: None,
                    });
                    panel.assign_typed_value(cx);
                    assert_eq!(problem(panel), refused);
                    panel.run_command(DebugCommand::Stop, window, cx);
                    assert!(!problem(panel), "stopping rolls back");
                    panel.model.phase = Phase::Deciding;
                    panel.commit(cx);
                    assert_eq!(problem(panel), refused);
                    panel.stop();
                    assert!(!problem(panel), "so does Roll Back");

                    panel.model.phase = Phase::Idle;
                    panel.request(Action::Start, cx);
                    assert_eq!(problem(panel), refused);
                    assert_eq!(panel.in_review.take().is_none(), refused);
                    let source = debug_source("PKG", 1, true);
                    let unit = (source.unit.clone(), source.program_type.clone());
                    for compile in [CompileFor::Debugging, CompileFor::Use { level: None }] {
                        let ask = Action::Compile {
                            units: vec![unit.clone()],
                            compile,
                            then_start: false,
                        };
                        panel.request(ask, cx);
                        assert_eq!(problem(panel), refused);
                        assert_eq!(panel.question.take().is_none(), refused);
                    }
                    offer(panel, 1, cx);
                    assert_eq!(problem(panel), refused);
                    assert_eq!(panel.question.take().is_none(), refused);
                });
            });
        }
    }

    /// Nothing more runs on a deleted connection, but its program can always
    /// be stopped and rolled back.
    #[gpui::test]
    fn a_deleted_connection_allows_only_stop_and_roll_back(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (panel, cx) = open_panel(cx, dir.path().join("levels.json"));
        cx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                let deleted = |panel: &mut PlsqlDebuggerPanel| {
                    panel.problem.take().and_then(|p| p.key())
                        == Some("plsql_debugger.problem.connection_deleted")
                };
                assert!(panel.writable(cx).is_ok());
                let id = panel.profile.as_ref().unwrap().id.0;
                crate::connection::ConnectionStore::global().change_in_memory(id, None);

                panel.request(Action::Start, cx);
                assert!(deleted(panel) && panel.in_review.is_none());
                panel.question = Some(compile_question());
                panel.answer_yes(cx);
                assert!(deleted(panel) && !panel.compiling);
                panel.model.phase = Phase::Paused;
                for command in [
                    DebugCommand::Continue,
                    DebugCommand::StepOver,
                    DebugCommand::StepInto,
                    DebugCommand::StepOut,
                    DebugCommand::RunToCursor,
                ] {
                    panel.run_command(command, window, cx);
                    assert!(deleted(panel));
                }
                panel.assign_typed_value(cx);
                assert!(deleted(panel));
                panel.run_command(DebugCommand::Stop, window, cx);
                assert!(panel.problem.is_none());
                panel.model.phase = Phase::Deciding;
                panel.commit(cx);
                assert!(deleted(panel));
                panel.stop();
                assert!(panel.problem.is_none());
            });
        });
    }

    #[gpui::test]
    fn a_connection_made_read_only_drops_the_open_question(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (panel, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(SqlEditor::new);
            PlsqlDebuggerPanel::new(editor, Some(saved_profile()), None, window, cx)
        });
        panel.update(cx, |panel, cx| {
            panel.question = Some(compile_question());
            panel.production_confirmed = true;
            let mut locked = oracle_profile();
            locked.id = panel.profile.as_ref().unwrap().id;
            locked.block_all_but_select = true;
            panel.set_connection(Some(locked), None, cx);
            assert!(panel.question.is_none() && !panel.production_confirmed);
            assert!(panel.writable(cx).is_err());
        });
    }
}
