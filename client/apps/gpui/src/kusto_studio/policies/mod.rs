//! Policies: every documented policy at the chosen level, the value in
//! force and where it comes from, and an editor that writes a reviewed
//! script. A policy that could not be read says so and offers no script.

pub(super) mod read;
pub(super) mod widgets;
pub(super) mod words;

use std::collections::{HashMap, VecDeque};

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Div, Entity, Render, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::input::{InputState, TextareaState};
use sqlly_kusto::RawTable;
use sqlly_kusto::policies::{
    Body, Change, Control, Effective, Field, Level, PolicyKind, Reading, Refused, Scope,
    ScriptWords, State, Values, Verb, build as build_change, consequences, effective, fields,
    initial, read_note,
};
use sqlly_kusto::text::entity;

use self::read::{Guard, Table, policy_state, run_full};
use self::widgets::{
    Tone, area_box, area_text, button, column, dim, heading, input_box, input_text, labelled, line,
    mono, panel, picker, row, table, text_area, text_input, toggle,
};
use super::StudioContext;
use super::kit::{self, Load};
use crate::localization::{self, text};
use crate::theme::Theme;

/// Reads in flight at once.
const PARALLEL_READS: usize = 4;
/// Names listed before the user has to filter.
const LISTED: usize = 200;

type Key = (PolicyKind, Scope);

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| PoliciesView::new(ctx, window, cx)).into()
}

struct Editor {
    key: Key,
    inputs: Vec<(Field, Input)>,
    /// `.alter-merge` in the JSON editor.
    merge: bool,
}

enum Input {
    Line(Entity<InputState>),
    Lines(Entity<TextareaState>),
    /// A toggle or a choice.
    Value(String),
}

impl Editor {
    fn values(&self, cx: &App) -> Values {
        self.inputs
            .iter()
            .map(|(field, input)| {
                let value = match input {
                    Input::Line(state) => input_text(state, cx),
                    Input::Lines(state) => area_text(state, cx),
                    Input::Value(value) => value.clone(),
                };
                (*field, value)
            })
            .collect()
    }

    fn set(&mut self, field: Field, value: String) {
        for (of, input) in &mut self.inputs {
            if *of == field {
                *input = Input::Value(value.clone());
            }
        }
    }
}

struct Entities {
    scopes: Vec<Scope>,
    truncated: bool,
}

/// The number of rows a row level security query returns to this user, next
/// to what the table returns.
struct RowPreview {
    query: String,
    filtered: Table,
    table: Table,
}

struct PoliciesView {
    ctx: StudioContext,
    level: Level,
    scope: Option<Scope>,
    filter: Entity<InputState>,
    entities: Load<Entities>,
    entities_guard: Option<Guard>,
    states: HashMap<Key, State>,
    /// When the oldest read behind `states` began, or before.
    read_at: chrono::DateTime<chrono::Utc>,
    queue: VecDeque<Key>,
    running: Vec<(Key, Guard)>,
    selected: Option<PolicyKind>,
    editor: Option<Editor>,
    all_tables: Option<(PolicyKind, Table)>,
    preview: Option<RowPreview>,
}

