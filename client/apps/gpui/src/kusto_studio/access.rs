//! Access: who holds which role on a database, table, view, function or
//! follower, and scripts that change it, with a warning before a script
//! takes away the user's own admin role.

use std::collections::{BTreeMap, VecDeque};

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::input::InputState;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::access::{
    Assignment, Current, ME_COMMAND, Me, Modification, Origin, PrincipalProblem, PrincipalType,
    Refused, Role, RoleChange, SelfImpact, Target, Verb, change_role, modification_script,
    override_principals, parse_current, parse_me, principal,
};
use sqlly_kusto::policies::{ScriptWords, read_note};

use super::StudioContext;
use super::kit::{self, Load};
use super::policies::read::{Guard, run_full};
use super::policies::widgets::{
    Tone, button, column, dim, heading, input_box, input_text, labelled, line, mono, panel, picker,
    row, text_input, text_table,
};
use crate::localization::{self, text};
use crate::theme::Theme;

const PARALLEL_READS: usize = 4;
/// Objects read by "check every object"; past it the page says how many
/// were left out.
const SCANNED: usize = 200;

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| AccessView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Database,
    Table,
    ExternalTable,
    MaterializedView,
    Function,
    Follower,
}

impl Kind {
    const ALL: [Self; 6] = [
        Self::Database,
        Self::Table,
        Self::MaterializedView,
        Self::Function,
        Self::ExternalTable,
        Self::Follower,
    ];

    fn label(self) -> String {
        text(match self {
            Self::Database => "kusto_studio.policies.level_database",
            Self::Table => "kusto_studio.policies.level_table",
            Self::ExternalTable => "kusto_studio.policies.level_external_table",
            Self::MaterializedView => "kusto_studio.policies.level_view",
            Self::Function => "kusto_studio.access.kind_function",
            Self::Follower => "kusto_studio.access.kind_follower",
        })
    }

    /// The read that lists objects of this kind, for those that have one.
    fn list_command(self) -> Option<&'static str> {
        Some(match self {
            Self::Database | Self::Follower => return None,
            Self::Table => ".show tables | project Name = TableName",
            Self::ExternalTable => ".show external tables | project Name = TableName",
            Self::MaterializedView => ".show materialized-views | project Name",
            Self::Function => ".show functions | project Name",
        })
    }

    fn target(self, name: String) -> Target {
        match self {
            Self::Database => Target::Database(name),
            Self::Table => Target::Table(name),
            Self::ExternalTable => Target::ExternalTable(name),
            Self::MaterializedView => Target::MaterializedView(name),
            Self::Function => Target::Function(name),
            Self::Follower => Target::Follower(name),
        }
    }
}

/// Reading the roles of every object of one kind.
struct Scan {
    kind: Kind,
    /// Objects found but not read.
    left_out: usize,
    list_cut: bool,
    queue: VecDeque<Target>,
    running: Vec<(Target, Guard)>,
    /// `None` for an object whose roles could not be read.
    done: BTreeMap<String, Option<Vec<Assignment>>>,
    grid: Option<Entity<SqllyDataTable>>,
}

struct AccessView {
    ctx: StudioContext,
    kind: Kind,
    names: Load<Vec<String>>,
    names_cut: bool,
    names_guard: Option<Guard>,
    filter: Entity<InputState>,
    target: Option<Target>,
    /// `Idle` once the answer came back unusable.
    current: Load<Current>,
    current_guard: Option<Guard>,
    /// When the read behind `current` began.
    read_at: chrono::DateTime<chrono::Utc>,
    grid: Option<Entity<SqllyDataTable>>,
    me: Option<Me>,
    me_guard: Option<Guard>,
    verb: Verb,
    role: Role,
    who: Vec<String>,
    principal_type: PrincipalType,
    id: Entity<InputState>,
    tenant: Entity<InputState>,
    note: Entity<InputState>,
    scan: Option<Scan>,
}

