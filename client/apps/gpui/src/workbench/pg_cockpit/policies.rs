//! Row-level security: which tables have it, their policies, an editor, and
//! what a chosen role would see.

use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{Context, Entity, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{InputState, Textarea, TextareaState};
use sqlly_services::pg_cockpit::policies::{
    Policy, PolicyProblem, ROLES_SQL, RlsSwitch, RlsTable, TABLES_SQL, check_role, command_sql,
    create_script, drop_policy_script, edit_script, load_snapshot, parse_settings, policies_sql,
    preview_script, probe_role, read_policies, read_roles, read_tables, switch_script, takes_check,
    takes_using,
};
use sqlly_services::security_simulator::{
    PolicyCommand, ProbeError, ProbeExecutionResult, SecuritySnapshot,
};

use super::super::kit::{self, CancelOnDrop, Load};
use super::policy_views::{
    Checked, decisions_grid, kind_label, live_view, policies_grid, result_view, tables_grid,
};
use super::ui::Choice;
use super::{Target, ui};
use crate::localization;
use crate::security_simulator::labels::probe_error_message;

const COMMANDS: [PolicyCommand; 5] = [
    PolicyCommand::All,
    PolicyCommand::Select,
    PolicyCommand::Insert,
    PolicyCommand::Update,
    PolicyCommand::Delete,
];

struct Editor {
    before: Option<Policy>,
    name: Entity<InputState>,
    command: PolicyCommand,
    permissive: bool,
    /// Empty: everyone.
    roles: Vec<String>,
    role: Choice,
    using: Entity<TextareaState>,
    check: Entity<TextareaState>,
    problem: Option<String>,
}

#[derive(Default)]
struct Catalog {
    tables: Vec<RlsTable>,
    policies: Vec<Policy>,
    roles: Vec<(String, bool)>,
    truncated: bool,
}

/// The settings, and the draft where the check goes by it.
type Asked = (String, Option<Policy>);

pub(super) struct PoliciesPane {
    target: Target,
    /// Filled read by read; shown when `state` is ready.
    catalog: Catalog,
    state: Load<()>,
    tables_grid: ui::Grid,
    /// The table `policies_grid` lists.
    listed: Option<usize>,
    policies_grid: ui::Grid,
    editor: Option<Editor>,
    role: Option<Choice>,
    settings: Entity<TextareaState>,
    use_draft: bool,
    snapshot: Load<SecuritySnapshot>,
    /// The form as it was at the last check.
    asked: Option<Asked>,
    checked: Option<Checked>,
    problem: Option<String>,
    asking_live: bool,
    live: Load<Result<ProbeExecutionResult, ProbeError>>,
    /// The connection's safety settings refuse to take on a role.
    locked: bool,
    production: bool,
    _reads: Option<CancelOnDrop>,
    _check: Option<CancelOnDrop>,
}

fn problem_text(problem: PolicyProblem) -> String {
    localization::text(match problem {
        PolicyProblem::NoName => "workbench.pg_cockpit.policies.no_name",
        PolicyProblem::NoExpression => "workbench.pg_cockpit.policies.no_expression",
        PolicyProblem::BadExpression => "workbench.pg_cockpit.policies.bad_expression",
        PolicyProblem::NeedsServer10 => "workbench.pg_cockpit.policies.needs_server",
    })
}

fn text_area(value: String, window: &mut Window, cx: &mut gpui::App) -> Entity<TextareaState> {
    cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(2, 8)
            .default_value(value)
    })
}

