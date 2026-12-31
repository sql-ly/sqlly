//! Workload groups: each group's limits, the function that sorts requests
//! into groups, and where recent requests would land under a new one.

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::input::{InputState, TextareaState};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::policies::{
    Change, PolicyKind, Reading, Refused, Scope, ScriptWords, Span, State, read_note,
};
use sqlly_kusto::workload_groups::{
    CLASSIFICATION_COMMAND, FunctionProblem, Gap, Group, GroupChange, GroupEdit, GroupKind,
    GroupProblem, LIST_COMMAND, Limit, LimitEdit, Move, PREVIEW_REQUESTS, Property, RateEntry,
    RateKind, RateLimit, RequestType, Rule, Test, change_group, check_function,
    classification_change, drop_group, gaps, group_kind, limits, moves, parse_groups,
    preview_query, rate_limits, rules_function,
};

use super::StudioContext;
use super::kit::{self, Load};
use super::policies::read::{Guard, policy_state, run_full};
use super::policies::widgets::{
    Tone, area_box, area_text, button, column, dim, heading, input_box, input_text, labelled, line,
    mono, panel, picker, row, text_area, text_input, text_table, toggle,
};
use super::policies::{script_words, words};
use crate::localization::{self, text};

/// How far back the preview looks.
const PREVIEW_HOURS: u32 = 24;

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| WorkloadGroupsView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RateChoice {
    Concurrent,
    Requests,
    Cpu,
}

struct GroupEditor {
    /// The group as read; `None` for a new one.
    current: Option<Group>,
    name: Entity<InputState>,
    limits: Vec<(Limit, Entity<InputState>, bool)>,
    rates: Vec<RateEntry>,
    rate: RateChoice,
    rate_max: Entity<InputState>,
    rate_window: Entity<InputState>,
    per_principal: bool,
}

struct RuleForm {
    property: Property,
    test: Test,
    request_type: Option<RequestType>,
    value: Entity<InputState>,
    group: String,
}

struct Preview {
    function: String,
    result: Load<Vec<Move>>,
    grid: Option<Entity<SqllyDataTable>>,
    _guard: Guard,
}

struct WorkloadGroupsView {
    ctx: StudioContext,
    groups: Load<Vec<Group>>,
    /// The answer came back cut short or without its columns.
    groups_unclear: bool,
    classification: Option<State>,
    /// When the reads behind `groups` and `classification` began.
    read_at: chrono::DateTime<chrono::Utc>,
    guards: Vec<Guard>,
    editor: Option<GroupEditor>,
    rules: Vec<Rule>,
    form: RuleForm,
    function: Entity<TextareaState>,
    /// The function in force has been compared with the box.
    function_loaded: bool,
    /// What the cluster had when it was last read. A box or switch that
    /// still says this follows the cluster on Refresh.
    loaded_function: String,
    loaded_enabled: bool,
    enabled: bool,
    preview: Option<Preview>,
}