impl AccessView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            ctx,
            kind: Kind::Database,
            names: Load::Idle,
            names_cut: false,
            names_guard: None,
            filter: text_input("", window, cx),
            target: None,
            current: Load::Idle,
            current_guard: None,
            read_at: chrono::Utc::now(),
            grid: None,
            me: None,
            me_guard: None,
            verb: Verb::Add,
            role: Role::Viewers,
            who: Vec::new(),
            principal_type: PrincipalType::User,
            id: text_input("", window, cx),
            tenant: text_input("", window, cx),
            note: text_input("", window, cx),
            scan: None,
        };
        let ctx = view.ctx.clone();
        view.me_guard = Some(run_full(&ctx, ME_COMMAND, cx, |this, result, _| {
            this.me_guard = None;
            this.me = result.ok().and_then(|table| parse_me(&table));
        }));
        view.choose_kind(Kind::Database, cx);
        view
    }

    fn choose_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        self.kind = kind;
        self.scan = None;
        self.target = None;
        self.names = Load::Idle;
        self.names_cut = false;
        self.names_guard = None;
        let Some(command) = kind.list_command() else {
            return self.open(kind.target(self.ctx.database()), cx);
        };
        self.names = Load::Loading;
        let ctx = self.ctx.clone();
        self.names_guard = Some(run_full(&ctx, command, cx, |this, result, _| {
            this.names_guard = None;
            this.names = match result {
                Ok(table) => {
                    this.names_cut = table.truncated;
                    Load::Ready(
                        (0..table.rows.len())
                            .filter_map(|row| table.text(row, &["Name"]))
                            .collect(),
                    )
                }
                Err(error) => Load::Error(error),
            };
        }));
    }

    fn open(&mut self, target: Target, cx: &mut Context<Self>) {
        if !target.roles().contains(&self.role) {
            self.role = Role::Admins;
        }
        if self.verb == Verb::Set && !target.can_set() {
            self.verb = Verb::Add;
        }
        let command = target.show_command();
        self.target = Some(target.clone());
        self.who.clear();
        self.grid = None;
        self.current = Load::Loading;
        self.read_at = chrono::Utc::now();
        let ctx = self.ctx.clone();
        self.current_guard = Some(run_full(&ctx, command, cx, move |this, result, cx| {
            this.current_guard = None;
            this.current = match result {
                Err(error) => Load::Error(error),
                Ok(table) => match parse_current(&target, &table) {
                    None => Load::Idle,
                    Some(current) => {
                        if let Current::List(list) = &current {
                            let rows = list.iter().map(|a| assignment_row(None, a)).collect();
                            this.grid = kit::grid(&text_table(assignment_columns(false), rows), cx);
                        }
                        Load::Ready(current)
                    }
                },
            };
        }));
        cx.notify();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        let Some(names) = self.names.ready() else {
            return;
        };
        let kind = self.kind;
        self.scan = Some(Scan {
            kind,
            left_out: names.len().saturating_sub(SCANNED),
            list_cut: self.names_cut,
            queue: names
                .iter()
                .take(SCANNED)
                .map(|name| kind.target(name.clone()))
                .collect(),
            running: Vec::new(),
            done: BTreeMap::new(),
            grid: None,
        });
        self.pump_scan(cx);
        cx.notify();
    }

    fn pump_scan(&mut self, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        let Some(scan) = &mut self.scan else { return };
        while scan.running.len() < PARALLEL_READS {
            let Some(target) = scan.queue.pop_front() else {
                break;
            };
            let done = target.clone();
            let guard = run_full(&ctx, target.show_command(), cx, move |this, result, cx| {
                let roles = match result.ok().and_then(|t| parse_current(&done, &t)) {
                    Some(Current::List(list)) => Some(list),
                    _ => None,
                };
                if let Some(scan) = &mut this.scan {
                    scan.running.retain(|(running, _)| *running != done);
                    scan.done.insert(done.name().to_string(), roles);
                }
                this.pump_scan(cx);
            });
            scan.running.push((target, guard));
        }
        if scan.running.is_empty() && scan.grid.is_none() {
            let rows = scan
                .done
                .iter()
                .filter_map(|(name, roles)| Some((name, roles.as_ref()?)))
                .flat_map(|(name, roles)| {
                    roles
                        .iter()
                        .filter(|a| a.origin == Origin::Here)
                        .map(move |a| assignment_row(Some(name), a))
                })
                .collect();
            scan.grid = kit::grid(&text_table(assignment_columns(true), rows), cx);
        }
    }

    fn render_target(&self, cx: &mut Context<Self>) -> AnyElement {
        let bar = row()
            .child(picker(
                "access-kind",
                self.kind.label(),
                Kind::ALL
                    .into_iter()
                    .map(|kind| (kind.label(), kind == self.kind, kind))
                    .collect(),
                cx,
                |this: &mut Self, kind, _, cx| this.choose_kind(kind, cx),
            ))
            .children(self.target.as_ref().map(|t| heading(t.name().to_string())))
            .child(div().flex_1())
            .children(self.target.clone().map(|target| {
                button("access-refresh", text("kusto_studio.shared.refresh_button"))
                    .on_click(cx.listener(move |this, _, _, cx| this.open(target.clone(), cx)))
            }));
        let names = match &self.names {
            Load::Idle => return bar.into_any_element(),
            Load::Loading => kit::loading(),
            Load::Error(error) => kit::error_block(error),
            Load::Ready(names) => {
                let filter = input_text(&self.filter, cx).to_lowercase();
                let matching: Vec<&String> = names
                    .iter()
                    .filter(|name| name.to_lowercase().contains(&filter))
                    .collect();
                let hidden = matching.len().saturating_sub(SCANNED);
                let buttons = matching
                    .into_iter()
                    .take(SCANNED)
                    .enumerate()
                    .map(|(index, name)| {
                        let target = self.kind.target(name.clone());
                        button(("access-name", index), name.clone())
                            .disabled(self.target.as_ref() == Some(&target))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.open(target.clone(), cx)),
                            )
                    })
                    .collect::<Vec<_>>();
                column()
                    .child(
                        row()
                            .items_end()
                            .child(labelled(
                                text("kusto_studio.policies.filter_label"),
                                input_box(&self.filter, 260.0),
                            ))
                            .child(
                                button("access-scan", text("kusto_studio.access.check_all_button"))
                                    .disabled(names.is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| this.start_scan(cx))),
                            ),
                    )
                    .child(
                        div()
                            .id("access-names")
                            .max_h(px(Theme::scaled(150.0)))
                            .overflow_y_scroll()
                            .child(row().children(buttons)),
                    )
                    .when(hidden > 0, |d| {
                        d.child(dim(super::policies::more_names_note(hidden)))
                    })
                    .when(self.names_cut, |d| {
                        d.child(line(
                            Tone::Warn,
                            text("kusto_studio.policies.partial_answer_note"),
                        ))
                    })
                    .into_any_element()
            }
        };
        column().child(bar).child(names).into_any_element()
    }

    fn render_scan(&self, scan: &Scan) -> AnyElement {
        let unread: Vec<&str> = scan
            .done
            .iter()
            .filter(|(_, roles)| roles.is_none())
            .map(|(name, _)| name.as_str())
            .collect();
        let waiting = scan.queue.len() + scan.running.len();
        panel()
            .child(heading(localization::format(
                "kusto_studio.access.scan_heading",
                &[("kind", scan.kind.label())],
            )))
            .when(waiting > 0, |d| {
                d.child(dim(localization::format(
                    "kusto_studio.access.scan_waiting_note",
                    &[("count", localization::count(waiting))],
                )))
            })
            .when(!unread.is_empty(), |d| {
                d.child(line(
                    Tone::Bad,
                    localization::format(
                        "kusto_studio.access.scan_unread_note",
                        &[("names", unread.join(", "))],
                    ),
                ))
            })
            .when(scan.left_out > 0 || scan.list_cut, |d| {
                d.child(line(
                    Tone::Warn,
                    localization::format(
                        "kusto_studio.access.scan_left_out_note",
                        &[("count", localization::count(SCANNED))],
                    ),
                ))
            })
            .children(
                scan.grid
                    .clone()
                    .map(|grid| div().h(px(Theme::scaled(260.0))).child(grid)),
            )
            .into_any_element()
    }

    fn render_current(&self, target: &Target, cx: &mut Context<Self>) -> AnyElement {
        match &self.current {
            Load::Loading => kit::loading(),
            Load::Error(error) => kit::error_block(error),
            Load::Idle => {
                line(Tone::Bad, text("kusto_studio.access.list_unclear_error")).into_any_element()
            }
            Load::Ready(Current::List(list)) if list.is_empty() => {
                dim(text("kusto_studio.access.nobody_note")).into_any_element()
            }
            Load::Ready(Current::List(_)) => column()
                .children(
                    self.grid
                        .clone()
                        .map(|grid| div().h(px(Theme::scaled(260.0))).child(grid)),
                )
                .into_any_element(),
            Load::Ready(current @ Current::Override { raw, kind }) => {
                let who = match override_principals(raw) {
                    None => line(Tone::Bad, text("kusto_studio.access.list_unclear_error")),
                    Some(who) if who.is_empty() => {
                        dim(text("kusto_studio.access.no_override_note"))
                    }
                    Some(who) => mono(who.join("\n")),
                };
                let choices = Modification::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(index, to)| {
                        let (current, name) = (current.clone(), target.name().to_string());
                        button(("access-modification", index), modification_name(to))
                            .disabled(to.keyword().eq_ignore_ascii_case(kind))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let title = localization::format(
                                    "kusto_studio.access.modification_script_title",
                                    &[("database", &name)],
                                );
                                let words =
                                    script_words(title.clone(), vec![modification_note(to)]);
                                if let Some(script) =
                                    modification_script(&name, to, &current, &words)
                                {
                                    let note = read_note(this.read_at, false);
                                    this.ctx.open_kql(title, note + &script, cx);
                                }
                            }))
                    });
                column()
                    .child(dim(text("kusto_studio.access.follower_note")))
                    .child(who)
                    .child(dim(text("kusto_studio.access.modification_label")))
                    .child(row().children(choices.collect::<Vec<_>>()))
                    .into_any_element()
            }
        }
    }

    fn render_change(&self, target: &Target, cx: &mut Context<Self>) -> AnyElement {
        let verbs: Vec<Verb> = [Verb::Add, Verb::Drop, Verb::Set]
            .into_iter()
            .filter(|verb| *verb != Verb::Set || target.can_set())
            .collect();
        let mut out = panel()
            .child(heading(text("kusto_studio.access.change_heading")))
            .child(
                row()
                    .child(picker(
                        "access-verb",
                        verb_name(self.verb),
                        verbs
                            .into_iter()
                            .map(|verb| (verb_name(verb), verb == self.verb, verb))
                            .collect(),
                        cx,
                        |this: &mut Self, verb, _, _| this.verb = verb,
                    ))
                    .child(picker(
                        "access-role",
                        role_name(self.role),
                        target
                            .roles()
                            .iter()
                            .map(|role| (role_name(*role), *role == self.role, *role))
                            .collect(),
                        cx,
                        |this: &mut Self, role, _, _| this.role = role,
                    )),
            )
            .child(match self.verb {
                Verb::Set => super::schema::warning(verb_note(self.verb)),
                Verb::Add | Verb::Drop => dim(verb_note(self.verb)).into_any_element(),
            })
            .child(dim(role_note(self.role)));

        let listed = self.who.iter().enumerate().map(|(index, who)| {
            row().child(mono(who.clone())).child(
                button(
                    ("access-who-remove", index),
                    text("kusto_studio.workload_groups.remove_button"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if index < this.who.len() {
                        this.who.remove(index);
                    }
                    cx.notify();
                })),
            )
        });
        out = out.children(listed.collect::<Vec<_>>());

        let id = input_text(&self.id, cx);
        let built = principal(self.principal_type, &id, &input_text(&self.tenant, cx));
        let ready = built.clone().ok();
        out = out
            .child(
                row()
                    .items_end()
                    .child(picker(
                        "access-type",
                        type_name(self.principal_type),
                        PrincipalType::ALL
                            .into_iter()
                            .map(|kind| (type_name(kind), kind == self.principal_type, kind))
                            .collect(),
                        cx,
                        |this: &mut Self, kind, _, _| this.principal_type = kind,
                    ))
                    .child(labelled(
                        text("kusto_studio.access.id_label"),
                        input_box(&self.id, 280.0),
                    ))
                    .child(labelled(
                        text("kusto_studio.access.tenant_label"),
                        input_box(&self.tenant, 220.0),
                    ))
                    .child(
                        button(
                            "access-who-add",
                            text("kusto_studio.workload_groups.add_button"),
                        )
                        .disabled(ready.is_none())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if let Some(who) = ready.clone()
                                    && !this.who.contains(&who)
                                {
                                    this.who.push(who);
                                }
                                this.id
                                    .update(cx, |state, cx| state.set_value("", window, cx));
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(dim(type_note(self.principal_type)));
        if let Err(problem) = built
            && problem != PrincipalProblem::Empty
        {
            out = out.child(line(Tone::Warn, principal_problem(problem)));
        }
        if self.verb == Verb::Set
            && let Load::Ready(Current::List(list)) = &self.current
        {
            let holders: Vec<String> = list
                .iter()
                .filter(|a| a.origin == Origin::Here && a.role == Some(self.role))
                .filter_map(|a| a.fqn.clone())
                .collect();
            out = out.child(
                row().child(
                    button(
                        "access-insert-current",
                        text("kusto_studio.access.insert_current_button"),
                    )
                    .disabled(holders.is_empty())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        for who in &holders {
                            if !this.who.contains(who) {
                                this.who.push(who.clone());
                            }
                        }
                        cx.notify();
                    })),
                ),
            );
        }
        out = out.child(labelled(
            text("kusto_studio.access.note_label"),
            input_box(&self.note, 360.0),
        ));

        let note = input_text(&self.note, cx);
        let planned = change_role(
            self.verb,
            target,
            self.role,
            &self.who,
            &note,
            self.current.ready(),
            self.me.as_ref(),
        );
        match planned {
            Err(Refused::NoPrincipals) => {}
            Err(refused) => out = out.child(line(Tone::Bad, refused_text(&refused))),
            Ok(change) => {
                let notes = change_notes(&change);
                for (tone, note) in &notes {
                    out = out.child(line(*tone, note.clone()));
                }
                let title = localization::format(
                    "kusto_studio.access.script_title",
                    &[
                        ("role", role_name(self.role)),
                        ("target", format!("{} {}", self.kind.label(), target.name())),
                    ],
                );
                let mut intro = vec![verb_note(self.verb)];
                intro.extend(notes.into_iter().map(|(_, note)| note));
                out = out.child(
                    row().child(
                        button(
                            "access-script",
                            text("kusto_studio.policies.open_script_button"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut words = script_words(title.clone(), intro.clone());
                            if change.changes_nothing() {
                                words.old_value = text("kusto_studio.access.nothing_to_undo_note");
                            } else if let Some((verb, undo)) = &change.unsure_undo {
                                words.old_value = unsure_undo_text(*verb, undo);
                            }
                            let note = read_note(this.read_at, false);
                            this.ctx
                                .open_kql(title.clone(), note + &change.script(&words), cx);
                        })),
                    ),
                );
            }
        }
        out.into_any_element()
    }
}

