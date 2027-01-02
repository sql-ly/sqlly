//! Rename a table or column in every place that uses it. The person picks
//! what to rename, sees each edit, ticks the ones to make and applies them
//! together. The database part is a script that opens in a query tab.

mod collect;

use std::sync::Arc;

use gpui::{
    AnyElement, AnyView, App, Context, Entity, IntoElement, ParentElement, Render, SharedString,
    Styled, Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::select::{Select, SelectState};
use sqlly_core::{ConnectionProfile, DisplayMessage};
use sqlly_services::refactor::apply::{ApplyError, FileChange, apply_files};
use sqlly_services::refactor::resolve::{Target, Why};
use sqlly_services::refactor::script::{
    ScriptParts, build_script, column_rename_sql, script_warnings, table_rename_sql, warnings,
};
use sqlly_services::refactor::{Collision, Recheck, collision, recheck};
use sqlly_services::tool_read::ReadError;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::app::refactor::{
    Buffer, BufferChange, RenameRequest, change_buffers, edited_since, on_request, open_texts,
    put_back, still_open, take_request,
};
use crate::localization;
use crate::table_actions::{QualifiedTable, ScriptObjectKind, rename_sql_with_name};
use crate::theme::Theme;

use collect::{Group, Preview, Refusal, Search, collect};

const ROW_HEIGHT: f32 = 62.0;
const LIST_HEIGHT: f32 = 460.0;
/// Problems listed by name before the rest are only counted.
const MAX_LISTED: usize = 20;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| RefactorView::new(ctx, window, cx)).into()
}

/// One line of the preview list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Line {
    /// A heading over the proven matches of one group.
    Group(Group),
    /// The heading over everything that was not proven.
    Unproven,
    Row(usize),
}

/// What Undo puts back.
struct Applied {
    buffers: Vec<BufferChange>,
    files: Vec<FileChange>,
}

struct RefactorView {
    ctx: WorkbenchContext,
    profiles: Vec<ConnectionProfile>,
    connection: Entity<SelectState<Vec<String>>>,
    database: Entity<InputState>,
    schema: Entity<InputState>,
    table: Entity<InputState>,
    column: Entity<InputState>,
    new_name: Entity<InputState>,
    keep_output: bool,
    /// The connection the preview was made on.
    profile: Option<ConnectionProfile>,
    preview: Load<Preview>,
    lines: Arc<Vec<Line>>,
    /// Warnings about the ticked rows, in the app's language.
    warnings: Vec<String>,
    /// Where each open text of the preview lives.
    buffers: Vec<Buffer>,
    tabs_elsewhere: usize,
    has_folder: bool,
    /// Stops the search when replaced or when the tab closes.
    _search: Option<CancelOnDrop>,
    /// The definitions are being read again for the script. Its rows must not
    /// change meanwhile.
    checking: Option<CancelOnDrop>,
    /// Files are being written. The work is not cancelled halfway.
    writing: bool,
    /// The preview has been applied, so its rows describe the past.
    spent: bool,
    applied: Option<Applied>,
    message: Option<(String, bool)>,
    _request: Subscription,
}

fn input(
    key: &'static str,
    window: &mut Window,
    cx: &mut Context<RefactorView>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx).placeholder(localization::input_placeholder(window, cx, key))
    })
}

fn has_sql(profile: &ConnectionProfile) -> bool {
    let db = profile.database_type;
    db.speaks_sql() && !db.is_lance()
}