impl WorkloadGroupsView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            ctx,
            groups: Load::Idle,
            groups_unclear: false,
            classification: None,
            read_at: chrono::Utc::now(),
            guards: Vec::new(),
            editor: None,
            rules: Vec::new(),
            form: RuleForm {
                property: Property::Application,
                test: Test::Equals,
                request_type: None,
                value: text_input("", window, cx),
                group: "default".to_string(),
            },
            function: text_area("", window, cx),
            function_loaded: false,
            loaded_function: String::new(),
            loaded_enabled: true,
            enabled: true,
            preview: None,
        };
        view.refresh(cx);
        view
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.groups = Load::Loading;
        self.read_at = chrono::Utc::now();
        self.groups_unclear = false;
        self.classification = None;
        self.function_loaded = false;
        self.editor = None;
        let ctx = self.ctx.clone();
        self.guards = vec![
            run_full(&ctx, LIST_COMMAND, cx, |this, result, _| {
                this.groups = match result {
                    Ok(table) => match parse_groups(&table) {
                        Some(groups) => Load::Ready(groups),
                        None => {
                            this.groups_unclear = true;
                            Load::Idle
                        }
                    },
                    Err(error) => Load::Error(error),
                };
            }),
            run_full(&ctx, CLASSIFICATION_COMMAND, cx, |this, result, _| {
                this.classification = Some(policy_state(result));
            }),
        ];
        cx.notify();
    }

    fn known_groups(&self) -> &[Group] {
        self.groups.ready().map_or(&[], Vec::as_slice)
    }

    fn edit(&mut self, current: Option<Group>, window: &mut Window, cx: &mut Context<Self>) {
        let json = current.as_ref().and_then(|group| group.json.clone());
        let json = json.unwrap_or_default();
        let kind = current
            .as_ref()
            .map_or(GroupKind::Custom, |group| group_kind(&group.name));
        let mut set = limits(&json);
        let limits = Limit::ALL
            .into_iter()
            .filter(|limit| limit.allowed_in(kind))
            .map(|limit| {
                let edit = set.remove(&limit).unwrap_or_default();
                (limit, text_input(&edit.text, window, cx), edit.relaxable)
            })
            .collect();
        self.editor = Some(GroupEditor {
            name: text_input("", window, cx),
            limits,
            rates: rate_limits(&json),
            rate: RateChoice::Concurrent,
            rate_max: text_input("", window, cx),
            rate_window: text_input("1m", window, cx),
            per_principal: false,
            current,
        });
    }

    fn open_group_script(&self, title: String, change: &GroupChange, cx: &mut Context<Self>) {
        let how = if change.replaces {
            "kusto_studio.workload_groups.replaces_group_note"
        } else {
            "kusto_studio.workload_groups.merges_group_note"
        };
        let script = change.script(&group_words(title.clone(), vec![text(how)]));
        let note = read_note(self.read_at, change.replaces);
        self.ctx.open_kql(title, note + &script, cx);
    }

    fn classification_readings(&self) -> Option<Vec<Reading>> {
        Some(vec![Reading {
            scope: Scope::Cluster,
            state: self.classification.clone()?,
        }])
    }

    fn run_preview(&mut self, function: String, query: String, cx: &mut Context<Self>) {
        let groups = self.known_groups().to_vec();
        let ctx = self.ctx.clone();
        let guard = run_full(&ctx, query, cx, move |this, result, cx| {
            let result = match result {
                Err(error) => Load::Error(error),
                // Without the group list every name would look unknown.
                Ok(table) => match moves(&table, &groups).filter(|_| !table.truncated) {
                    Some(moves) => Load::Ready(moves),
                    None => Load::Idle,
                },
            };
            let grid = result
                .ready()
                .and_then(|moves| kit::grid(&moves_table(moves), cx));
            if let Some(preview) = &mut this.preview {
                preview.result = result;
                preview.grid = grid;
            }
        });
        self.preview = Some(Preview {
            function,
            result: Load::Loading,
            grid: None,
            _guard: guard,
        });
    }

    fn render_groups(&self, cx: &mut Context<Self>) -> AnyElement {
        let groups = match &self.groups {
            Load::Ready(groups) => groups,
            Load::Error(error) => return kit::error_block(error),
            _ if self.groups_unclear => {
                return line(
                    Tone::Bad,
                    text("kusto_studio.workload_groups.list_unclear_error"),
                )
                .into_any_element();
            }
            _ => return kit::loading(),
        };
        let rows = groups.iter().enumerate().map(|(index, group)| {
            let kind = group_kind(&group.name);
            let summary = match &group.json {
                None => line(
                    Tone::Bad,
                    text("kusto_studio.workload_groups.group_unread_error"),
                ),
                Some(json) => {
                    let mut parts: Vec<String> = limits(json)
                        .into_iter()
                        .filter(|(_, edit)| !edit.text.is_empty())
                        .map(|(limit, edit)| format!("{}: {}", limit_summary(limit), edit.text))
                        .collect();
                    parts.extend(rate_limits(json).iter().map(rate_text));
                    if parts.is_empty() {
                        dim(text("kusto_studio.workload_groups.no_limits_note"))
                    } else {
                        dim(parts.join(" · "))
                    }
                }
            };
            let edited = group.clone();
            let dropped = group.clone();
            panel()
                .child(
                    row()
                        .child(heading(group.name.clone()))
                        .children(match kind {
                            GroupKind::Internal => {
                                Some(dim(text("kusto_studio.workload_groups.internal_note")))
                            }
                            GroupKind::MaterializedViews => {
                                Some(dim(text("kusto_studio.workload_groups.views_group_note")))
                            }
                            GroupKind::Default => {
                                Some(dim(text("kusto_studio.workload_groups.default_note")))
                            }
                            GroupKind::Custom => None,
                        })
                        .child(gpui::div().flex_1())
                        .when(kind != GroupKind::Internal && group.json.is_some(), |d| {
                            d.child(
                                button(
                                    ("workload-edit", index),
                                    text("kusto_studio.workload_groups.edit_button"),
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.edit(Some(edited.clone()), window, cx);
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .when(kind == GroupKind::Custom && group.json.is_some(), |d| {
                            d.child(
                                button(
                                    ("workload-drop", index),
                                    text("kusto_studio.workload_groups.drop_button"),
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.open_drop_script(&dropped, cx),
                                )),
                            )
                        }),
                )
                .child(summary)
        });
        column()
            .children(rows.collect::<Vec<_>>())
            .child(
                row().child(
                    button(
                        "workload-new",
                        text("kusto_studio.workload_groups.new_group_button"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.edit(None, window, cx);
                        cx.notify();
                    })),
                ),
            )
            .into_any_element()
    }

    fn open_drop_script(&self, group: &Group, cx: &mut Context<Self>) {
        if let Ok(change) = drop_group(group) {
            let title = localization::format(
                "kusto_studio.workload_groups.drop_script_title",
                &[("group", &group.name)],
            );
            let script = change.script(&group_words(
                title.clone(),
                vec![text("kusto_studio.workload_groups.drop_consequence_note")],
            ));
            let note = read_note(self.read_at, false);
            self.ctx.open_kql(title, note + &script, cx);
        }
    }

    fn render_editor(&self, editor: &GroupEditor, cx: &mut Context<Self>) -> AnyElement {
        let name = match &editor.current {
            Some(group) => group.name.clone(),
            None => input_text(&editor.name, cx),
        };
        let mut out = panel();
        out = match &editor.current {
            Some(group) => out.child(heading(group.name.clone())),
            None => out.child(labelled(
                text("kusto_studio.workload_groups.name_label"),
                input_box(&editor.name, 260.0),
            )),
        };
        out = out.child(dim(text("kusto_studio.workload_groups.limits_note")));
        for (index, (limit, state, relaxable)) in editor.limits.iter().enumerate() {
            out = out.child(
                row()
                    .items_end()
                    .child(
                        labelled(limit_name(*limit), input_box(state, 220.0))
                            .w(gpui::px(crate::theme::Theme::scaled(280.0))),
                    )
                    .child(toggle(
                        ("workload-relax", index),
                        text("kusto_studio.workload_groups.relaxable_label"),
                        *relaxable,
                        cx,
                        move |this: &mut Self, on, _| {
                            if let Some(limit) =
                                this.editor.as_mut().and_then(|e| e.limits.get_mut(index))
                            {
                                limit.2 = on;
                            }
                        },
                    )),
            );
        }
        let kind = group_kind(&name);
        if kind != GroupKind::MaterializedViews {
            out = out.child(self.render_rates(editor, cx));
        }

        let edit = GroupEdit {
            name,
            limits: editor
                .limits
                .iter()
                .map(|(limit, state, relaxable)| {
                    let edit = LimitEdit {
                        text: input_text(state, cx),
                        relaxable: *relaxable,
                    };
                    (*limit, edit)
                })
                .collect(),
            rates: editor.rates.clone(),
        };
        match change_group(&edit, editor.current.as_ref(), self.known_groups()) {
            Err(problems) => {
                for problem in &problems {
                    let tone = if *problem == GroupProblem::NothingChanged {
                        Tone::Info
                    } else {
                        Tone::Warn
                    };
                    out = out.child(line(tone, group_problem(problem)));
                }
            }
            Ok(change) => {
                let title = localization::format(
                    "kusto_studio.workload_groups.group_script_title",
                    &[("group", &edit.name)],
                );
                out = out.child(
                    row().child(
                        button(
                            "workload-script",
                            text("kusto_studio.policies.open_script_button"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_group_script(title.clone(), &change, cx);
                        })),
                    ),
                );
            }
        }
        out.into_any_element()
    }

    fn render_rates(&self, editor: &GroupEditor, cx: &mut Context<Self>) -> AnyElement {
        let listed = editor.rates.iter().enumerate().map(|(index, rate)| {
            row().child(mono(rate_text(rate))).child(
                button(
                    ("workload-rate-remove", index),
                    text("kusto_studio.workload_groups.remove_button"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &mut this.editor
                        && index < editor.rates.len()
                    {
                        editor.rates.remove(index);
                    }
                    cx.notify();
                })),
            )
        });
        let max = input_text(&editor.rate_max, cx).parse::<i64>().ok();
        let window = Span::parse(&input_text(&editor.rate_window, cx));
        let kind = match editor.rate {
            RateChoice::Concurrent => max.map(RateKind::Concurrent),
            RateChoice::Requests => max
                .zip(window)
                .map(|(max, window)| RateKind::Requests { max, window }),
            RateChoice::Cpu => max
                .zip(window)
                .map(|(max, window)| RateKind::CpuSeconds { max, window }),
        };
        let new = kind
            .map(|kind| RateLimit {
                enabled: true,
                per_principal: editor.per_principal,
                kind,
            })
            .filter(RateLimit::is_valid);
        let choices = [
            RateChoice::Concurrent,
            RateChoice::Requests,
            RateChoice::Cpu,
        ];
        column()
            .child(heading(text("kusto_studio.workload_groups.rates_heading")))
            .children(listed.collect::<Vec<_>>())
            .child(
                row()
                    .items_end()
                    .child(picker(
                        "workload-rate-kind",
                        rate_choice_name(editor.rate),
                        choices
                            .into_iter()
                            .map(|c| (rate_choice_name(c), c == editor.rate, c))
                            .collect(),
                        cx,
                        |this: &mut Self, choice, _, _| {
                            if let Some(editor) = &mut this.editor {
                                editor.rate = choice;
                            }
                        },
                    ))
                    .child(labelled(
                        text("kusto_studio.workload_groups.rate_max_label"),
                        input_box(&editor.rate_max, 120.0),
                    ))
                    .when(editor.rate != RateChoice::Concurrent, |d| {
                        d.child(labelled(
                            text("kusto_studio.workload_groups.rate_window_label"),
                            input_box(&editor.rate_window, 100.0),
                        ))
                    })
                    .child(toggle(
                        "workload-rate-principal",
                        text("kusto_studio.workload_groups.per_principal_label"),
                        editor.per_principal,
                        cx,
                        |this: &mut Self, on, _| {
                            if let Some(editor) = &mut this.editor {
                                editor.per_principal = on;
                            }
                        },
                    ))
                    .child(
                        button(
                            "workload-rate-add",
                            text("kusto_studio.workload_groups.add_button"),
                        )
                        .disabled(new.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let (Some(editor), Some(rate)) = (&mut this.editor, new.clone()) {
                                editor.rates.push(RateEntry::Known(rate));
                            }
                            cx.notify();
                        })),
                    ),
            )
            .child(dim(text("kusto_studio.workload_groups.rate_bounds_note")))
            .into_any_element()
    }

    fn render_rule_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let form = &self.form;
        let rules = self.rules.iter().enumerate().map(|(index, rule)| {
            row()
                .child(mono(format!(
                    "{}. {}",
                    localization::count(index + 1),
                    rule_text(rule)
                )))
                .child(
                    button(
                        ("workload-rule-remove", index),
                        text("kusto_studio.workload_groups.remove_button"),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if index < this.rules.len() {
                            this.rules.remove(index);
                        }
                        this.write_rules(window, cx);
                    })),
                )
        });
        let types = [None, Some(RequestType::Query), Some(RequestType::Command)];
        let groups: Vec<(String, bool, String)> = self
            .known_groups()
            .iter()
            .filter(|group| {
                matches!(
                    group_kind(&group.name),
                    GroupKind::Custom | GroupKind::Default
                )
            })
            .map(|g| (g.name.clone(), g.name == form.group, g.name.clone()))
            .collect();
        let value = input_text(&form.value, cx);
        column()
            .child(dim(text("kusto_studio.workload_groups.rules_note")))
            .children(rules.collect::<Vec<_>>())
            .child(
                row()
                    .items_end()
                    .child(picker(
                        "workload-rule-property",
                        property_name(form.property),
                        Property::ALL
                            .into_iter()
                            .map(|p| (property_name(p), p == form.property, p))
                            .collect(),
                        cx,
                        |this: &mut Self, property, _, _| this.form.property = property,
                    ))
                    .when(form.property != Property::MemberOf, |d| {
                        d.child(picker(
                            "workload-rule-test",
                            test_name(form.test),
                            Test::ALL
                                .into_iter()
                                .map(|t| (test_name(t), t == form.test, t))
                                .collect(),
                            cx,
                            |this: &mut Self, test, _, _| this.form.test = test,
                        ))
                    })
                    .child(input_box(&form.value, 200.0))
                    .child(picker(
                        "workload-rule-type",
                        request_type_name(form.request_type),
                        types
                            .into_iter()
                            .map(|t| (request_type_name(t), t == form.request_type, t))
                            .collect(),
                        cx,
                        |this: &mut Self, kind, _, _| this.form.request_type = kind,
                    ))
                    .child(labelled(
                        text("kusto_studio.workload_groups.rule_group_label"),
                        picker(
                            "workload-rule-group",
                            form.group.clone(),
                            groups,
                            cx,
                            |this: &mut Self, group, _, _| this.form.group = group,
                        ),
                    ))
                    .child(
                        button(
                            "workload-rule-add",
                            text("kusto_studio.workload_groups.add_button"),
                        )
                        .disabled(value.is_empty())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.rules.push(Rule {
                                    property: this.form.property,
                                    test: this.form.test,
                                    value: value.clone(),
                                    request_type: this.form.request_type,
                                    group: this.form.group.clone(),
                                });
                                this.write_rules(window, cx);
                            },
                        )),
                    ),
            )
            .into_any_element()
    }

    /// Put the rules' function in the box, replacing what is there.
    fn write_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let function = rules_function(&self.rules);
        self.function
            .update(cx, |state, cx| state.set_value(function, window, cx));
        cx.notify();
    }

    /// Show the function in force each time it is read, unless the user has
    /// written another one. Their text stays, and the page shows what the
    /// cluster has beside it.
    fn load_function(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.function_loaded {
            return;
        }
        let Some(state) = &self.classification else {
            return;
        };
        self.function_loaded = true;
        let enabled = match state {
            State::Unreadable(_) => return,
            State::Set(stored) if stored.json.is_none() => return,
            State::Set(stored) => stored.enabled().unwrap_or(self.loaded_enabled),
            State::Unset => true,
        };
        let now = current_function(state).unwrap_or_default().to_string();
        if self.enabled == self.loaded_enabled {
            self.enabled = enabled;
        }
        self.loaded_enabled = enabled;
        let shown = area_text(&self.function, cx);
        if follows_cluster(&shown, &self.loaded_function) && !same_function(&shown, &now) {
            // The rules listed wrote the text that is being replaced.
            self.rules.clear();
            let now = now.clone();
            self.function
                .update(cx, |state, cx| state.set_value(now, window, cx));
        }
        self.loaded_function = now;
    }

    fn render_classification(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut out = panel().child(heading(text(
            "kusto_studio.workload_groups.classification_heading",
        )));
        out = match &self.classification {
            None => out.child(kit::loading()),
            Some(State::Unset) => out.child(dim(text(
                "kusto_studio.workload_groups.classification_unset_note",
            ))),
            Some(State::Unreadable(why)) => out.child(line(Tone::Bad, words::unreadable(why))),
            Some(State::Set(stored)) => out.child(match stored.enabled() {
                Some(true) => line(
                    Tone::Good,
                    text("kusto_studio.workload_groups.classification_on_note"),
                ),
                Some(false) => line(
                    Tone::Warn,
                    text("kusto_studio.workload_groups.classification_off_note"),
                ),
                None => line(
                    Tone::Bad,
                    text("kusto_studio.policies.unread_not_understood"),
                ),
            }),
        };
        out = out
            .child(self.render_rule_form(cx))
            .child(labelled(
                text("kusto_studio.workload_groups.function_label"),
                area_box(&self.function),
            ))
            .child(toggle(
                "workload-enabled",
                text("kusto_studio.workload_groups.enabled_label"),
                self.enabled,
                cx,
                |this: &mut Self, on, _| this.enabled = on,
            ));
        let function = area_text(&self.function, cx);
        if function.trim().is_empty() {
            return out.into_any_element();
        }
        let current = self.classification.as_ref().and_then(current_function);
        if let Some(current) = current.filter(|current| !same_function(current, &function)) {
            out = out
                .child(line(
                    Tone::Warn,
                    text("kusto_studio.workload_groups.replaces_function_warning"),
                ))
                .child(mono(current.to_string()).whitespace_normal());
        }
        if let Err(problem) = check_function(&function) {
            return out
                .child(line(Tone::Warn, function_problem(&problem)))
                .into_any_element();
        }
        let mut buttons = row();
        match (
            classification_change(&function, self.enabled),
            self.classification_readings(),
        ) {
            (Ok(_), Some(readings)) if matches!(readings[0].state, State::Unreadable(_)) => {
                out = out.child(line(Tone::Bad, words::refused(Refused::CurrentUnknown)));
            }
            (Ok(change), Some(readings)) => {
                let function = function.clone();
                buttons = buttons.child(
                    button(
                        "workload-function-script",
                        text("kusto_studio.policies.open_script_button"),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Ok(script) = function_script(&change, &function, &readings) {
                            let title = words::kind(PolicyKind::RequestClassification);
                            let note = read_note(this.read_at, true);
                            this.ctx.open_kql(title, note + &script, cx);
                        }
                    })),
                );
            }
            _ => {}
        }
        let query = preview_query(&function, PREVIEW_HOURS);
        let have_groups = self.groups.ready().is_some();
        out = match query {
            Some(query) if have_groups => {
                let function = function.clone();
                buttons = buttons.child(
                    button(
                        "workload-preview",
                        text("kusto_studio.workload_groups.preview_button"),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_preview(function.clone(), query.clone(), cx);
                        cx.notify();
                    })),
                );
                out
            }
            Some(_) => out.child(dim(text(
                "kusto_studio.workload_groups.preview_needs_groups_note",
            ))),
            None => out.child(dim(text(
                "kusto_studio.workload_groups.preview_not_possible_note",
            ))),
        };
        out = out.child(buttons);
        if let Some(preview) = self.preview.as_ref().filter(|p| p.function == function) {
            out = out.child(self.render_preview(preview));
        }
        out.into_any_element()
    }

    fn render_preview(&self, preview: &Preview) -> AnyElement {
        let found = match &preview.result {
            Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Idle => {
                return line(
                    Tone::Bad,
                    text("kusto_studio.policies.unread_not_understood"),
                )
                .into_any_element();
            }
            Load::Ready(found) => found,
        };
        let total: i64 = found.iter().map(|m| m.requests).sum();
        let moved: i64 = found
            .iter()
            .filter(|m| !m.stays())
            .map(|m| m.requests)
            .sum();
        let mut out = column()
            .child(line(
                if moved == 0 { Tone::Info } else { Tone::Warn },
                localization::format(
                    "kusto_studio.workload_groups.preview_summary",
                    &[
                        ("moved", localization::count(moved)),
                        ("total", localization::count(total)),
                        ("hours", localization::count(PREVIEW_HOURS)),
                    ],
                ),
            ))
            .child(dim(localization::format(
                "kusto_studio.workload_groups.preview_scope_note",
                &[("count", localization::count(PREVIEW_REQUESTS))],
            )));
        for name in found.iter().filter_map(|m| m.unknown_group.as_ref()) {
            out = out.child(line(
                Tone::Warn,
                localization::format(
                    "kusto_studio.workload_groups.unknown_group_warning",
                    &[("group", name)],
                ),
            ));
        }
        for gap in gaps(&preview.function) {
            out = out.child(line(Tone::Warn, gap_text(gap)));
        }
        out.children(preview.grid.clone().map(|grid| {
            gpui::div()
                .h(gpui::px(crate::theme::Theme::scaled(220.0)))
                .child(grid)
        }))
        .into_any_element()
    }
}