impl PoliciesView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let scope = Scope::Database(ctx.database());
        let mut view = Self {
            ctx,
            level: Level::Database,
            scope: None,
            filter: text_input("", window, cx),
            entities: Load::Idle,
            entities_guard: None,
            states: HashMap::new(),
            read_at: chrono::Utc::now(),
            queue: VecDeque::new(),
            running: Vec::new(),
            selected: None,
            editor: None,
            all_tables: None,
            preview: None,
        };
        view.open(scope, cx);
        view
    }

    fn chain(&self, kind: PolicyKind) -> Vec<Scope> {
        let Some(scope) = &self.scope else {
            return Vec::new();
        };
        let mut chain = vec![scope.clone()];
        chain.extend(kind.parents(scope, &self.ctx.database()));
        chain
    }

    /// The policy at this scope and its parents, once all have answered.
    fn readings(&self, kind: PolicyKind) -> Option<Vec<Reading>> {
        let chain = self.chain(kind);
        if chain.is_empty() {
            return None;
        }
        chain
            .into_iter()
            .map(|scope| {
                let state = self.states.get(&(kind, scope.clone()))?.clone();
                Some(Reading { scope, state })
            })
            .collect()
    }

    fn choose_level(&mut self, level: Level, cx: &mut Context<Self>) {
        self.level = level;
        self.scope = None;
        self.editor = None;
        self.preview = None;
        self.entities_guard = None;
        self.entities = Load::Idle;
        let database = entity(&self.ctx.database());
        let command = match level {
            Level::Cluster => return self.open(Scope::Cluster, cx),
            Level::Database => return self.open(Scope::Database(self.ctx.database()), cx),
            Level::Table => ".show tables | project Name = TableName".to_string(),
            Level::MaterializedView => ".show materialized-views | project Name".to_string(),
            Level::ExternalTable => ".show external tables | project Name = TableName".to_string(),
            Level::Column => format!(
                ".show database {database} schema | where isnotempty(ColumnName) | project Name = TableName, ColumnName"
            ),
        };
        self.entities = Load::Loading;
        let ctx = self.ctx.clone();
        self.entities_guard = Some(run_full(&ctx, command, cx, move |this, result, _| {
            this.entities_guard = None;
            this.entities = match result {
                Ok(table) => Load::Ready(entities(level, &table)),
                Err(error) => Load::Error(error),
            };
        }));
    }

    fn open(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.level = scope.level();
        if self
            .selected
            .is_some_and(|kind| kind.caps(scope.level()).is_none())
        {
            self.selected = None;
        }
        self.scope = Some(scope);
        self.editor = None;
        self.preview = None;
        // What was still loading belongs to the scope just left.
        self.queue.clear();
        self.running.clear();
        self.load(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        self.preview = None;
        self.queue.clear();
        self.running.clear();
        self.states.clear();
        self.read_at = chrono::Utc::now();
        self.load(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        for kind in PolicyKind::at(self.level) {
            for scope in self.chain(kind) {
                let key = (kind, scope);
                let waiting = self.queue.contains(&key)
                    || self.running.iter().any(|(running, _)| *running == key);
                if !waiting && !self.states.contains_key(&key) {
                    self.queue.push_back(key);
                }
            }
        }
        self.pump(cx);
        cx.notify();
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        while self.running.len() < PARALLEL_READS {
            let Some(key) = self.queue.pop_front() else {
                return;
            };
            let ctx = self.ctx.clone();
            let done = key.clone();
            let guard = run_full(
                &ctx,
                key.0.show_command(&key.1),
                cx,
                move |this, result, cx| {
                    this.running.retain(|(running, _)| *running != done);
                    this.states.insert(done, policy_state(result));
                    this.pump(cx);
                },
            );
            self.running.push((key, guard));
        }
    }

    /// Build the editor for the selected policy once its value is known.
    fn prepare_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(kind), Some(scope)) = (self.selected, self.scope.clone()) else {
            return;
        };
        let key = (kind, scope);
        if self.editor.as_ref().is_some_and(|editor| editor.key == key) {
            return;
        }
        let Some(readings) = self.readings(kind) else {
            return;
        };
        let values = initial(kind, key.1.level(), effective(kind, &readings).as_ref());
        let inputs = fields(kind, key.1.level())
            .iter()
            .map(|field| {
                let value = values.get(field).map_or("", String::as_str);
                let input = match field.control() {
                    Control::Line => Input::Line(text_input(value, window, cx)),
                    Control::Lines => Input::Lines(text_area(value, window, cx)),
                    Control::Toggle | Control::Choice(_) => Input::Value(value.to_string()),
                };
                (*field, input)
            })
            .collect();
        self.editor = Some(Editor {
            key,
            inputs,
            merge: false,
        });
    }

    fn select(&mut self, kind: PolicyKind) {
        if self.selected != Some(kind) {
            self.selected = Some(kind);
            self.editor = None;
            self.preview = None;
        }
    }

    fn open_script(&self, change: &Change, readings: &[Reading], cx: &mut Context<Self>) {
        if let Ok(script) = change.script(readings, &script_words(change, readings)) {
            let mut note = read_note(self.read_at, change.body != Body::None);
            if let Body::Retention { soft_delete, .. } = &change.body {
                // Always: the note about a shorter time goes by the old value.
                note += &format!("// Data older than {} is deleted.\n", soft_delete.kql());
            }
            self.ctx
                .open_kql(words::kind(change.kind), note + &script, cx);
        }
    }

    fn preview_rows(&mut self, query: String, cx: &mut Context<Self>) {
        let Some(scope) = &self.scope else { return };
        let source = row_source(scope);
        let count = "| summarize Rows = count()";
        let filtered = Table::start(
            &self.ctx,
            format!("{}\n{count}", query.trim()),
            cx,
            |this: &mut Self| this.preview.as_mut().map(|p| &mut p.filtered),
        );
        let table = Table::start(
            &self.ctx,
            format!("{source}\n{count}"),
            cx,
            |this: &mut Self| this.preview.as_mut().map(|p| &mut p.table),
        );
        self.preview = Some(RowPreview {
            query,
            filtered,
            table,
        });
    }

    fn render_scope(&self, cx: &mut Context<Self>) -> Div {
        let levels = [
            Level::Cluster,
            Level::Database,
            Level::Table,
            Level::MaterializedView,
            Level::ExternalTable,
            Level::Column,
        ];
        let bar = row()
            .child(picker(
                "policies-level",
                words::level(self.level),
                levels
                    .into_iter()
                    .map(|level| (words::level(level), level == self.level, level))
                    .collect(),
                cx,
                |this: &mut Self, level, _, cx| this.choose_level(level, cx),
            ))
            .children(
                self.scope
                    .as_ref()
                    .map(|scope| heading(words::scope(scope))),
            )
            .child(div().flex_1())
            .child(
                button(
                    "policies-refresh",
                    text("kusto_studio.shared.refresh_button"),
                )
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        let list = match &self.entities {
            Load::Idle => None,
            Load::Loading => Some(kit::loading()),
            Load::Error(error) => Some(kit::error_block(error)),
            Load::Ready(entities) => Some(self.render_entities(entities, cx)),
        };
        column().child(bar).children(list)
    }

    fn render_entities(&self, entities: &Entities, cx: &mut Context<Self>) -> AnyElement {
        let filter = input_text(&self.filter, cx).to_lowercase();
        let matching: Vec<&Scope> = entities
            .scopes
            .iter()
            .filter(|scope| scope.display_name().to_lowercase().contains(&filter))
            .collect();
        let hidden = matching.len().saturating_sub(LISTED);
        let names = matching
            .into_iter()
            .take(LISTED)
            .enumerate()
            .map(|(index, scope)| {
                let target = scope.clone();
                let current = self.scope.as_ref() == Some(scope);
                button(("policies-entity", index), scope.display_name())
                    .disabled(current)
                    .on_click(cx.listener(move |this, _, _, cx| this.open(target.clone(), cx)))
            })
            .collect::<Vec<_>>();
        column()
            .child(labelled(
                text("kusto_studio.policies.filter_label"),
                input_box(&self.filter, 260.0),
            ))
            .when(names.is_empty(), |d| {
                d.child(dim(text("kusto_studio.policies.no_names_note")))
            })
            .child(
                div()
                    .id("policies-entities")
                    .max_h(px(Theme::scaled(150.0)))
                    .overflow_y_scroll()
                    .child(row().children(names)),
            )
            .when(hidden > 0, |d| d.child(dim(more_names_note(hidden))))
            .when(entities.truncated, |d| {
                d.child(line(
                    Tone::Warn,
                    text("kusto_studio.policies.partial_answer_note"),
                ))
            })
            .into_any_element()
    }

    fn render_policies(&self, cx: &mut Context<Self>) -> Div {
        let rows = PolicyKind::at(self.level).enumerate().map(|(index, kind)| {
            let readings = self.readings(kind);
            let (value, source) = match readings.as_deref().and_then(|r| effective(kind, r)) {
                None => (dim(text("kusto_studio.shared.loading")), String::new()),
                // What the service answers for a list policy nobody set.
                Some(Effective::Own(stored))
                    if stored
                        .json
                        .as_ref()
                        .and_then(|j| j.as_array())
                        .is_some_and(Vec::is_empty) =>
                {
                    (
                        dim(text("kusto_studio.policies.nothing_set_label")),
                        String::new(),
                    )
                }
                Some(Effective::Own(stored)) => (
                    mono(words::summary(kind, stored)),
                    text("kusto_studio.policies.set_here_label"),
                ),
                Some(Effective::Inherited(scope, stored)) => (
                    mono(words::summary(kind, stored)),
                    localization::format(
                        "kusto_studio.policies.inherited_from_label",
                        &[("source", words::scope(scope))],
                    ),
                ),
                Some(Effective::Combined(levels)) => (
                    mono(
                        levels
                            .iter()
                            .map(|(_, stored)| words::summary(kind, stored))
                            .collect::<Vec<_>>()
                            .join(" + "),
                    ),
                    text("kusto_studio.policies.combined_label"),
                ),
                Some(Effective::ServiceDefault) => (
                    dim(text("kusto_studio.policies.nothing_set_label")),
                    String::new(),
                ),
                Some(Effective::Unknown(scope, _)) => (
                    line(
                        Tone::Bad,
                        localization::format(
                            "kusto_studio.policies.not_read_at_label",
                            &[("scope", words::scope(scope))],
                        ),
                    ),
                    String::new(),
                ),
            };
            row()
                .child(
                    div().w(px(Theme::scaled(220.0))).child(
                        button(("policies-kind", index), words::kind(kind))
                            .disabled(self.selected == Some(kind))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select(kind);
                                cx.notify();
                            })),
                    ),
                )
                .child(div().flex_1().min_w_0().child(value))
                .child(dim(source))
        });
        column().children(rows.collect::<Vec<_>>())
    }

    fn render_detail(&self, kind: PolicyKind, cx: &mut Context<Self>) -> AnyElement {
        let Some(readings) = self.readings(kind) else {
            return kit::loading();
        };
        let url = kind.docs_url();
        let header = row()
            .child(heading(words::kind(kind)))
            .child(div().flex_1())
            .children(kind.show_all_tables_command().map(|command| {
                button(
                    "policies-every-table",
                    text("kusto_studio.policies.every_table_button"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let sweep = Table::start(&this.ctx, command.clone(), cx, |this: &mut Self| {
                        this.all_tables.as_mut().map(|(_, table)| table)
                    });
                    this.all_tables = Some((kind, sweep));
                    cx.notify();
                }))
            }))
            .child(
                button("policies-docs", text("kusto_studio.policies.docs_button")).on_click(
                    cx.listener(move |this, _, _, cx| this.ctx.open_url(url.clone(), cx)),
                ),
            );
        let levels = readings.iter().map(|reading| {
            let scope = words::scope(&reading.scope);
            match &reading.state {
                State::Set(stored) => column()
                    .child(dim(scope))
                    .child(mono(stored.pretty()).whitespace_normal()),
                State::Unset => column().child(dim(localization::format(
                    "kusto_studio.policies.not_set_at_label",
                    &[("scope", scope)],
                ))),
                State::Unreadable(why) => column().child(line(
                    Tone::Bad,
                    format!("{scope}: {}", words::unreadable(why)),
                )),
            }
        });
        let mut out = panel().child(header).children(levels.collect::<Vec<_>>());
        if kind == PolicyKind::RequestClassification {
            out = out.child(dim(text("kusto_studio.policies.classification_moved_note")));
        }
        if let Some((of, sweep)) = &self.all_tables
            && *of == kind
        {
            out = out
                .child(heading(text("kusto_studio.policies.every_table_heading")))
                .child(table(sweep, 240.0));
        }
        out.child(self.render_editor(kind, &readings, cx))
            .into_any_element()
    }

    fn render_editor(
        &self,
        kind: PolicyKind,
        readings: &[Reading],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(scope) = &self.scope else {
            return div().into_any_element();
        };
        let Some(caps) = kind.caps(scope.level()).filter(|caps| caps.alter) else {
            return dim(text("kusto_studio.policies.read_only_here_note")).into_any_element();
        };
        if let Some(State::Unreadable(_)) = readings.first().map(|r| &r.state) {
            return line(Tone::Bad, words::refused(Refused::CurrentUnknown)).into_any_element();
        }
        let mut out = column();
        let removal = Change {
            kind,
            scope: scope.clone(),
            verb: Verb::Delete,
            body: Body::None,
        };
        let is_set = matches!(readings.first().map(|r| &r.state), Some(State::Set(_)));
        let mut buttons = row();
        if let Some(editor) = self
            .editor
            .as_ref()
            .filter(|editor| editor.key.0 == kind && !editor.inputs.is_empty())
        {
            out = out.child(heading(text("kusto_studio.policies.edit_heading")));
            for (index, (field, input)) in editor.inputs.iter().enumerate() {
                out = out.child(self.render_input(index, *field, input, cx));
            }
            let has_json = editor.inputs.iter().any(|(field, _)| *field == Field::Json);
            if has_json && caps.merge {
                out = out.child(toggle(
                    "policies-merge",
                    text("kusto_studio.policies.merge_label"),
                    editor.merge,
                    cx,
                    |this: &mut Self, on, _| {
                        if let Some(editor) = &mut this.editor {
                            editor.merge = on;
                        }
                    },
                ));
            }
            let values = editor.values(cx);
            let now = chrono::Utc::now();
            match build_change(kind, scope, &values, editor.merge, readings, now) {
                Err(problems) => {
                    for problem in &problems {
                        out = out.child(line(Tone::Warn, words::form_problem(problem)));
                    }
                }
                Ok((change, warnings)) => {
                    for warning in &warnings {
                        out = out.child(line(Tone::Warn, words::problem(warning)));
                    }
                    for consequence in consequences(&change, readings) {
                        let (tone, sentence) = words::consequence(consequence);
                        out = out.child(line(tone, sentence));
                    }
                    let readings = readings.to_vec();
                    buttons = buttons.child(
                        button(
                            "policies-script",
                            text("kusto_studio.policies.open_script_button"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_script(&change, &readings, cx);
                        })),
                    );
                }
            }
            let query = values.get(&Field::RowSecurityQuery);
            if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
                out = out.child(self.render_row_preview(scope, query.clone(), cx));
            }
        }
        if caps.delete && is_set {
            for consequence in consequences(&removal, readings) {
                let (tone, sentence) = words::consequence(consequence);
                if tone == Tone::Bad {
                    out = out.child(line(
                        tone,
                        localization::format(
                            "kusto_studio.policies.if_removed_note",
                            &[("consequence", sentence)],
                        ),
                    ));
                }
            }
            let readings = readings.to_vec();
            buttons = buttons.child(
                button(
                    "policies-remove",
                    text("kusto_studio.policies.open_removal_button"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_script(&removal, &readings, cx);
                })),
            );
        }
        out.child(buttons).into_any_element()
    }

    fn render_input(
        &self,
        index: usize,
        field: Field,
        input: &Input,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = words::field(field);
        match (input, field.control()) {
            (Input::Line(state), _) => labelled(label, input_box(state, 260.0)).into_any_element(),
            (Input::Lines(state), _) => labelled(label, area_box(state)).into_any_element(),
            (Input::Value(value), Control::Choice(options)) => labelled(
                label,
                picker(
                    ("policies-choice", index),
                    value.clone(),
                    options
                        .iter()
                        .map(|option| (option.to_string(), option == value, *option))
                        .collect(),
                    cx,
                    move |this: &mut Self, option: &'static str, _, _| {
                        if let Some(editor) = &mut this.editor {
                            editor.set(field, option.to_string());
                        }
                    },
                ),
            )
            .into_any_element(),
            (Input::Value(value), _) => toggle(
                ("policies-toggle", index),
                label,
                value == "true",
                cx,
                move |this: &mut Self, on, _| {
                    if let Some(editor) = &mut this.editor {
                        editor.set(field, on.to_string());
                    }
                },
            )
            .into_any_element(),
        }
    }

    fn render_row_preview(
        &self,
        scope: &Scope,
        query: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The documented way to see a policy's effect, even while it is off.
        let test = format!(
            "set query_force_row_level_security;\n{}\n| take 100",
            row_source(scope)
        );
        let run = query.clone();
        let shown = self.preview.as_ref().filter(|p| p.query == query).map(|p| {
            row()
                .items_start()
                .child(
                    labelled(
                        text("kusto_studio.policies.preview_filtered_label"),
                        table(&p.filtered, 70.0),
                    )
                    .w(px(Theme::scaled(240.0))),
                )
                .child(
                    labelled(
                        text("kusto_studio.policies.preview_table_label"),
                        table(&p.table, 70.0),
                    )
                    .w(px(Theme::scaled(240.0))),
                )
        });
        column()
            .child(
                row()
                    .child(
                        button(
                            "policies-preview",
                            text("kusto_studio.policies.preview_button"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.preview_rows(run.clone(), cx);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "policies-force",
                            text("kusto_studio.policies.preview_force_button"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let title = words::kind(PolicyKind::RowLevelSecurity);
                            this.ctx.open_kql(title, test.clone(), cx);
                        })),
                    ),
            )
            .child(dim(text("kusto_studio.policies.preview_note")))
            .children(shown)
            .into_any_element()
    }
}