fn script_words(title: String, notes: Vec<String>) -> ScriptWords {
    let mut intro = vec![title];
    intro.extend(notes);
    ScriptWords {
        intro,
        way_back: text("kusto_studio.policies.way_back_comment"),
        old_value: text("kusto_studio.policies.old_value_comment"),
    }
}

/// Why a follower's script ends without a sure undo, and the command that
/// may be one. The old list follows it.
fn unsure_undo_text(verb: Verb, undo: &str) -> String {
    let key = match verb {
        Verb::Add => "kusto_studio.access.unsure_undo_add_comment",
        Verb::Drop | Verb::Set => "kusto_studio.access.unsure_undo_drop_comment",
    };
    localization::format(key, &[("command", undo)])
}

/// What follows from a change, the user's own access first.
fn change_notes(change: &RoleChange) -> Vec<(Tone, String)> {
    let mut out = Vec::new();
    match change.self_impact {
        SelfImpact::None => {}
        SelfImpact::RemovesYou => {
            out.push((Tone::Bad, text("kusto_studio.access.removes_you_warning")));
        }
        SelfImpact::MaybeThroughGroup => {
            out.push((Tone::Bad, text("kusto_studio.access.maybe_group_warning")));
        }
        SelfImpact::CouldNotCheck => {
            out.push((
                Tone::Bad,
                text("kusto_studio.access.self_not_checked_warning"),
            ));
        }
    }
    if change.leaves_nobody {
        out.push((Tone::Bad, text("kusto_studio.access.leaves_nobody_warning")));
    }
    for (key, tone, who) in [
        (
            "kusto_studio.access.removed_note",
            Tone::Warn,
            &change.removed,
        ),
        (
            "kusto_studio.access.already_note",
            Tone::Info,
            &change.already,
        ),
        (
            "kusto_studio.access.not_found_note",
            Tone::Warn,
            &change.not_found,
        ),
    ] {
        if !who.is_empty() {
            out.push((
                tone,
                localization::format(key, &[("names", who.join(", "))]),
            ));
        }
    }
    out
}