/// The function the cluster has, on or off.
fn current_function(state: &State) -> Option<&str> {
    state
        .stored()?
        .json
        .as_ref()?
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("ClassificationFunction"))?
        .1
        .as_str()
        .filter(|function| !function.trim().is_empty())
}

fn same_function(a: &str, b: &str) -> bool {
    a.trim().lines().eq(b.trim().lines())
}

/// Whether the box holds nothing of the user's own.
fn follows_cluster(shown: &str, loaded: &str) -> bool {
    shown.trim().is_empty() || same_function(shown, loaded)
}

/// The script that installs `function`. One that replaces another function
/// says so at the top; the old text is in the comments below the command.
fn function_script(
    change: &Change,
    function: &str,
    readings: &[Reading],
) -> Result<String, Refused> {
    let mut words = script_words(change, readings);
    let current = readings.first().and_then(|r| current_function(&r.state));
    if current.is_some_and(|current| !same_function(current, function)) {
        words.intro.push(text(
            "kusto_studio.workload_groups.replaces_function_comment",
        ));
    }
    change.script(readings, &words)
}

fn group_words(title: String, notes: Vec<String>) -> ScriptWords {
    let mut intro = vec![title];
    intro.extend(notes);
    ScriptWords {
        intro,
        way_back: text("kusto_studio.policies.way_back_comment"),
        old_value: text("kusto_studio.policies.old_value_comment"),
    }
}