impl RefactorView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles: Vec<_> = ctx.connections().into_iter().filter(has_sql).collect();
        let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
        let active = ctx
            .profile
            .as_ref()
            .and_then(|active| profiles.iter().position(|p| p.id == active.id));
        let connection = cx.new(|cx| {
            SelectState::new(
                names,
                active.map(gpui_component::IndexPath::new),
                window,
                cx,
            )
        });
        let database = input("workbench.refactor.database_placeholder", window, cx);
        if let Some(name) = ctx.profile.as_ref().and_then(|p| p.database.clone()) {
            database.update(cx, |state, cx| state.set_value(name, window, cx));
        }
        let mut this = Self {
            profiles,
            connection,
            database,
            schema: input("workbench.refactor.schema_placeholder", window, cx),
            table: input("workbench.refactor.table_placeholder", window, cx),
            column: input("workbench.refactor.column_placeholder", window, cx),
            new_name: input("workbench.refactor.new_name_placeholder", window, cx),
            keep_output: true,
            profile: None,
            preview: Load::Idle,
            lines: Arc::default(),
            warnings: Vec::new(),
            buffers: Vec::new(),
            tabs_elsewhere: 0,
            has_folder: false,
            _search: None,
            checking: None,
            writing: false,
            spent: false,
            applied: None,
            message: None,
            _request: on_request(window, cx, Self::start_with),
            ctx,
        };
        if let Some(request) = take_request(cx) {
            this.start_with(request, window, cx);
        }
        this
    }

    /// Fill the form from the explorer, the editor or the rename dialog, and
    /// search at once when the new name is known.
    fn start_with(&mut self, request: RenameRequest, window: &mut Window, cx: &mut Context<Self>) {
        self.profiles = self.ctx.connections().into_iter().filter(has_sql).collect();
        let at = match self
            .profiles
            .iter()
            .position(|p| p.id == request.profile.id)
        {
            Some(at) => at,
            // A connection that is not saved.
            None => {
                self.profiles.push(request.profile.clone());
                self.profiles.len() - 1
            }
        };
        let names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        self.connection.update(cx, |state, cx| {
            state.set_items(names, window, cx);
            state.set_selected_index(Some(gpui_component::IndexPath::new(at)), window, cx);
        });
        let find = !request.new_name.is_empty();
        for (field, value) in [
            (
                &self.database,
                request.profile.database.clone().unwrap_or_default(),
            ),
            (&self.schema, request.schema),
            (&self.table, request.table),
            (&self.column, request.column.unwrap_or_default()),
            (&self.new_name, request.new_name),
        ] {
            field.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        if self.writing {
            return;
        }
        self._search = None;
        self.checking = None;
        self.preview = Load::Idle;
        self.message = None;
        if find {
            self.find(cx);
        } else {
            self.new_name
                .update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    fn say(&mut self, message: String, problem: bool, cx: &mut Context<Self>) {
        self.message = Some((message, problem));
        cx.notify();
    }

    fn find(&mut self, cx: &mut Context<Self>) {
        let value = |field: &Entity<InputState>| field.read(cx).value().trim().to_string();
        let (database, schema) = (value(&self.database), value(&self.schema));
        let (table, column) = (value(&self.table), value(&self.column));
        let new_name = value(&self.new_name);
        let picked = self.connection.read(cx).selected_index(cx).map(|ix| ix.row);
        let Some(mut profile) = picked.and_then(|at| self.profiles.get(at)).cloned() else {
            let text = localization::text("workbench.refactor.pick_connection");
            return self.say(text, true, cx);
        };
        if table.is_empty() || new_name.is_empty() {
            let text = localization::text("workbench.refactor.names_needed");
            return self.say(text, true, cx);
        }
        if !database.is_empty() {
            profile.database = Some(database);
        }
        let target = Target {
            db: profile.database_type,
            database: profile.database.clone().unwrap_or_default(),
            schema,
            table,
            column: (!column.is_empty()).then_some(column),
            new_name,
        };
        self.message = None;
        self.spent = false;
        self.preview = Load::Loading;
        self._search = None;
        self.checking = None;
        self.profile = Some(profile.clone());
        cx.notify();
        // The windows can only be read once this click has been handled.
        let this = cx.entity().downgrade();
        cx.defer(move |cx| {
            let open = open_texts(&profile, cx);
            let _ = this.update(cx, |this, cx| {
                this.buffers = open.buffers;
                this.tabs_elsewhere = open.elsewhere;
                this.has_folder = open.folder.is_some();
                let search = Search {
                    open: open.texts,
                    open_paths: open.paths,
                    library: crate::preferences::SqlLibraryPreferences::load().effective_root(),
                    folder: open.folder,
                    keep_output: this.keep_output,
                };
                let services = this.ctx.services(&profile);
                this._search = Some(kit::run_signed(
                    &this.ctx,
                    [profile],
                    cx,
                    move |[profile], cancel| collect(services, profile, target, search, cancel),
                    Self::found,
                ));
            });
        });
    }

    fn found(&mut self, result: Result<Preview, ReadError>, cx: &mut Context<Self>) {
        self.preview = match result {
            Ok(preview) => {
                self.lines = Arc::new(lines(&preview));
                Load::Ready(preview)
            }
            Err(e) => Load::Error(e),
        };
        self.ticks_changed(cx);
    }

    /// Work out again what depends on the ticked rows.
    fn ticks_changed(&mut self, cx: &mut Context<Self>) {
        self.warnings = self
            .preview
            .ready()
            .map(|preview| {
                let target = &preview.scan.target;
                let objects = preview.objects();
                let mut all = warnings(target, preview.scan.snapshot.as_ref());
                all.extend(preview.star_warnings(&objects));
                script_warnings(&ScriptParts {
                    target,
                    rename: "",
                    objects: &objects,
                    refresh: &preview.refresh(&objects),
                    carried: &[],
                    warnings: &all,
                    read_at: "",
                })
                .iter()
                .map(localization::message)
                .collect()
            })
            .unwrap_or_default();
        cx.notify();
    }

    fn tick(&mut self, rows: &[usize], on: bool, cx: &mut Context<Self>) {
        if let Load::Ready(preview) = &mut self.preview {
            for &at in rows {
                if let Some(row) = preview.rows.get_mut(at)
                    && row.after.is_some()
                {
                    row.ticked = on;
                }
            }
        }
        self.ticks_changed(cx);
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        let Load::Ready(preview) = &self.preview else {
            return;
        };
        match preview.changes(&self.buffers) {
            Ok(changes) => self.make(changes.buffers, changes.files, false, cx),
            Err(refusal) => {
                let text = match refusal {
                    Refusal::ModelApart => localization::text("workbench.refactor.model_apart"),
                    Refusal::ModelStuck => localization::text("workbench.refactor.model_stuck"),
                    Refusal::Notebook(why) => why,
                };
                self.say(text, true, cx);
            }
        }
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(applied) = &self.applied else {
            return;
        };
        let buffers = applied
            .buffers
            .iter()
            .cloned()
            .map(BufferChange::reversed)
            .collect();
        // Last change first.
        let files = applied
            .files
            .iter()
            .rev()
            .cloned()
            .map(FileChange::reversed)
            .collect();
        self.make(buffers, files, true, cx);
    }

    /// Change the tabs, then the files. When a file fails, `apply_files` puts
    /// the files back and the tabs are put back here.
    fn make(
        &mut self,
        buffers: Vec<BufferChange>,
        files: Vec<FileChange>,
        undo: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        self.writing = true;
        cx.notify();
        // The windows can only be read once this click has been handled.
        let this = cx.entity().downgrade();
        cx.defer(move |cx| {
            let open = open_texts(&profile, cx).paths;
            let _ = this.update(cx, |this, cx| {
                this.writing = false;
                this.write(buffers, files, undo, &open, cx);
            });
        });
    }

    fn write(
        &mut self,
        buffers: Vec<BufferChange>,
        files: Vec<FileChange>,
        undo: bool,
        open: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        // Undo puts back what is still there, and names the rest.
        let (buffers, closed) = if undo {
            still_open(buffers, cx)
        } else {
            (buffers, Vec::new())
        };
        let edited = edited_since(&buffers, cx);
        if !edited.is_empty() {
            let names = edited.join(", ");
            let text = localization::format("workbench.refactor.tabs_changed", &[("names", names)]);
            return self.say(text, true, cx);
        }
        // A file opened since the search would keep its old text in the tab.
        let names = also_open(&files, open);
        if !names.is_empty() {
            let text = localization::format(
                "workbench.refactor.files_opened",
                &[("names", names.join(", "))],
            );
            return self.say(text, true, cx);
        }
        change_buffers(&buffers, cx);
        self.writing = true;
        self.message = None;
        cx.notify();
        let work = files.clone();
        let task = crate::tokio_handle()
            .spawn_blocking(move || apply_files(&work, &crate::fs_safe::write_document_atomic));
        cx.spawn(async move |this, cx| {
            let failed = match task.await {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(apply_error(&e)),
                Err(e) => Some(e.to_string()),
            };
            // Before the tool is asked: its own tab may be closed by now.
            let failed = failed.map(|why| {
                let left = cx.update(|cx| put_back(buffers.clone(), cx));
                (why, left)
            });
            let _ = this.update(cx, |this, cx| {
                this.writing = false;
                match failed {
                    None => this.made(buffers, files, undo.then_some(closed), cx),
                    Some((why, left)) => this.not_made(why, &left, cx),
                }
            });
        })
        .detach();
    }

    /// `undone` names the closed tabs that an Undo left out.
    fn made(
        &mut self,
        buffers: Vec<BufferChange>,
        files: Vec<FileChange>,
        undone: Option<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        let counts = [
            ("files", files.len().to_string()),
            ("tabs", buffers.len().to_string()),
        ];
        let text = if let Some(closed) = undone {
            self.applied = None;
            self.spent = false;
            let mut text = localization::format("workbench.refactor.undone", &counts);
            if !closed.is_empty() {
                text.push(' ');
                text.push_str(&localization::format(
                    "workbench.refactor.undo_closed",
                    &[("names", closed.join(", "))],
                ));
                return self.say(text, true, cx);
            }
            text
        } else {
            self.applied = Some(Applied { buffers, files });
            self.spent = true;
            localization::format("workbench.refactor.applied", &counts)
        };
        self.say(text, false, cx);
    }

    /// `left` names the tabs that could not be put back.
    fn not_made(&mut self, why: String, left: &[String], cx: &mut Context<Self>) {
        let mut text = why;
        if !left.is_empty() {
            let names = left.join(", ");
            text.push(' ');
            text.push_str(&localization::format(
                "workbench.refactor.tabs_not_put_back",
                &[("names", names)],
            ));
        }
        self.say(text, true, cx);
    }

    /// Read the ticked objects again before writing the script: one built from
    /// older definitions would undo what was changed since.
    fn check_script(&mut self, cx: &mut Context<Self>) {
        let (Load::Ready(preview), Some(profile)) = (&self.preview, &self.profile) else {
            return;
        };
        let target = preview.scan.target.clone();
        let snapshot = preview.scan.snapshot.clone();
        let objects = preview.objects_before();
        let ctx = self.ctx.clone();
        let profile = profile.clone();
        self.message = None;
        self.checking = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let services = ctx.services(&profile);
                recheck(services, profile, target, snapshot, objects, cancel)
            },
            Self::checked,
        ));
        cx.notify();
    }

    fn checked(&mut self, result: Result<Recheck, ReadError>, cx: &mut Context<Self>) {
        self.checking = None;
        let text = match result {
            Ok(Recheck::Same) => return self.open_script(cx),
            Ok(Recheck::Blocked(collision)) => {
                let new_name = self.preview.ready().map(|p| &p.scan.target.new_name);
                collision_text(collision, new_name.map_or("", String::as_str))
            }
            Ok(Recheck::Changed(names)) => {
                let mut listed = names[..names.len().min(MAX_LISTED)].join(", ");
                if names.len() > MAX_LISTED {
                    listed.push_str(&format!(" (+{})", names.len() - MAX_LISTED));
                }
                localization::format("workbench.refactor.script_outdated", &[("names", listed)])
            }
            Err(error) => {
                let why = error.to_string();
                localization::format("workbench.refactor.script_unchecked", &[("error", why)])
            }
        };
        self.say(text, true, cx);
    }

    fn open_script(&mut self, cx: &mut Context<Self>) {
        let (Load::Ready(preview), Some(profile)) = (&self.preview, &self.profile) else {
            return;
        };
        let read_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z");
        match script(preview, &read_at.to_string()) {
            Ok(text) => {
                let title = localization::format(
                    "workbench.refactor.script_title",
                    &[("name", preview.scan.target.old_name())],
                );
                self.ctx.open_query(profile, title, text, cx);
            }
            Err(why) => self.say(why, true, cx),
        }
    }

    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let field = |label: &str, control: AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .w(px(s(200.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(localization::text(label)),
                )
                .child(control)
        };
        let text = |state: &Entity<InputState>| Input::new(state).into_any_element();
        let busy = self.preview.is_loading() || self.writing;
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                kit::card_row()
                    .child(field(
                        "workbench.refactor.connection",
                        Select::new(&self.connection).into_any_element(),
                    ))
                    .child(field("workbench.refactor.database", text(&self.database)))
                    .child(field("workbench.refactor.schema", text(&self.schema)))
                    .child(field("workbench.refactor.table", text(&self.table)))
                    .child(field("workbench.refactor.column", text(&self.column)))
                    .child(field("workbench.refactor.new_name", text(&self.new_name))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(12.0)))
                    .child(
                        Button::new("refactor-find")
                            .label(localization::text("workbench.refactor.find"))
                            .primary()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.find(cx))),
                    )
                    .child(
                        Checkbox::new("refactor-keep-output")
                            .label(localization::text("workbench.refactor.keep_output"))
                            .checked(self.keep_output)
                            .disabled(busy)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.keep_output = *on;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_preview(&self, preview: &Preview, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let scan = &preview.scan;
        let target = &scan.target;
        let mut path = vec![target.schema.as_str(), target.table.as_str()];
        path.extend(target.column.as_deref());
        path.retain(|p| !p.is_empty());
        let blocked = blocked(preview);
        let proven = preview.rows.iter().filter(|r| r.why.is_none()).count();
        let ticked = preview.rows.iter().filter(|r| r.ticked).count();
        let figure = |key: &str, value: usize| {
            kit::card(localization::text(key), value.to_string(), None, None)
        };
        let checking = self.checking.is_some();
        let can_change = blocked.is_none() && !self.writing && !self.spent && !checking;
        let lines = self.lines.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(format!(
                "{} → {}",
                path.join("."),
                target.new_name
            )))
            .children(blocked.clone().map(|text| note(text, Theme::error())))
            .child(
                kit::card_row()
                    .child(figure("workbench.refactor.card_proven", proven))
                    .child(figure(
                        "workbench.refactor.card_check",
                        preview.rows.len() - proven,
                    ))
                    .child(figure("workbench.refactor.card_ticked", ticked))
                    .child(figure("workbench.refactor.card_objects", scan.checked))
                    .child(figure("workbench.refactor.card_files", preview.files_read)),
            )
            .children(self.notes(preview))
            .when(preview.rows.is_empty(), |d| {
                d.child(note(
                    localization::text("workbench.refactor.nothing_found"),
                    Theme::text_dim(),
                ))
            })
            .when(!preview.rows.is_empty(), |d| {
                d.child(
                    div()
                        .h(px(s(LIST_HEIGHT)))
                        .border_1()
                        .border_color(Theme::border())
                        .rounded(px(s(6.0)))
                        .child(
                            gpui::uniform_list(
                                "refactor-rows",
                                lines.len(),
                                cx.processor(
                                    move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                                        range
                                            .filter_map(|at| lines.get(at).copied())
                                            .map(|line| this.render_line(line, cx))
                                            .collect::<Vec<_>>()
                                    },
                                ),
                            )
                            .size_full(),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("refactor-apply")
                            .label(localization::text("workbench.refactor.apply"))
                            .primary()
                            .disabled(!can_change || !preview.has_changes())
                            .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                    )
                    .child(
                        Button::new("refactor-script")
                            .label(localization::text("workbench.refactor.open_script"))
                            .loading(checking)
                            .disabled(blocked.is_some() || self.writing || checking)
                            .on_click(cx.listener(|this, _, _, cx| this.check_script(cx))),
                    ),
            )
            .child(note(
                localization::text("workbench.refactor.apply_hint"),
                Theme::text_dim(),
            ))
            .into_any_element()
    }

    /// What the reader must know before trusting the list.
    fn notes(&self, preview: &Preview) -> Vec<AnyElement> {
        let scan = &preview.scan;
        let mut out: Vec<AnyElement> = self
            .warnings
            .iter()
            .map(|w| note(w.clone(), Theme::warning()))
            .collect();
        let mut warn = |text: String| out.push(note(text, Theme::warning()));
        if preview.model_stuck {
            warn(localization::text("workbench.refactor.model_stuck"));
        }
        if scan.truncated {
            warn(localization::format(
                "workbench.refactor.objects_truncated",
                &[("count", sqlly_services::refactor::MAX_OBJECTS)],
            ));
        }
        if preview.more_files {
            warn(localization::text("workbench.refactor.files_truncated"));
        }
        let unread: Vec<(&String, String)> = scan
            .unread
            .iter()
            .chain(&preview.unread)
            .map(|(name, why)| (name, localization::message(why)))
            .collect();
        if !unread.is_empty() {
            warn(localization::format(
                "workbench.refactor.unread",
                &[("count", unread.len())],
            ));
            for (name, why) in unread.iter().take(MAX_LISTED) {
                let why = if why.trim().is_empty() {
                    localization::text("workbench.refactor.no_definition")
                } else {
                    // A server message can span lines.
                    why.split_whitespace().collect::<Vec<_>>().join(" ")
                };
                out.push(note(format!("{name}: {why}"), Theme::text_dim()));
            }
        }
        let elsewhere = self.tabs_elsewhere + preview.files_elsewhere;
        if elsewhere > 0 {
            out.push(note(
                localization::format("workbench.refactor.elsewhere", &[("count", elsewhere)]),
                Theme::text_dim(),
            ));
        }
        if !self.has_folder {
            out.push(note(
                localization::text("workbench.refactor.no_folder"),
                Theme::text_dim(),
            ));
        }
        out
    }

    fn render_line(&self, line: Line, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(preview) = self.preview.ready() else {
            return div().into_any_element();
        };
        let frame = div()
            .h(px(s(ROW_HEIGHT)))
            .w_full()
            .px(px(s(10.0)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(10.0)))
            .overflow_hidden()
            .border_b_1()
            .border_color(Theme::border());
        let locked = self.writing || self.spent || self.checking.is_some();
        let at = match line {
            Line::Unproven => {
                return frame
                    .bg(Theme::panel_bg())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(localization::text("workbench.refactor.unproven")),
                            )
                            .child(
                                div()
                                    .text_color(Theme::text_dim())
                                    .child(localization::text("workbench.refactor.unproven_hint")),
                            ),
                    )
                    .into_any_element();
            }
            Line::Group(group) => {
                let rows: Vec<usize> = preview
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.why.is_none() && r.group == group && r.after.is_some())
                    .map(|(at, _)| at)
                    .collect();
                let on = !rows.is_empty() && rows.iter().all(|&at| preview.rows[at].ticked);
                let label = localization::text(group_key(group));
                return frame
                    .bg(Theme::panel_bg())
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(
                        Checkbox::new(SharedString::from(format!("refactor-group-{group:?}")))
                            .label(label)
                            .checked(on)
                            .disabled(locked || rows.is_empty())
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                this.tick(&rows, *on, cx);
                            })),
                    )
                    .into_any_element();
            }
            Line::Row(at) => at,
        };
        let Some(row) = preview.rows.get(at) else {
            return frame.into_any_element();
        };
        let code = |text: String, color: gpui::Hsla| {
            div()
                .truncate()
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.88)))
                .text_color(color)
                .child(text)
        };
        frame
            .child(
                div()
                    .w(px(s(24.0)))
                    .flex_shrink_0()
                    .children(row.after.is_some().then(|| {
                        Checkbox::new(("refactor-row", at))
                            .checked(row.ticked)
                            .disabled(locked)
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                this.tick(&[at], *on, cx);
                            }))
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(s(10.0)))
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(div().truncate().child(localization::message(&row.label)))
                            .children(row.why.map(|why| {
                                div()
                                    .flex_shrink_0()
                                    .text_color(Theme::warning())
                                    .child(localization::text(why_key(why)))
                            }))
                            .when(row.after.is_none() && row.why.is_none(), |d| {
                                d.child(localization::text("workbench.refactor.rename_by_hand"))
                            }),
                    )
                    .child(code(row.before.clone(), Theme::text_dim()))
                    .children(row.after.clone().map(|after| code(after, Theme::text()))),
            )
            .into_any_element()
    }
}

