//! Data dictionary: review and write the files in a repository, see how much
//! tables are used, and find what breaks when one changes.
//!
//! The database is only read here. Descriptions go into it as a script in a
//! query tab.

mod words;

use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Div, Entity, Render, Subscription, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::ConnectionProfile;
use sqlly_datatable::SqllyDataTable;
use sqlly_services::Services;
use sqlly_services::dictionary::DictionaryError;
use sqlly_services::dictionary::catalog::{self, Catalog};
use sqlly_services::dictionary::impact::{self, Evidence, Impact, Outside};
use sqlly_services::dictionary::merge::{Outcome, Side};
use sqlly_services::dictionary::project::{self, ChangeKind, Folder, Options, Plan, TextState};
use sqlly_services::dictionary::sources::data_dir;
use sqlly_services::dictionary::usage::{self, HistoryState, UsageReport};
use tokio_util::sync::CancellationToken;

use self::words::{evidence_text, failure, gap_text, impact_table, usage_notes, usage_tables};
use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop};
use crate::localization::{self, text};
use crate::theme::Theme;

/// Lines of a list or a file preview before "and more".
const LISTED: usize = 200;

type Names = SearchableVec<String>;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| DictionaryView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Files,
    Usage,
    Impact,
}

impl Page {
    const ALL: [Self; 3] = [Self::Files, Self::Usage, Self::Impact];

    fn label(self) -> String {
        text(match self {
            Self::Files => "workbench.dictionary.tab_files",
            Self::Usage => "workbench.dictionary.tab_usage",
            Self::Impact => "workbench.dictionary.tab_impact",
        })
    }
}

enum Step<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(DictionaryError),
}

impl<T> Step<T> {
    fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }
}

impl<T> From<Result<T, DictionaryError>> for Step<T> {
    fn from(result: Result<T, DictionaryError>) -> Self {
        match result {
            Ok(value) => Self::Ready(value),
            Err(error) => Self::Failed(error),
        }
    }
}

struct Review {
    plan: Arc<Plan>,
    catalog: Arc<Catalog>,
}

struct UsageView {
    report: UsageReport,
    tables: Option<Entity<SqllyDataTable>>,
    columns: Option<Entity<SqllyDataTable>>,
}

struct ImpactView {
    impact: Impact,
    grid: Option<Entity<SqllyDataTable>>,
}