fn moves_table(moves: &[Move]) -> sqlly_kusto::RawTable {
    let mut table = text_table(
        vec![
            text("kusto_studio.workload_groups.now_column"),
            text("kusto_studio.workload_groups.then_column"),
            text("kusto_studio.workload_groups.requests_column"),
            text("kusto_studio.workload_groups.cpu_column"),
        ],
        moves
            .iter()
            .map(|m| {
                vec![
                    m.from.clone(),
                    match &m.unknown_group {
                        Some(group) => localization::format(
                            "kusto_studio.workload_groups.unknown_group_cell",
                            &[("default_group", m.to.as_str()), ("group", group.as_str())],
                        ),
                        None => m.to.clone(),
                    },
                    String::new(),
                    String::new(),
                ]
            })
            .collect(),
    );
    // The figures as numbers, so they line up and sort as such.
    table.columns[2].data_type = "long".to_string();
    table.columns[3].data_type = "real".to_string();
    for (row, m) in table.rows.iter_mut().zip(moves) {
        row[2] = CellValue::I64(m.requests);
        row[3] = m.cpu_seconds.map_or(CellValue::Null, |cpu| {
            CellValue::F64((cpu * 10.0).round() / 10.0)
        });
    }
    table
}

fn limit_name(limit: Limit) -> String {
    text(match limit {
        Limit::DataScope => "kusto_studio.workload_groups.data_scope_label",
        Limit::MemoryPerQueryPerNode => "kusto_studio.workload_groups.query_memory_label",
        Limit::MemoryPerIterator => "kusto_studio.workload_groups.iterator_memory_label",
        Limit::FanoutThreads => "kusto_studio.workload_groups.fanout_threads_label",
        Limit::FanoutNodes => "kusto_studio.workload_groups.fanout_nodes_label",
        Limit::ResultRecords => "kusto_studio.workload_groups.result_records_label",
        Limit::ResultBytes => "kusto_studio.workload_groups.result_bytes_label",
        Limit::ExecutionTime => "kusto_studio.workload_groups.execution_time_label",
    })
}