impl Render for RefactorView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let body = match &self.preview {
            Load::Idle => note(
                localization::text("workbench.refactor.idle"),
                Theme::text_dim(),
            ),
            Load::Loading => kit::loading(),
            Load::Error(e) => kit::error_block(e),
            Load::Ready(preview) => self.render_preview(preview, cx),
        };
        kit::page(
            "refactor-page",
            localization::text("workbench.refactor.tab_title"),
            localization::text("workbench.refactor.summary"),
        )
        .child(self.render_form(cx))
        .children(self.message.clone().map(|(text, problem)| {
            note(
                text,
                if problem {
                    Theme::error()
                } else {
                    Theme::success()
                },
            )
        }))
        .children(self.applied.is_some().then(|| {
            div().flex().flex_row().gap(px(s(8.0))).child(
                Button::new("refactor-undo")
                    .label(localization::text("workbench.refactor.undo"))
                    .disabled(self.writing || self.preview.is_loading())
                    .on_click(cx.listener(|this, _, _, cx| this.undo(cx))),
            )
        }))
        .child(body)
    }
}

fn note(text: String, color: gpui::Hsla) -> AnyElement {
    div().text_color(color).child(text).into_any_element()
}

fn lines(preview: &Preview) -> Vec<Line> {
    let mut out = Vec::with_capacity(preview.rows.len() + 8);
    let mut heading = None;
    for (at, row) in preview.rows.iter().enumerate() {
        let wanted = if row.why.is_some() {
            Line::Unproven
        } else {
            Line::Group(row.group)
        };
        if heading != Some(wanted) {
            out.push(wanted);
            heading = Some(wanted);
        }
        out.push(Line::Row(at));
    }
    out
}