impl PoliciesPane {
    pub fn new(target: Target, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            target,
            catalog: Catalog::default(),
            state: Load::Idle,
            tables_grid: None,
            listed: None,
            policies_grid: None,
            editor: None,
            role: None,
            settings: text_area(String::new(), window, cx),
            use_draft: false,
            snapshot: Load::Idle,
            asked: None,
            checked: None,
            problem: None,
            asking_live: false,
            live: Load::Idle,
            locked: true,
            production: true,
            _reads: None,
            _check: None,
        };
        this.load(cx);
        this
    }

    /// Go by the connection and its safety settings as they are now.
    fn refresh(&mut self) {
        self.target.refresh();
        let limits = self.target.limits();
        self.locked = limits.reads_only || self.target.profile.auto_wrap_rollback;
        self.production = limits.production;
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.refresh();
        self.catalog = Catalog::default();
        self.state = Load::Loading;
        self.tables_grid = None;
        self.listed = None;
        self.policies_grid = None;
        self.editor = None;
        self.role = None;
        self.snapshot = Load::Idle;
        self.clear_check();
        self.read(TABLES_SQL.to_string(), cx, |this, table, cx| {
            this.catalog.tables = read_tables(table);
            this.tables_grid = tables_grid(&this.catalog.tables, cx);
            let sql = policies_sql(this.target.env.version);
            this.read(sql, cx, |this, table, cx| {
                this.catalog.policies = read_policies(table);
                this.read(ROLES_SQL.to_string(), cx, |this, table, _| {
                    this.catalog.roles = read_roles(table);
                    this.state = Load::Ready(());
                });
            });
        });
    }

    fn read(
        &mut self,
        sql: String,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, &sqlly_services::tool_read::ToolTable, &mut Context<Self>)
        + 'static,
    ) {
        let read = kit::run_read(
            &self.target.ctx,
            &self.target.profile,
            sql,
            cx,
            move |this: &mut Self, result, cx| match result {
                Ok(table) => {
                    this.catalog.truncated |= table.truncated;
                    done(this, &table, cx);
                }
                Err(error) => this.state = Load::Error(error),
            },
        );
        self._reads = Some(read);
    }

    /// Open a script that changes what a role sees. The catalogs read before
    /// it runs say nothing about the time after.
    fn open_change(&mut self, title: String, script: String, cx: &mut Context<Self>) {
        self.clear_check();
        self.snapshot = Load::Idle;
        self.target.open(title, script, cx);
    }

    fn clear_check(&mut self) {
        self.asked = None;
        self.checked = None;
        self.problem = None;
        self.asking_live = false;
        self.live = Load::Idle;
        self._check = None;
        // Nobody hears the end of a read that was stopped.
        if self.snapshot.is_loading() {
            self.snapshot = Load::Idle;
        }
    }

    fn table(&self) -> Option<&RlsTable> {
        self.catalog.tables.get(self.listed?)
    }

    fn table_policies(&self) -> Vec<Policy> {
        let Some(table) = self.table() else {
            return Vec::new();
        };
        self.catalog
            .policies
            .iter()
            .filter(|p| p.schema == table.schema && p.table == table.table)
            .cloned()
            .collect()
    }

    /// Follow the selection of the tables grid.
    fn follow_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.role.is_none() && self.state.ready().is_some() {
            let names = self.catalog.roles.iter().map(|(name, _)| name.clone());
            self.role = Some(Choice::new(names.collect(), None, window, cx).on_pick(
                window,
                cx,
                |this: &mut Self, _, _| this.clear_check(),
            ));
        }
        let selected = ui::selected(&self.tables_grid, cx);
        if selected.is_none() || selected == self.listed {
            return;
        }
        self.listed = selected;
        self.editor = None;
        self.use_draft = false;
        self.clear_check();
        self.policies_grid = policies_grid(&self.table_policies(), cx);
    }

    fn edit(&mut self, before: Option<Policy>, window: &mut Window, cx: &mut Context<Self>) {
        let names = self.catalog.roles.iter().map(|(name, _)| name.clone());
        let role = Choice::new(names.collect(), None, window, cx);
        let start = before.as_ref();
        self.editor = Some(Editor {
            name: ui::text_input(start.map_or("", |p| p.name.as_str()), window, cx),
            command: start.map_or(PolicyCommand::All, |p| p.command),
            permissive: start.is_none_or(|p| p.permissive),
            roles: start.map(|p| p.roles.clone()).unwrap_or_default(),
            role,
            using: text_area(
                start.and_then(|p| p.using.clone()).unwrap_or_default(),
                window,
                cx,
            ),
            check: text_area(
                start.and_then(|p| p.check.clone()).unwrap_or_default(),
                window,
                cx,
            ),
            problem: None,
            before,
        });
    }

    fn draft(&self, cx: &Context<Self>) -> Option<Policy> {
        let (editor, table) = (self.editor.as_ref()?, self.table()?);
        let policy = Policy {
            schema: table.schema.clone(),
            table: table.table.clone(),
            name: ui::input_text(&editor.name, cx),
            command: editor.command,
            permissive: editor.permissive,
            roles: editor.roles.clone(),
            using: Some(editor.using.read(cx).value().to_string()),
            check: Some(editor.check.read(cx).value().to_string()),
        };
        Some(policy.normalized())
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft(cx) else {
            return;
        };
        let version = self.target.env.version;
        let before = self.editor.as_ref().and_then(|e| e.before.clone());
        let script = match &before {
            Some(before) => edit_script(before, &draft, version),
            None => create_script(&draft, version).map(Some),
        };
        let problem = match script {
            Ok(Some(script)) => {
                self.open_change(draft.name.clone(), script, cx);
                None
            }
            Ok(None) => Some(localization::text("workbench.pg_cockpit.shared.no_change")),
            Err(problem) => Some(problem_text(problem)),
        };
        if let Some(editor) = &mut self.editor {
            editor.problem = problem;
        }
    }

    fn asking(&self, cx: &Context<Self>) -> Asked {
        let draft = if self.use_draft { self.draft(cx) } else { None };
        (self.settings.read(cx).value().to_string(), draft)
    }

    /// An answer under a form that asks something else would be read as the
    /// answer to that.
    fn follow_form(&mut self, cx: &Context<Self>) {
        if self
            .asked
            .as_ref()
            .is_some_and(|asked| *asked != self.asking(cx))
        {
            self.clear_check();
        }
    }

    /// The role and the settings of the check, or what is wrong with them.
    fn subject(&self, cx: &Context<Self>) -> Result<(String, BTreeMap<String, String>), String> {
        let role = self
            .role
            .as_ref()
            .and_then(|role| role.name(cx))
            .ok_or_else(|| localization::text("workbench.pg_cockpit.policies.pick_role"))?;
        let settings = parse_settings(&self.settings.read(cx).value()).map_err(|line| {
            localization::format(
                "workbench.pg_cockpit.policies.bad_setting",
                &[("line", line)],
            )
        })?;
        Ok((role, settings))
    }

    /// Reads the catalogs every time: a script of this tab, or somebody else,
    /// may have changed them since the last check.
    fn check(&mut self, cx: &mut Context<Self>) {
        self.clear_check();
        self.asked = Some(self.asking(cx));
        self.refresh();
        if let Err(problem) = self.subject(cx) {
            self.problem = Some(problem);
            return;
        }
        self.snapshot = Load::Loading;
        let executor = self
            .target
            .ctx
            .services(&self.target.profile)
            .queries
            .clone();
        let profile = self.target.profile.clone();
        let work = kit::run_signed(
            &self.target.ctx,
            [profile],
            cx,
            move |[profile], cancel| load_snapshot(executor, profile, cancel),
            |this: &mut Self, result, cx| match result {
                Ok(snapshot) => {
                    this.snapshot = Load::Ready(snapshot);
                    this.decide(cx);
                }
                Err(error) => this.snapshot = Load::Error(error),
            },
        );
        self._check = Some(work);
    }

    fn decide(&mut self, cx: &mut Context<Self>) {
        let (role, settings) = match self.subject(cx) {
            Ok(subject) => subject,
            Err(problem) => {
                self.problem = Some(problem);
                return;
            }
        };
        let draft = if self.use_draft { self.draft(cx) } else { None };
        if let Some(problem) = draft
            .as_ref()
            .and_then(|draft| draft.problem(self.target.env.version))
        {
            self.problem = Some(problem_text(problem));
            return;
        }
        let before = self.editor.as_ref().and_then(|e| e.before.as_ref());
        let (Some(table), Some(snapshot)) = (self.table(), self.snapshot.ready()) else {
            return;
        };
        let change = draft.as_ref().map(|draft| (before, draft));
        let decisions = check_role(snapshot, table, &role, &settings, change);
        let name = (table.schema.clone(), table.table.clone());
        let grid = decisions_grid(&decisions, cx);
        self.checked = Some(Checked {
            role,
            table: name,
            with_draft: draft.is_some(),
            decisions,
            grid,
        });
    }

    fn check_live(&mut self, cx: &mut Context<Self>) {
        self.asking_live = false;
        self.refresh();
        if self.locked {
            // The page says why under the buttons.
            return;
        }
        let subject = match self.subject(cx) {
            Ok(subject) => subject,
            Err(problem) => {
                self.problem = Some(problem);
                return;
            }
        };
        let (Some(table), Some(snapshot)) = (self.table().cloned(), self.snapshot.ready().cloned())
        else {
            return;
        };
        self.live = Load::Loading;
        let executor = self
            .target
            .ctx
            .services(&self.target.profile)
            .queries
            .clone();
        let (profile, production) = (self.target.profile.clone(), self.production);
        let mask = kit::error_mask(&profile);
        let work = kit::run_signed(
            &self.target.ctx,
            [profile],
            cx,
            move |[profile], cancel| async move {
                Ok(probe_role(
                    executor, profile, snapshot, table, subject, production, mask, cancel,
                )
                .await)
            },
            |this: &mut Self, result, _| {
                this.live = match result {
                    Ok(result) => Load::Ready(result),
                    Err(error) => Load::Error(error),
                };
            },
        );
        self._check = Some(work);
    }

    fn preview(&mut self, cx: &mut Context<Self>) {
        let Some(table) = self.table().cloned() else {
            return;
        };
        match self.subject(cx) {
            Ok((role, settings)) => {
                let script = preview_script(&table, &role, &settings);
                self.target.open(role, script, cx);
            }
            Err(problem) => self.problem = Some(problem),
        }
    }

    fn table_view(&self, table: &RlsTable, cx: &mut Context<Self>) -> gpui::Div {
        let mut switches = ui::row();
        for (id, label, switch, shown) in [
            (
                "pg-cockpit-rls-on",
                localization::text("workbench.pg_cockpit.policies.enable"),
                RlsSwitch::Enable,
                !table.enabled,
            ),
            (
                "pg-cockpit-rls-off",
                localization::text("workbench.pg_cockpit.policies.disable"),
                RlsSwitch::Disable,
                table.enabled,
            ),
            (
                "pg-cockpit-rls-force",
                localization::text("workbench.pg_cockpit.policies.force"),
                RlsSwitch::Force,
                !table.forced,
            ),
            (
                "pg-cockpit-rls-no-force",
                localization::text("workbench.pg_cockpit.policies.no_force"),
                RlsSwitch::NoForce,
                table.forced,
            ),
        ] {
            if !shown {
                continue;
            }
            let table = table.clone();
            switches = switches.child(Button::new(id).label(label).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.open_change(table.table.clone(), switch_script(&table, switch), cx);
                    cx.notify();
                },
            )));
        }
        let policies = self.table_policies();
        let picked = ui::selected(&self.policies_grid, cx)
            .and_then(|i| policies.get(i))
            .cloned();
        let removed = picked.clone();
        let none_permissive = table.enabled
            && !policies.is_empty()
            && !policies.iter().any(|policy| policy.permissive);
        ui::column()
            .child(ui::heading(format!("{}.{}", table.schema, table.table)))
            .children((!table.enabled && !policies.is_empty()).then(|| {
                ui::warning(localization::text(
                    "workbench.pg_cockpit.policies.not_enforced",
                ))
            }))
            .children((table.enabled && policies.is_empty()).then(|| {
                ui::warning(localization::text(
                    "workbench.pg_cockpit.policies.denies_all",
                ))
            }))
            .children(none_permissive.then(|| {
                ui::warning(localization::text(
                    "workbench.pg_cockpit.policies.only_restrictive",
                ))
            }))
            .children((table.enabled && !table.forced).then(|| {
                ui::note(localization::format(
                    "workbench.pg_cockpit.policies.owner_exempt",
                    &[("owner", table.owner.as_str())],
                ))
            }))
            .child(switches)
            .children(
                (!policies.is_empty())
                    .then(|| ui::grid_view(&self.policies_grid, 170.0))
                    .flatten(),
            )
            .child(
                ui::row()
                    .child(
                        Button::new("pg-cockpit-policy-new")
                            .label(new_policy())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit(None, window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-policy-edit")
                            .label(ui::edit_label())
                            .disabled(picked.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit(picked.clone(), window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-policy-drop")
                            .label(localization::text(
                                "workbench.pg_cockpit.policies.drop_policy",
                            ))
                            .disabled(removed.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(policy) = &removed {
                                    this.open_change(
                                        policy.name.clone(),
                                        drop_policy_script(policy),
                                        cx,
                                    );
                                    cx.notify();
                                }
                            })),
                    ),
            )
    }

    fn editor_view(&self, editor: &Editor, cx: &mut Context<Self>) -> gpui::Div {
        let this = cx.entity().downgrade();
        let commands = crate::segmented::segmented_control(
            "pg-cockpit-policy-command",
            COMMANDS.map(|command| (command, command_sql(command))),
            editor.command,
            move |command, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    if let Some(editor) = &mut this.editor {
                        editor.command = command;
                    }
                    cx.notify();
                });
            },
        );
        let this = cx.entity().downgrade();
        let kinds = crate::segmented::segmented_control(
            "pg-cockpit-policy-kind",
            [true, false].map(|permissive| (permissive, kind_label(permissive))),
            editor.permissive,
            move |permissive, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    if let Some(editor) = &mut this.editor {
                        editor.permissive = permissive;
                    }
                    cx.notify();
                });
            },
        );
        let font = crate::theme::Theme::editor_font_family();
        ui::column()
            .child(ui::heading(if editor.before.is_some() {
                localization::text("workbench.pg_cockpit.policies.edit_policy")
            } else {
                new_policy()
            }))
            .child(
                ui::row()
                    .child(ui::labeled_input(ui::name_label(), &editor.name))
                    .child(commands)
                    .child(kinds),
            )
            .child(
                ui::row()
                    .child(ui::labeled(
                        localization::text("workbench.pg_cockpit.policies.applies_to"),
                        editor.role.view(),
                    ))
                    .child(
                        Button::new("pg-cockpit-policy-add-role")
                            .label(localization::text("workbench.pg_cockpit.policies.add_role"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(editor) = &mut this.editor
                                    && let Some(role) = editor.role.name(cx)
                                    && !editor.roles.contains(&role)
                                {
                                    editor.roles.push(role);
                                }
                                cx.notify();
                            })),
                    )
                    .children(editor.roles.iter().enumerate().map(|(i, role)| {
                        Button::new(("pg-cockpit-policy-role", i))
                            .label(format!("{role} ×"))
                            .tooltip(localization::text(
                                "workbench.pg_cockpit.policies.remove_role",
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(editor) = &mut this.editor
                                    && i < editor.roles.len()
                                {
                                    editor.roles.remove(i);
                                }
                                cx.notify();
                            }))
                    })),
            )
            .when(editor.roles.is_empty(), |d| {
                d.child(ui::note(localization::text(
                    "workbench.pg_cockpit.policies.everyone",
                )))
            })
            .when(takes_using(editor.command), |d| {
                d.child(
                    ui::labeled(
                        localization::text("workbench.pg_cockpit.policies.using"),
                        Textarea::new(&editor.using).font_family(font.clone()),
                    )
                    .w_full(),
                )
            })
            .when(takes_check(editor.command), |d| {
                d.child(
                    ui::labeled(
                        localization::text("workbench.pg_cockpit.policies.with_check"),
                        Textarea::new(&editor.check).font_family(font.clone()),
                    )
                    .w_full(),
                )
            })
            .children(editor.problem.clone().map(ui::problem))
            .child(
                ui::row()
                    .child(
                        Button::new("pg-cockpit-policy-save")
                            .primary()
                            .label(ui::create_script_label())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-policy-cancel")
                            .label(ui::cancel_label())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editor = None;
                                this.use_draft = false;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn check_view(&self, cx: &mut Context<Self>) -> gpui::Div {
        let role = self.role.as_ref().map(|role| {
            ui::labeled(
                localization::text("workbench.pg_cockpit.shared.role"),
                role.view(),
            )
        });
        let checked = self.checked.is_some();
        let form = ui::column()
            .child(ui::heading(localization::text(
                "workbench.pg_cockpit.policies.check_title",
            )))
            .child(ui::row().children(role))
            .child(
                ui::labeled(
                    localization::text("workbench.pg_cockpit.policies.settings"),
                    Textarea::new(&self.settings)
                        .font_family(crate::theme::Theme::editor_font_family()),
                )
                .w_full(),
            )
            .when(self.editor.is_some(), |d| {
                d.child(crate::form_controls::checkbox_row(
                    Checkbox::new("pg-cockpit-use-draft")
                        .checked(self.use_draft)
                        .label(localization::text(
                            "workbench.pg_cockpit.policies.use_draft",
                        ))
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.use_draft = *checked;
                            cx.notify();
                        })),
                ))
            })
            .child(
                ui::row()
                    .child(
                        Button::new("pg-cockpit-check-role")
                            .primary()
                            .label(localization::text("workbench.pg_cockpit.policies.check"))
                            .disabled(self.snapshot.is_loading())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.check(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-check-live")
                            .label(localization::text(
                                "workbench.pg_cockpit.policies.check_live",
                            ))
                            .disabled(self.locked || !checked || self.live.is_loading())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.asking_live = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-preview-role")
                            .label(localization::text("workbench.pg_cockpit.policies.preview"))
                            .disabled(self.locked)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.preview(cx);
                                cx.notify();
                            })),
                    ),
            )
            .when(self.locked, |d| {
                d.child(ui::note(localization::text(
                    "workbench.pg_cockpit.policies.role_locked",
                )))
            })
            .children(self.problem.clone().map(ui::problem));
        let question = self.checked.as_ref().filter(|_| self.asking_live).map(|c| {
            ui::question(
                localization::format(
                    "workbench.pg_cockpit.policies.live_question",
                    &[
                        ("connection", self.target.profile.name.as_str()),
                        ("role", c.role.as_str()),
                        ("table", c.table.1.as_str()),
                    ],
                ),
                localization::text("workbench.pg_cockpit.policies.check_live"),
                cx,
                |this: &mut Self, _, cx| this.check_live(cx),
                |this, _| this.asking_live = false,
            )
        });
        let form = form.children(question);
        let form = match &self.snapshot {
            Load::Loading => form.child(kit::loading()),
            Load::Error(error) => form.child(kit::error_block(error)),
            Load::Ready(snapshot) if snapshot.has_incomplete_discovery() => {
                form.child(ui::warning(localization::text(
                    "workbench.pg_cockpit.policies.incomplete",
                )))
            }
            _ => form,
        };
        form.children(self.checked.as_ref().map(result_view))
            .children(match &self.live {
                Load::Idle => None,
                Load::Loading => Some(kit::loading()),
                Load::Error(error) => Some(kit::error_block(error)),
                Load::Ready(Ok(result)) => Some(live_view(result).into_any_element()),
                Load::Ready(Err(error)) => Some(
                    ui::problem(localization::message(probe_error_message(error)))
                        .into_any_element(),
                ),
            })
    }
}