/// The name of a limit in front of its value, without the form's examples.
fn limit_summary(limit: Limit) -> String {
    match limit {
        Limit::DataScope => text("kusto_studio.workload_groups.data_scope_summary"),
        Limit::ExecutionTime => text("kusto_studio.workload_groups.execution_time_summary"),
        _ => limit_name(limit),
    }
}

fn rate_choice_name(choice: RateChoice) -> String {
    text(match choice {
        RateChoice::Concurrent => "kusto_studio.workload_groups.rate_concurrent_label",
        RateChoice::Requests => "kusto_studio.workload_groups.rate_requests_label",
        RateChoice::Cpu => "kusto_studio.workload_groups.rate_cpu_label",
    })
}

fn rate_text(entry: &RateEntry) -> String {
    let rate = match entry {
        RateEntry::Other(json) => return json.to_string(),
        RateEntry::Known(rate) => rate,
    };
    let (choice, max, window) = match &rate.kind {
        RateKind::Concurrent(max) => (RateChoice::Concurrent, *max, None),
        RateKind::Requests { max, window } => (RateChoice::Requests, *max, Some(*window)),
        RateKind::CpuSeconds { max, window } => (RateChoice::Cpu, *max, Some(*window)),
    };
    let mut out = format!("{}: {}", rate_choice_name(choice), localization::count(max));
    if let Some(window) = window {
        out.push_str(&format!(" / {}", window.kql()));
    }
    if rate.per_principal {
        out.push_str(&format!(
            " ({})",
            text("kusto_studio.workload_groups.per_principal_label")
        ));
    }
    if !rate.enabled {
        out.push_str(&format!(
            " ({})",
            text("kusto_studio.workload_groups.rate_off_label")
        ));
    }
    out
}