/// Why nothing may be changed, in the app's language.
fn blocked(preview: &Preview) -> Option<String> {
    let scan = &preview.scan;
    let target = &scan.target;
    if scan.view {
        return Some(localization::text("workbench.refactor.only_tables"));
    }
    collision(target, &scan.catalog).map(|c| collision_text(c, &target.new_name))
}

fn collision_text(collision: Collision, new_name: &str) -> String {
    let named = |key| localization::format(key, &[("name", new_name)]);
    match collision {
        Collision::Empty => localization::text("workbench.refactor.names_needed"),
        Collision::Unchanged => localization::text("workbench.refactor.same_name"),
        Collision::Table => named("workbench.refactor.table_exists"),
        Collision::Column => named("workbench.refactor.column_exists"),
        Collision::Missing => localization::text("workbench.refactor.not_in_database"),
    }
}

fn group_key(group: Group) -> &'static str {
    match group {
        Group::Tabs => "workbench.refactor.group_tabs",
        Group::Library => "workbench.refactor.group_library",
        Group::Folder => "workbench.refactor.group_folder",
        Group::Notebooks => "workbench.refactor.group_notebooks",
        Group::Dbt => "workbench.refactor.group_dbt",
        Group::Database => "workbench.refactor.group_database",
        Group::Names => "workbench.refactor.group_names",
    }
}