impl Render for PoliciesPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh();
        self.follow_selection(window, cx);
        self.follow_form(cx);
        let body = ui::column();
        match &self.state {
            Load::Ready(()) => {}
            Load::Error(error) => return body.child(kit::error_block(error)),
            _ => return body.child(kit::loading()),
        }
        if self.catalog.tables.is_empty() {
            return body.child(ui::note(localization::text(
                "workbench.pg_cockpit.policies.no_tables",
            )));
        }
        let body = body
            .child(
                ui::row().child(
                    Button::new("pg-cockpit-policies-reload")
                        .label(ui::reload_label())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.load(cx);
                            cx.notify();
                        })),
                ),
            )
            .when(self.catalog.truncated, |body| {
                body.child(ui::warning(ui::truncated_warning()))
            })
            .children(ui::grid_view(&self.tables_grid, 220.0));
        let Some(table) = self.table() else {
            return body.child(ui::note(localization::text(
                "workbench.pg_cockpit.policies.pick_table",
            )));
        };
        let details = self.table_view(table, cx);
        let editor = self
            .editor
            .as_ref()
            .map(|editor| self.editor_view(editor, cx));
        let check = self.check_view(cx);
        body.child(details).children(editor).child(check)
    }
}

fn new_policy() -> String {
    localization::text("workbench.pg_cockpit.policies.new_policy")
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::super::test_support;
    use super::*;

    #[gpui::test]
    fn another_role_ends_a_check_that_still_reads(cx: &mut TestAppContext) {
        let target = test_support::silent_target();
        let (window, pane) =
            test_support::mount(cx, move |window, cx| PoliciesPane::new(target, window, cx));
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let roles = vec!["reader".to_string()];
                    pane.role = Some(Choice::new(roles, Some(0), window, cx));
                    pane.check(cx);
                    assert!(pane.snapshot.is_loading());
                    // What a pick of another role or table calls.
                    pane.clear_check();
                    assert!(!pane.snapshot.is_loading(), "Check can be clicked again");
                })
            })
            .unwrap();
    }

    #[gpui::test]
    fn other_settings_take_the_answer_away(cx: &mut TestAppContext) {
        let target = test_support::silent_target();
        let (window, pane) =
            test_support::mount(cx, move |window, cx| PoliciesPane::new(target, window, cx));
        fn write(
            pane: &PoliciesPane,
            text: &str,
            window: &mut Window,
            cx: &mut Context<PoliciesPane>,
        ) {
            let text = text.to_string();
            pane.settings
                .clone()
                .update(cx, |area, cx| area.set_value(text, window, cx));
        }
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx: &mut Context<PoliciesPane>| {
                    pane.state = Load::Ready(());
                    pane.catalog.tables = vec![RlsTable {
                        schema: "app".into(),
                        table: "invoices".into(),
                        owner: "app".into(),
                        enabled: true,
                        forced: false,
                        policies: 1,
                    }];
                    pane.listed = Some(0);
                    cx.notify();
                    let roles = vec!["reader".to_string()];
                    pane.role = Some(Choice::new(roles, Some(0), window, cx));
                    write(pane, "app.tenant_id=999", window, cx);
                    pane.check(cx);
                    pane.live = Load::Ready(Err(ProbeError::Cancelled));
                })
            })
            .unwrap();
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| assert!(pane.live.ready().is_some()));
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx: &mut Context<PoliciesPane>| {
                    write(pane, "app.tenant_id=42", window, cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| assert!(pane.live.ready().is_none()));
    }
}