fn assignment_columns(with_object: bool) -> Vec<String> {
    let mut out = Vec::new();
    if with_object {
        out.push(text("kusto_studio.access.object_column"));
    }
    out.extend([
        text("kusto_studio.access.role_column"),
        text("kusto_studio.access.given_at_column"),
        text("kusto_studio.access.type_column"),
        text("kusto_studio.access.name_column"),
        text("kusto_studio.access.principal_column"),
        text("kusto_studio.access.notes_column"),
    ]);
    out
}

fn assignment_row(object: Option<&str>, a: &Assignment) -> Vec<String> {
    let origin = text(match a.origin {
        Origin::Here => "kusto_studio.access.given_here",
        Origin::Database => "kusto_studio.policies.level_database",
        Origin::Cluster => "kusto_studio.policies.level_cluster",
    });
    let mut out: Vec<String> = object.map(str::to_string).into_iter().collect();
    out.extend([
        a.role.map_or_else(|| a.role_text.clone(), role_name),
        origin,
        a.kind.clone(),
        a.display_name.clone(),
        a.fqn.clone().unwrap_or_else(|| a.object_id.clone()),
        a.notes.clone(),
    ]);
    out
}

fn verb_name(verb: Verb) -> String {
    text(match verb {
        Verb::Add => "kusto_studio.access.verb_add",
        Verb::Drop => "kusto_studio.access.verb_drop",
        Verb::Set => "kusto_studio.access.verb_set",
    })
}