fn why_key(why: Why) -> &'static str {
    match why {
        Why::Comment => "workbench.refactor.why_comment",
        Why::Text => "workbench.refactor.why_text",
        Why::UnknownSource => "workbench.refactor.why_unknown_source",
        Why::Ambiguous => "workbench.refactor.why_ambiguous",
        Why::Unresolved => "workbench.refactor.why_unresolved",
        Why::JoinUsing => "workbench.refactor.why_join_using",
        Why::SchemaNotStated => "workbench.refactor.why_schema_not_stated",
        Why::VariableWithSameName => "workbench.refactor.why_variable",
        Why::Definition => "workbench.refactor.why_definition",
        Why::NotParsed => "workbench.refactor.why_not_parsed",
        Why::Star => "workbench.refactor.why_star",
        Why::NewNameTaken => "workbench.refactor.why_new_name_taken",
        Why::BuildsTable => "workbench.refactor.why_builds_table",
        Why::OtherSchema => "workbench.refactor.why_other_schema",
        Why::DatabaseNotStated => "workbench.refactor.why_database_not_stated",
    }
}

/// The files to change that are open in a tab.
fn also_open(files: &[FileChange], open: &[std::path::PathBuf]) -> Vec<String> {
    let real = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let open: Vec<_> = open.iter().map(|p| real(p)).collect();
    files
        .iter()
        .filter(|f| open.contains(&real(&f.from)))
        .map(|f| f.from.display().to_string())
        .collect()
}