fn row_source(scope: &Scope) -> String {
    match scope {
        Scope::MaterializedView(name) => format!(
            "materialized_view({})",
            sqlly_kusto::text::string_literal(name)
        ),
        other => entity(&other.display_name()),
    }
}

fn entities(level: Level, table: &RawTable) -> Entities {
    let scopes = (0..table.rows.len())
        .filter_map(|row| {
            let name = table.text(row, &["Name"])?;
            Some(match level {
                Level::MaterializedView => Scope::MaterializedView(name),
                Level::ExternalTable => Scope::ExternalTable(name),
                Level::Column => Scope::Column {
                    table: name,
                    column: table.text(row, &["ColumnName"])?,
                },
                _ => Scope::Table(name),
            })
        })
        .collect();
    Entities {
        scopes,
        truncated: table.truncated,
    }
}

/// The comments of a change's script.
pub(super) fn script_words(change: &Change, readings: &[Reading]) -> ScriptWords {
    let title = localization::format(
        "kusto_studio.policies.script_title",
        &[
            ("policy", words::kind(change.kind)),
            ("target", words::scope(&change.scope)),
        ],
    );
    let mut intro = vec![title];
    intro.extend(
        consequences(change, readings)
            .into_iter()
            .map(|consequence| words::consequence(consequence).1),
    );
    ScriptWords {
        intro,
        way_back: text("kusto_studio.policies.way_back_comment"),
        old_value: text("kusto_studio.policies.old_value_comment"),
    }
}

impl Render for PoliciesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prepare_editor(window, cx);
        let scope = self.render_scope(cx);
        let policies = self.scope.is_some().then(|| self.render_policies(cx));
        let detail = self
            .selected
            .filter(|_| self.scope.is_some())
            .map(|kind| self.render_detail(kind, cx));
        kit::page(
            "policies-page",
            text("kusto_studio.policies.page_title"),
            text("kusto_studio.policies.page_summary"),
        )
        .child(scope)
        .children(detail)
        .children(policies)
    }
}

/// How many more names a cut-off list holds.
pub(super) fn more_names_note(hidden: usize) -> String {
    localization::format(
        "kusto_studio.policies.more_names_note",
        &[("count", localization::count(hidden))],
    )
}