fn verb_note(verb: Verb) -> String {
    text(match verb {
        Verb::Add => "kusto_studio.access.verb_add_note",
        Verb::Drop => "kusto_studio.access.verb_drop_note",
        Verb::Set => "kusto_studio.access.verb_set_note",
    })
}

fn role_name(role: Role) -> String {
    text(match role {
        Role::Admins => "kusto_studio.access.role_admins",
        Role::Users => "kusto_studio.access.role_users",
        Role::Viewers => "kusto_studio.access.role_viewers",
        Role::UnrestrictedViewers => "kusto_studio.access.role_unrestricted_viewers",
        Role::Ingestors => "kusto_studio.access.role_ingestors",
        Role::Monitors => "kusto_studio.access.role_monitors",
    })
}

fn role_note(role: Role) -> String {
    text(match role {
        Role::Admins => "kusto_studio.access.role_admins_note",
        Role::Users => "kusto_studio.access.role_users_note",
        Role::Viewers => "kusto_studio.access.role_viewers_note",
        Role::UnrestrictedViewers => "kusto_studio.access.role_unrestricted_viewers_note",
        Role::Ingestors => "kusto_studio.access.role_ingestors_note",
        Role::Monitors => "kusto_studio.access.role_monitors_note",
    })
}

fn type_name(kind: PrincipalType) -> String {
    text(match kind {
        PrincipalType::User => "kusto_studio.access.type_user",
        PrincipalType::MicrosoftAccount => "kusto_studio.access.type_microsoft_account",
        PrincipalType::Group => "kusto_studio.access.type_group",
        PrincipalType::App => "kusto_studio.access.type_app",
        PrincipalType::ManagedIdentity => "kusto_studio.access.type_managed_identity",
    })
}