fn apply_error(error: &ApplyError) -> String {
    let paths = |paths: &[std::path::PathBuf]| {
        paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match error {
        ApplyError::Changed(changed) => localization::format(
            "workbench.refactor.files_changed",
            &[("names", paths(changed))],
        ),
        ApplyError::Exists(path) => localization::format(
            "workbench.refactor.file_exists",
            &[("name", path.display().to_string())],
        ),
        ApplyError::Failed { path, error, stuck } => {
            let mut text = localization::format(
                "workbench.refactor.write_failed",
                &[
                    ("name", path.display().to_string()),
                    ("error", error.to_string()),
                ],
            );
            if !stuck.is_empty() {
                text.push(' ');
                text.push_str(&localization::format(
                    "workbench.refactor.files_not_put_back",
                    &[("names", paths(stuck))],
                ));
            }
            text
        }
    }
}

/// The migration script, or why there is none.
fn script(preview: &Preview, read_at: &str) -> Result<String, String> {
    let scan = &preview.scan;
    let target = &scan.target;
    let mut all = warnings(target, scan.snapshot.as_ref());
    let rename = if target.column.is_some() {
        let Some(snapshot) = &scan.snapshot else {
            return Err(localization::text("workbench.refactor.no_structure"));
        };
        let script = column_rename_sql(target, snapshot)?;
        all.extend(script.warnings.into_iter().map(DisplayMessage::raw));
        script.sql
    } else {
        let table = QualifiedTable::new(&target.table).with_schema(&target.schema);
        let kind = ScriptObjectKind::Table;
        let sql = rename_sql_with_name(target.db, kind, &table, &target.new_name)?;
        table_rename_sql(target).unwrap_or_else(|| statements(&sql))
    };
    if rename.trim().is_empty() {
        return Err(localization::text("workbench.refactor.no_rename"));
    }
    let objects = preview.objects();
    all.extend(preview.star_warnings(&objects));
    Ok(build_script(&ScriptParts {
        target,
        rename: &rename,
        objects: &objects,
        refresh: &preview.refresh(&objects),
        carried: &preview.ticked_names(),
        warnings: &all,
        read_at,
    }))
}

/// `sql` without its comment lines, which the script writes itself.
fn statements(sql: &str) -> String {
    sql.lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_engine_without_a_rename_leaves_no_statement() {
        assert_eq!(statements("-- Rename\n-- Not supported."), "");
        assert_eq!(statements("-- Rename\nALTER TABLE a;"), "ALTER TABLE a;");
    }

    #[test]
    fn a_file_opened_after_the_search_is_named() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("a.sql");
        std::fs::write(&path, "a").expect("write");
        let file = sqlly_services::refactor::apply::FileText::read(&path)
            .expect("read")
            .expect("text");
        let files = [file.with_text("b")];
        assert_eq!(also_open(&files, &[dir.path().join("b.sql")]).len(), 0);
        assert_eq!(also_open(&files, &[path]).len(), 1);
    }

    #[test]
    fn every_reason_and_group_has_its_wording() {
        let reasons = [
            Why::Comment,
            Why::Text,
            Why::UnknownSource,
            Why::Ambiguous,
            Why::Unresolved,
            Why::JoinUsing,
            Why::SchemaNotStated,
            Why::VariableWithSameName,
            Why::Definition,
            Why::NotParsed,
            Why::Star,
            Why::NewNameTaken,
            Why::BuildsTable,
            Why::OtherSchema,
            Why::DatabaseNotStated,
        ]
        .map(why_key);
        let groups = [
            Group::Tabs,
            Group::Library,
            Group::Folder,
            Group::Notebooks,
            Group::Dbt,
            Group::Database,
            Group::Names,
        ]
        .map(group_key);
        for key in reasons.into_iter().chain(groups) {
            assert_ne!(localization::text(key), key);
        }
    }
}