struct DictionaryView {
    ctx: WorkbenchContext,
    connections: Vec<(String, ConnectionProfile)>,
    picker: Entity<SelectState<Names>>,
    profile: Option<ConnectionProfile>,
    page: Page,
    folder: Option<PathBuf>,
    /// The switch in the folder's settings, or what the user set it to.
    include_usage: Option<bool>,
    review: Step<Review>,
    preview: Option<String>,
    written: Option<usize>,
    /// Writing or scripting is under way.
    busy: bool,
    action_error: Option<DictionaryError>,
    usage: Step<UsageView>,
    target: Entity<InputState>,
    search_folder: Option<PathBuf>,
    impact: Step<ImpactView>,
    review_work: Option<CancelOnDrop>,
    usage_work: Option<CancelOnDrop>,
    impact_work: Option<CancelOnDrop>,
    action_work: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

/// Names as shown, made different where two connections share one.
fn labelled(profiles: Vec<ConnectionProfile>) -> Vec<(String, ConnectionProfile)> {
    let mut out: Vec<(String, ConnectionProfile)> = Vec::new();
    for profile in profiles {
        let mut label = profile.name.clone();
        let mut next = 2;
        while out.iter().any(|(taken, _)| *taken == label) {
            label = format!("{} ({next})", profile.name);
            next += 1;
        }
        out.push((label, profile));
    }
    out
}

/// Redis keys and documents have no catalog of tables to describe.
fn has_tables(profile: &ConnectionProfile) -> bool {
    let db = profile.database_type;
    !db.is_command_engine() && !db.is_document_store()
}

impl DictionaryView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let connections = labelled(ctx.connections().into_iter().filter(has_tables).collect());
        // The active connection may point at another database than the saved
        // one, so it is used as it is.
        let profile = ctx.profile.clone().filter(has_tables);
        let selected = profile.as_ref().and_then(|active| {
            connections
                .iter()
                .position(|(_, p)| p.id == active.id)
                .map(gpui_component::IndexPath::new)
        });
        let labels: Vec<String> = connections.iter().map(|(label, _)| label.clone()).collect();
        let picker = cx.new(|cx| {
            SelectState::new(SearchableVec::new(labels), selected, window, cx).searchable(true)
        });
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.dictionary.target_placeholder",
            ))
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &picker,
                window,
                |this: &mut Self, _, event: &SelectEvent<Names>, _window, cx| {
                    let SelectEvent::Confirm(Some(label)) = event else {
                        return;
                    };
                    let chosen = this.connections.iter().find(|(l, _)| l == label);
                    if let Some((_, profile)) = chosen {
                        this.choose(profile.clone(), cx);
                    }
                },
            ),
            cx.subscribe_in(
                &target,
                window,
                |this: &mut Self, _, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.search(cx);
                    }
                },
            ),
        ];
        Self {
            ctx,
            connections,
            picker,
            profile,
            page: Page::Files,
            folder: None,
            include_usage: None,
            review: Step::Idle,
            preview: None,
            written: None,
            busy: false,
            action_error: None,
            usage: Step::Idle,
            target,
            search_folder: None,
            impact: Step::Idle,
            review_work: None,
            usage_work: None,
            impact_work: None,
            action_work: None,
            _subscriptions: subscriptions,
        }
    }

    /// Everything shown belongs to one connection, so another one starts over.
    fn choose(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        if self
            .profile
            .as_ref()
            .is_some_and(|p| p.id == profile.id && p.database == profile.database)
        {
            return;
        }
        self.profile = Some(profile);
        self.usage = Step::Idle;
        self.impact = Step::Idle;
        self.usage_work = None;
        self.impact_work = None;
        self.reset_review();
        cx.notify();
    }

    fn reset_review(&mut self) {
        self.review = Step::Idle;
        self.review_work = None;
        self.action_work = None;
        self.busy = false;
        self.preview = None;
        self.written = None;
        self.action_error = None;
    }

    /// Run `work` for the chosen connection. `None` without one.
    fn start<T, F>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(Services, ConnectionProfile, CancellationToken) -> F + 'static,
        done: impl FnOnce(&mut Self, Result<T, DictionaryError>, &mut Context<Self>) + 'static,
    ) -> Option<CancelOnDrop>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, DictionaryError>> + Send + 'static,
    {
        let profile = self.profile.clone()?;
        let services = self.ctx.services(&profile);
        Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let work = work(services, profile, cancel);
                async move { Ok(work.await) }
            },
            move |this, result, cx| {
                done(this, result.unwrap_or_else(|e| Err(e.into())), cx);
            },
        ))
    }

    fn pick_folder(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let answer = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(text("workbench.dictionary.folder_prompt").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |this, cx| then(this, path, cx)).ok();
            }
        })
        .detach();
    }

    fn review(&mut self, prefer: Option<Side>, replace: bool, cx: &mut Context<Self>) {
        cx.notify();
        let Some(folder) = self.folder.clone() else {
            return;
        };
        self.reset_review();
        let include_usage = self.include_usage;
        self.review_work = self.start(
            cx,
            move |services, profile, cancel| async move {
                let folder = Folder::open(&folder)?;
                let settings = folder.settings.clone().with(None, None, include_usage);
                let catalog = catalog::load(&services, &profile, &cancel).await?;
                let page = if settings.include_usage {
                    let data = data_dir();
                    let report =
                        usage::measure(&services, &profile, &catalog, data.as_deref(), &cancel)
                            .await?;
                    Some(usage::render(&report))
                } else {
                    None
                };
                let options = Options { prefer, replace };
                let plan = project::plan(&folder, &settings, &catalog, page, &options)?;
                Ok((
                    settings.include_usage,
                    Review {
                        plan: Arc::new(plan),
                        catalog: Arc::new(catalog),
                    },
                ))
            },
            |this, result, _cx| {
                this.review = result
                    .map(|(include_usage, review)| {
                        this.include_usage = Some(include_usage);
                        review
                    })
                    .into();
            },
        );
        if self.review_work.is_some() {
            self.review = Step::Loading;
        }
    }

    fn write(&mut self, cx: &mut Context<Self>) {
        let Step::Ready(review) = &self.review else {
            return;
        };
        let plan = review.plan.clone();
        self.action_error = None;
        self.action_work = self.start(
            cx,
            move |_, profile, _| async move { plan.write(&profile) },
            |this, result, _cx| {
                this.busy = false;
                match result {
                    Ok(count) => {
                        this.reset_review();
                        this.written = Some(count);
                    }
                    Err(error) => this.action_error = Some(error),
                }
            },
        );
        self.busy = self.action_work.is_some();
        cx.notify();
    }

    fn script(&mut self, cx: &mut Context<Self>) {
        let (Step::Ready(review), Some(profile)) = (&self.review, self.profile.clone()) else {
            return;
        };
        let plan = review.plan.clone();
        let catalog = review.catalog.clone();
        self.action_error = None;
        self.action_work = self.start(
            cx,
            move |services, profile, cancel| async move {
                let needed = plan.needs_ddl(&catalog);
                let ddl = project::read_table_ddl(&services, &profile, &needed, &cancel).await?;
                Ok(plan.comment_script(&catalog, &ddl))
            },
            move |this, result, cx| {
                this.busy = false;
                match result {
                    Ok(script) => {
                        let mut sql = script.sql;
                        for (name, reason) in &script.left_out {
                            let line = localization::format(
                                "workbench.dictionary.script_left_out",
                                &[("name", name), ("reason", reason)],
                            );
                            sql.push_str("-- ");
                            sql.push_str(&line.replace(['\n', '\r'], " "));
                            sql.push('\n');
                        }
                        let title = text("workbench.dictionary.script_title");
                        this.ctx.open_query(&profile, title, sql, cx);
                    }
                    Err(error) => this.action_error = Some(error),
                }
            },
        );
        self.busy = self.action_work.is_some();
        cx.notify();
    }

    fn measure(&mut self, cx: &mut Context<Self>) {
        self.usage_work = self.start(
            cx,
            |services, profile, cancel| async move {
                let catalog = catalog::load(&services, &profile, &cancel).await?;
                let data = data_dir();
                usage::measure(&services, &profile, &catalog, data.as_deref(), &cancel).await
            },
            |this, result, cx| {
                this.usage = result
                    .map(|report| {
                        let (tables, columns) = usage_tables(&report);
                        UsageView {
                            tables: kit::grid(&tables, cx),
                            columns: kit::grid(&columns, cx),
                            report,
                        }
                    })
                    .into();
            },
        );
        if self.usage_work.is_some() {
            self.usage = Step::Loading;
        }
        cx.notify();
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let wanted = self.target.read(cx).value().trim().to_string();
        if wanted.is_empty() {
            return;
        }
        let outside = Outside {
            data_dir: data_dir(),
            folder: self.search_folder.clone(),
        };
        self.impact_work = self.start(
            cx,
            move |services, profile, cancel| async move {
                let catalog = catalog::load(&services, &profile, &cancel).await?;
                let (id, column) = catalog.find(&wanted)?;
                impact::find(
                    &services,
                    &profile,
                    &catalog,
                    &id,
                    column.as_deref(),
                    &outside,
                    &cancel,
                )
                .await
            },
            |this, result, cx| {
                this.impact = result
                    .map(|impact| ImpactView {
                        grid: (!impact.dependents.is_empty())
                            .then(|| kit::grid(&impact_table(&impact), cx))
                            .flatten(),
                        impact,
                    })
                    .into();
            },
        );
        if self.impact_work.is_some() {
            self.impact = Step::Loading;
        }
        cx.notify();
    }

    fn render_files(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let folder = match &self.folder {
            Some(path) => path.display().to_string(),
            None => text("workbench.dictionary.folder_none"),
        };
        let ready = self.folder.is_some() && self.profile.is_some() && !self.busy;
        let mut body = column()
            .child(
                row()
                    .child(
                        Button::new("dictionary-folder")
                            .small()
                            .outline()
                            .label(text("workbench.dictionary.choose_folder_button"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_folder(cx, |this, path, cx| {
                                    this.folder = Some(path);
                                    this.include_usage = None;
                                    this.review(None, false, cx);
                                });
                            })),
                    )
                    .child(div().text_color(Theme::text_dim()).child(folder)),
            )
            .child(
                Checkbox::new("dictionary-include-usage")
                    .checked(self.include_usage.unwrap_or(false))
                    .label(text("workbench.dictionary.include_usage_label"))
                    .disabled(self.busy || self.folder.is_none())
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.include_usage = Some(*on);
                        this.review(None, false, cx);
                    })),
            )
            .child(note(text("workbench.dictionary.include_usage_note")))
            .child(
                row().child(
                    Button::new("dictionary-review")
                        .small()
                        .primary()
                        .label(text("workbench.dictionary.review_button"))
                        .disabled(!ready || self.review.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.review(None, false, cx))),
                ),
            );
        if let Some(count) = self.written {
            body = body.child(
                div()
                    .text_color(Theme::success())
                    .child(localization::format(
                        "workbench.dictionary.written",
                        &[("count", localization::count(count))],
                    )),
            );
        }
        if let Some(error) = &self.action_error {
            body = body.child(failure(error));
        }
        match &self.review {
            Step::Idle => body,
            Step::Loading => body.child(kit::loading()),
            Step::Failed(error) => {
                let other = matches!(error, DictionaryError::OtherDatabase(_));
                body.child(failure(error)).when(other, |body| {
                    body.child(
                        row().child(
                            Button::new("dictionary-replace")
                                .small()
                                .outline()
                                .label(text("workbench.dictionary.replace_button"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.review(None, true, cx)),
                                ),
                        ),
                    )
                })
            }
            Step::Ready(review) => body.child(self.render_plan(&review.plan, cx).gap(px(s(12.0)))),
        }
    }

    fn render_plan(&self, plan: &Plan, cx: &mut Context<Self>) -> Div {
        let number = |n: usize| localization::count(n);
        let of = |outcome: Outcome| -> Vec<&TextState> {
            plan.texts.iter().filter(|t| t.outcome == outcome).collect()
        };
        let conflicts = of(Outcome::Conflict);
        let newer = of(Outcome::FileIsNewer);
        let restored = of(Outcome::Restored);
        let mut body = column().child(
            kit::card_row()
                .child(kit::card(
                    text("workbench.dictionary.card_tables"),
                    number(plan.tables),
                    None,
                    None,
                ))
                .child(kit::card(
                    text("workbench.dictionary.card_described"),
                    number(plan.described),
                    None,
                    None,
                ))
                .child(kit::card(
                    text("workbench.dictionary.card_missing"),
                    number(plan.undescribed),
                    None,
                    (plan.undescribed > 0).then(Theme::warning),
                ))
                .child(kit::card(
                    text("workbench.dictionary.card_files"),
                    number(plan.changes.len()),
                    None,
                    None,
                )),
        );
        body = body.child(
            row()
                .child(
                    Button::new("dictionary-write")
                        .small()
                        .primary()
                        .label(text("workbench.dictionary.write_button"))
                        .loading(self.busy)
                        .disabled(self.busy || plan.changes.is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.write(cx))),
                )
                .when(!newer.is_empty(), |row| {
                    row.child(
                        Button::new("dictionary-script")
                            .small()
                            .outline()
                            .label(text("workbench.dictionary.script_button"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.script(cx))),
                    )
                }),
        );
        if !newer.is_empty() {
            body = body.child(note(localization::format(
                "workbench.dictionary.newer_note",
                &[("count", number(newer.len()))],
            )));
        }
        if !restored.is_empty() {
            body = body.child(note(localization::format(
                "workbench.dictionary.restored_note",
                &[("count", number(restored.len()))],
            )));
        }
        if plan.pages_removed() > 0 {
            body = body.child(note(localization::format(
                "workbench.dictionary.pages_removed_note",
                &[("count", number(plan.pages_removed()))],
            )));
        }
        if !conflicts.is_empty() {
            body = body.child(self.render_conflicts(&conflicts, cx));
        }
        if plan.changes.is_empty() {
            return body.child(note(text("workbench.dictionary.up_to_date")));
        }
        body = body.child(heading(text("workbench.dictionary.files_heading")));
        let mut list = column().gap(px(Theme::scaled(2.0)));
        for (at, change) in plan.changes.iter().take(LISTED).enumerate() {
            let (kind, tint) = match change.kind {
                ChangeKind::Added => ("workbench.dictionary.change_added", Theme::success()),
                ChangeKind::Changed => ("workbench.dictionary.change_changed", Theme::text_dim()),
                ChangeKind::Removed => ("workbench.dictionary.change_removed", Theme::error()),
            };
            let path = change.path.clone();
            list = list.child(
                row()
                    .child(
                        div()
                            .w(px(Theme::scaled(90.0)))
                            .text_color(tint)
                            .child(text(kind)),
                    )
                    .child(
                        Button::new(("dictionary-file", at))
                            .xsmall()
                            .ghost()
                            .label(change.path.clone())
                            .disabled(plan.text(&change.path).is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.preview =
                                    (this.preview.as_ref() != Some(&path)).then(|| path.clone());
                                cx.notify();
                            })),
                    ),
            );
        }
        body = body.child(list).children(more(plan.changes.len()));
        if let Some(path) = &self.preview
            && let Some(content) = plan.text(path)
        {
            // One element a line: the text shaper panics on a newline.
            body = body.child(heading(path.clone())).child(
                div()
                    .p(px(Theme::scaled(8.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .flex()
                    .flex_col()
                    .children(content.lines().take(LISTED).map(|line| {
                        div()
                            .min_h(px(Theme::scaled(16.0)))
                            .child(line.replace('\t', "    "))
                    })),
            );
            body = body.children(more(content.lines().count()));
        }
        body
    }

    fn render_conflicts(&self, conflicts: &[&TextState], cx: &mut Context<Self>) -> Div {
        let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        column()
            .child(heading(text("workbench.dictionary.conflicts_heading")))
            .child(note(text("workbench.dictionary.conflicts_note")))
            .child(
                row()
                    .child(
                        Button::new("dictionary-prefer-file")
                            .small()
                            .outline()
                            .label(text("workbench.dictionary.prefer_file_button"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.review(Some(Side::File), false, cx);
                            })),
                    )
                    .child(
                        Button::new("dictionary-prefer-database")
                            .small()
                            .outline()
                            .label(text("workbench.dictionary.prefer_database_button"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.review(Some(Side::Database), false, cx);
                            })),
                    ),
            )
            .children(conflicts.iter().take(LISTED).map(|state| {
                let name = match &state.column {
                    Some(column) => format!("{}.{column}", state.object.label()),
                    None => state.object.label(),
                };
                column()
                    .gap(px(Theme::scaled(2.0)))
                    .child(name)
                    .child(note(localization::format(
                        "workbench.dictionary.conflict_file",
                        &[("text", one_line(&state.file))],
                    )))
                    .child(note(localization::format(
                        "workbench.dictionary.conflict_database",
                        &[("text", one_line(&state.database))],
                    )))
            }))
            .children(more(conflicts.len()))
    }

    fn render_usage(&self, cx: &mut Context<Self>) -> Div {
        let body = column()
            .child(note(text("workbench.dictionary.usage_note")))
            .child(
                row().child(
                    Button::new("dictionary-measure")
                        .small()
                        .primary()
                        .label(text("workbench.dictionary.measure_button"))
                        .disabled(self.profile.is_none() || self.usage.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.measure(cx))),
                ),
            );
        let view = match &self.usage {
            Step::Idle => return body,
            Step::Loading => return body.child(kit::loading()),
            Step::Failed(error) => return body.child(failure(error)),
            Step::Ready(view) => view,
        };
        let report = &view.report;
        let mut body = body;
        // Without a history every table would look unused.
        if matches!(report.history, HistoryState::Read { .. }) {
            body = body.child(
                kit::card_row()
                    .child(kit::card(
                        text("workbench.dictionary.card_tables"),
                        localization::count(report.tables.len()),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        text("workbench.dictionary.card_unused"),
                        localization::count(usage::unused(report).len()),
                        None,
                        None,
                    )),
            );
        }
        for line in usage_notes(report) {
            body = body.child(note(line));
        }
        body.child(heading(text("workbench.dictionary.tables_heading")))
            .children(view.tables.clone().map(framed))
            .child(heading(text("workbench.dictionary.columns_heading")))
            .children(view.columns.clone().map(framed))
    }

    fn render_impact(&self, cx: &mut Context<Self>) -> Div {
        let folder = match &self.search_folder {
            Some(path) => path.display().to_string(),
            None => text("workbench.dictionary.search_folder_none"),
        };
        let body = column()
            .child(note(text("workbench.dictionary.impact_note")))
            .child(
                row()
                    .child(
                        div()
                            .w(px(Theme::scaled(320.0)))
                            .child(Input::new(&self.target).w_full()),
                    )
                    .child(
                        Button::new("dictionary-find")
                            .small()
                            .primary()
                            .label(text("workbench.dictionary.find_button"))
                            .disabled(self.profile.is_none() || self.impact.is_loading())
                            .on_click(cx.listener(|this, _, _, cx| this.search(cx))),
                    ),
            )
            .child(
                row()
                    .child(
                        Button::new("dictionary-search-folder")
                            .small()
                            .outline()
                            .label(text("workbench.dictionary.choose_folder_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_folder(cx, |this, path, cx| {
                                    this.search_folder = Some(path);
                                    cx.notify();
                                });
                            })),
                    )
                    .child(div().text_color(Theme::text_dim()).child(folder)),
            );
        let view = match &self.impact {
            Step::Idle => return body,
            Step::Loading => return body.child(kit::loading()),
            Step::Failed(error) => return body.child(failure(error)),
            Step::Ready(view) => view,
        };
        let impact = &view.impact;
        let mut cards = kit::card_row();
        for evidence in Evidence::ALL {
            cards = cards.child(kit::card(
                evidence_text(evidence),
                localization::count(impact.count(evidence)),
                None,
                None,
            ));
        }
        let searched = impact.searched;
        body.child(heading(impact.target_label()))
            .child(cards)
            .when(impact.dependents.is_empty(), |body| {
                body.child(text("workbench.dictionary.impact_none"))
            })
            .children(view.grid.clone().map(framed))
            .child(note(localization::format(
                "workbench.dictionary.searched",
                &[
                    ("definitions", localization::count(searched.definitions)),
                    ("saved", localization::count(searched.saved)),
                    ("files", localization::count(searched.files)),
                    ("history", localization::count(searched.history)),
                ],
            )))
            .child(heading(text("workbench.dictionary.not_searched_heading")))
            .children(impact.gaps.iter().map(|gap| note(gap_text(gap))))
    }
}