fn type_note(kind: PrincipalType) -> String {
    text(match kind {
        PrincipalType::User => "kusto_studio.access.type_user_note",
        PrincipalType::MicrosoftAccount => "kusto_studio.access.type_microsoft_account_note",
        PrincipalType::Group => "kusto_studio.access.type_group_note",
        PrincipalType::App => "kusto_studio.access.type_app_note",
        PrincipalType::ManagedIdentity => "kusto_studio.access.type_managed_identity_note",
    })
}

fn principal_problem(problem: PrincipalProblem) -> String {
    text(match problem {
        PrincipalProblem::Empty | PrincipalProblem::BadCharacters => {
            "kusto_studio.access.bad_characters_error"
        }
        PrincipalProblem::NeedsAddress => "kusto_studio.access.needs_address_error",
        PrincipalProblem::NeedsId => "kusto_studio.access.needs_id_error",
        PrincipalProblem::NeedsTenant => "kusto_studio.access.needs_tenant_error",
    })
}

fn refused_text(refused: &Refused) -> String {
    match refused {
        Refused::CurrentUnknown => text("kusto_studio.access.current_unknown_error"),
        Refused::NoPrincipals | Refused::NotOffered => {
            text("kusto_studio.policies.not_offered_error")
        }
        Refused::UnnamedHolder(name) => localization::format(
            "kusto_studio.access.unnamed_holder_error",
            &[("name", name)],
        ),
    }
}

fn modification_name(kind: Modification) -> String {
    text(match kind {
        Modification::None => "kusto_studio.access.modification_none",
        Modification::Union => "kusto_studio.access.modification_union",
        Modification::Replace => "kusto_studio.access.modification_replace",
    })
}

fn modification_note(kind: Modification) -> String {
    text(match kind {
        Modification::None => "kusto_studio.access.modification_none_note",
        Modification::Union => "kusto_studio.access.modification_union_note",
        Modification::Replace => "kusto_studio.access.modification_replace_note",
    })
}

impl Render for AccessView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picker = self.render_target(cx);
        let scan = self.scan.as_ref().map(|scan| self.render_scan(scan));
        let detail = self.target.clone().map(|target| {
            column()
                .child(self.render_current(&target, cx))
                .child(self.render_change(&target, cx))
        });
        kit::page(
            "access-page",
            text("kusto_studio.access.page_title"),
            text("kusto_studio.access.page_summary"),
        )
        .child(picker)
        .children(scan)
        .children(detail)
    }
}