fn property_name(property: Property) -> String {
    text(match property {
        Property::Application => "kusto_studio.workload_groups.property_application",
        Property::Database => "kusto_studio.workload_groups.property_database",
        Property::Principal => "kusto_studio.workload_groups.property_principal",
        Property::RequestType => "kusto_studio.workload_groups.property_request_type",
        Property::MemberOf => "kusto_studio.workload_groups.property_member_of",
        Property::Consistency => "kusto_studio.workload_groups.property_consistency",
        Property::Description => "kusto_studio.workload_groups.property_description",
        Property::Text => "kusto_studio.workload_groups.property_text",
    })
}

fn test_name(test: Test) -> String {
    text(match test {
        Test::Equals => "kusto_studio.workload_groups.test_equals",
        Test::Has => "kusto_studio.workload_groups.test_has",
        Test::StartsWith => "kusto_studio.workload_groups.test_starts_with",
    })
}

fn request_type_name(kind: Option<RequestType>) -> String {
    text(match kind {
        None => "kusto_studio.workload_groups.type_any",
        Some(RequestType::Query) => "kusto_studio.workload_groups.type_queries",
        Some(RequestType::Command) => "kusto_studio.workload_groups.type_commands",
    })
}

fn rule_text(rule: &Rule) -> String {
    let test = match rule.property {
        Property::MemberOf => String::new(),
        _ => format!(" {}", test_name(rule.test)),
    };
    let only = match rule.request_type {
        None => String::new(),
        kind => format!(" ({})", request_type_name(kind)),
    };
    format!(
        "{}{test} {}{only} → {}",
        property_name(rule.property),
        rule.value,
        rule.group
    )
}