impl Render for DictionaryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let at = Page::ALL
            .iter()
            .position(|p| *p == self.page)
            .unwrap_or_default();
        let this = cx.entity();
        let tabs = TabBar::new("dictionary-tabs")
            .underline()
            .selected_index(at)
            .on_click(move |index: &usize, _, app| {
                let index = *index;
                this.update(app, |this, cx| {
                    if let Some(page) = Page::ALL.get(index) {
                        this.page = *page;
                        cx.notify();
                    }
                });
            })
            .children(Page::ALL.map(|page| Tab::new().label(page.label())));
        let body = match self.page {
            Page::Files => self.render_files(cx),
            Page::Usage => self.render_usage(cx),
            Page::Impact => self.render_impact(cx),
        };
        kit::page(
            "dictionary-page",
            text("workbench.dictionary.tab_title"),
            text("workbench.dictionary.summary"),
        )
        .child(
            row()
                .child(text("workbench.dictionary.connection_label"))
                .child(
                    div().w(px(Theme::scaled(280.0))).child(
                        Select::new(&self.picker)
                            .placeholder(text("workbench.dictionary.connection_placeholder"))
                            .disabled(self.busy)
                            .w_full(),
                    ),
                )
                .children(
                    self.profile
                        .as_ref()
                        .and_then(|p| p.database.clone())
                        .filter(|d| !d.is_empty())
                        .map(|d| div().text_color(Theme::text_dim()).child(d)),
                ),
        )
        .child(tabs)
        .child(body)
    }
}

fn column() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(8.0)))
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn heading(label: String) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(label)
}

fn note(line: String) -> Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.9)))
        .text_color(Theme::text_dim())
        .child(line)
}

fn framed(grid: Entity<SqllyDataTable>) -> Div {
    div().h(px(Theme::scaled(320.0))).w_full().child(grid)
}

fn more(count: usize) -> Option<Div> {
    (count > LISTED).then(|| {
        note(localization::format(
            "workbench.dictionary.more",
            &[("count", localization::count(count - LISTED))],
        ))
    })
}