fn gap_text(gap: Gap) -> String {
    text(match gap {
        Gap::Membership => "kusto_studio.workload_groups.gap_membership_note",
        Gap::Consistency => "kusto_studio.workload_groups.gap_consistency_note",
        Gap::Description => "kusto_studio.workload_groups.gap_description_note",
        Gap::Text => "kusto_studio.workload_groups.gap_text_note",
        Gap::Clock => "kusto_studio.workload_groups.gap_clock_note",
    })
}

fn function_problem(problem: &FunctionProblem) -> String {
    match problem {
        FunctionProblem::Empty => text("kusto_studio.workload_groups.function_empty_error"),
        FunctionProblem::Forbidden(word) => localization::format(
            "kusto_studio.workload_groups.function_forbidden_error",
            &[("name", word)],
        ),
    }
}

fn group_problem(problem: &GroupProblem) -> String {
    let about =
        |key: &str, limit: Limit| localization::format(key, &[("limit", limit_name(limit))]);
    match problem {
        GroupProblem::BadName => text("kusto_studio.workload_groups.bad_name_error"),
        GroupProblem::NameTaken => text("kusto_studio.workload_groups.name_taken_error"),
        GroupProblem::TooManyGroups => text("kusto_studio.workload_groups.too_many_error"),
        GroupProblem::NotEditable => text("kusto_studio.workload_groups.not_editable_error"),
        GroupProblem::CurrentUnknown => text("kusto_studio.workload_groups.group_unread_error"),
        GroupProblem::BadLimit(limit) => {
            about("kusto_studio.workload_groups.bad_limit_error", *limit)
        }
        GroupProblem::LimitNotAllowed(limit) => about(
            "kusto_studio.workload_groups.limit_not_allowed_error",
            *limit,
        ),
        GroupProblem::DefaultNeedsLimit(limit) => about(
            "kusto_studio.workload_groups.default_needs_limit_error",
            *limit,
        ),
        GroupProblem::DefaultNeedsConcurrent => {
            text("kusto_studio.workload_groups.default_needs_concurrent_error")
        }
        GroupProblem::BadRateLimit => text("kusto_studio.workload_groups.rate_bounds_note"),
        GroupProblem::NothingChanged => text("kusto_studio.workload_groups.nothing_changed_note"),
    }
}

impl Render for WorkloadGroupsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.load_function(window, cx);
        let groups = self.render_groups(cx);
        let editor = self
            .editor
            .as_ref()
            .map(|editor| self.render_editor(editor, cx));
        let classification = self.render_classification(cx);
        kit::page(
            "workload-groups-page",
            text("kusto_studio.workload_groups.page_title"),
            text("kusto_studio.workload_groups.page_summary"),
        )
        .child(
            row().child(
                button(
                    "workload-refresh",
                    text("kusto_studio.shared.refresh_button"),
                )
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            ),
        )
        .children(editor)
        .child(groups)
        .child(classification)
    }
}

#[cfg(test)]
mod tests {
    use sqlly_kusto::policies::Stored;

    use super::*;

    #[test]
    fn the_figures_of_the_preview_are_numbers() {
        let table = moves_table(&[Move {
            from: "default".to_string(),
            to: "big".to_string(),
            unknown_group: None,
            requests: 1_200,
            cpu_seconds: Some(1.26),
        }]);
        assert_eq!(table.rows[0][2], CellValue::I64(1_200));
        assert_eq!(table.rows[0][3], CellValue::F64(1.3));
        assert_eq!(table.columns[2].data_type, "long");
        assert_eq!(table.columns[3].data_type, "real");
    }

    fn cluster(function: &str) -> State {
        State::Set(Stored::new(
            serde_json::json!({ "IsEnabled": true, "ClassificationFunction": function })
                .to_string(),
        ))
    }

    fn script(function: &str, state: State) -> String {
        let change = classification_change(function, true).expect("a function");
        let readings = [Reading {
            scope: Scope::Cluster,
            state,
        }];
        function_script(&change, function, &readings).expect("a script")
    }

    #[test]
    fn refresh_follows_the_cluster_until_the_user_writes_something() {
        assert!(follows_cluster("", "'old'"));
        assert!(follows_cluster("case(a,\n b)\n", "case(a,\r\n b)"));
        assert!(!follows_cluster("'mine'", "'old'"));
        assert!(!follows_cluster("'mine'", ""));
    }

    #[test]
    fn a_replaced_function_is_named_and_kept_as_a_comment() {
        let note = text("kusto_studio.workload_groups.replaces_function_comment");
        let old = "case(request_properties.current_application == 'Ours',\n 'Ours', 'default')";
        let replaced = script("'default'", cluster(old));
        assert!(replaced.contains(&format!("// {note}")), "{replaced}");
        for line in old.lines() {
            assert!(replaced.contains(&format!("// {line}")), "{replaced}");
        }
        // Switching the same function on or off replaces nothing.
        assert!(!script(old, cluster(old)).contains(&note));
        assert!(!script("'default'", State::Unset).contains(&note));
        assert!(!script("'default'", cluster(" ")).contains(&note));
    }

    #[test]
    fn the_function_is_found_whatever_case_its_name_has() {
        let state = State::Set(Stored::new(r#"{"classificationFunction":"'a'"}"#));
        assert_eq!(current_function(&state), Some("'a'"));
        assert_eq!(current_function(&State::Unset), None);
    }
}
