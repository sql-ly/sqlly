//! Dashboards of KQL tiles: the list on this computer, opening one, files
//! in and out, and the full window. What a dashboard is and how a filter
//! reaches a query live in `sqlly_kusto::dashboard`.

mod board;
mod edit;
mod filters;
mod report;
mod schedule;
mod store;
#[cfg(test)]
mod tests;
mod tile;
mod view;

use std::path::Path;

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, FocusHandle, Render, WeakEntity, Window, div, px,
};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_kusto::dashboard::adx::{self, Issue};
use sqlly_kusto::dashboard::{Dashboard, OpenError};

use super::{StudioContext, kit};
use crate::chosen_button::ChosenButton as _;
use crate::localization;
use crate::theme::Theme;
use board::{Board, Opening, Report};
use store::{Entry, Mark, SaveError, Store};
use view::dim;

/// Largest dashboard file opened.
const FILE_LIMIT: u64 = 32 * 1024 * 1024;

pub fn build(ctx: StudioContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|_| Dashboards::new(ctx, Store::standard())).into()
}

/// A dashboard file: SQLLY's own, or the web UI's with what it lost. It gets
/// an id of its own, so opening a file never replaces a saved dashboard.
fn read_file(text: &str) -> Result<(Dashboard, Option<Vec<Issue>>), OpenError> {
    let text = text.trim_start_matches('\u{feff}');
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| OpenError::Json(e.to_string()))?;
    if adx::is_adx(&value) {
        let imported = adx::import(text)?;
        return Ok((imported.dashboard, Some(imported.issues)));
    }
    let dashboard = Dashboard::from_json(text)?;
    let title = dashboard.title.clone();
    Ok((dashboard.duplicate(title), None))
}

fn open_error(error: &OpenError) -> String {
    match error {
        OpenError::Json(reason) => localization::format(
            "kusto_studio.dashboards.file.not_json",
            &[("reason", reason)],
        ),
        OpenError::NotADashboard => {
            localization::text("kusto_studio.dashboards.file.not_a_dashboard")
        }
        OpenError::Newer(_) => localization::text("kusto_studio.dashboards.file.newer"),
    }
}

fn load(path: &Path) -> Result<(Dashboard, Option<Vec<Issue>>), String> {
    let failed = |e: std::io::Error| {
        localization::format(
            "kusto_studio.dashboards.file.read_failed",
            &[("reason", e.to_string())],
        )
    };
    if std::fs::metadata(path).map_err(failed)?.len() > FILE_LIMIT {
        return Err(localization::text("kusto_studio.dashboards.file.too_large"));
    }
    let text = std::fs::read_to_string(path).map_err(failed)?;
    read_file(&text).map_err(|e| open_error(&e))
}

fn title_of(dashboard: &Dashboard) -> String {
    if dashboard.title.trim().is_empty() {
        localization::text("kusto_studio.dashboards.list.untitled")
    } else {
        dashboard.title.trim().to_string()
    }
}

/// The same dashboard under a name and an id of its own.
fn copy_of(dashboard: &Dashboard) -> Dashboard {
    dashboard.duplicate(localization::format(
        "kusto_studio.dashboards.list.copy_title",
        &[("name", title_of(dashboard))],
    ))
}

struct Dashboards {
    ctx: StudioContext,
    store: Store,
    entries: Result<Vec<Entry>, String>,
    open: Option<Entity<Board>>,
    /// The window the open dashboard is shown in instead of this tab.
    full: Option<WeakEntity<FullWindow>>,
    message: Option<String>,
    /// The dashboard whose Delete was pressed once.
    deleting: Option<String>,
}

impl Dashboards {
    fn new(ctx: StudioContext, store: Store) -> Self {
        let entries = store.list();
        Self {
            ctx,
            store,
            entries,
            open: None,
            full: None,
            message: None,
            deleting: None,
        }
    }

    fn open(
        &mut self,
        dashboard: Dashboard,
        mark: Mark,
        report: Option<Report>,
        editing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ctx = self.ctx.clone();
        let opening = Opening {
            store: Some(self.store.clone()),
            mark,
            ..Opening::default()
        };
        let board = cx.new(|cx| {
            let mut board = Board::new(ctx, dashboard, opening, window, cx);
            board.report = report;
            board.editing = editing;
            board
        });
        // The toolbar shows the title and the refresh setting.
        cx.observe(&board, |_, _, cx| cx.notify()).detach();
        self.open = Some(board);
        // A window left open belongs to the dashboard shown before.
        self.full = None;
        self.message = None;
        self.deleting = None;
        cx.notify();
    }

    /// Open a saved dashboard as it is now: another window may have changed or
    /// deleted it since the list was read.
    fn open_saved(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((dashboard, mark)) = self.saved(id, cx) {
            self.open(dashboard, mark, None, false, window, cx);
        }
    }

    fn saved(&mut self, id: &str, cx: &mut Context<Self>) -> Option<(Dashboard, Mark)> {
        let problem = match self.store.get(id) {
            Ok(Some(found)) => return Some(found),
            Ok(None) => localization::text("kusto_studio.dashboards.list.gone"),
            Err(problem) => problem,
        };
        self.message = Some(problem);
        self.entries = self.store.list();
        cx.notify();
        None
    }

    /// Save a dashboard new to this computer, then open it. One from a file is
    /// `imported`: its queries may be somebody else's.
    fn adopt(
        &mut self,
        dashboard: Dashboard,
        imported: bool,
        report: Option<Report>,
        editing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.store.add(&dashboard, imported) {
            Ok(mark) => self.open(dashboard, mark, report, editing, window, cx),
            Err(problem) => {
                self.message = Some(problem);
                cx.notify();
            }
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        // With changes that cannot be saved it stays open and says so.
        if let Some(board) = &self.open
            && !board.update(cx, |board, cx| board.save_now(cx))
        {
            cx.notify();
            return;
        }
        self.leave(cx);
    }

    fn leave(&mut self, cx: &mut Context<Self>) {
        self.open = None;
        self.entries = self.store.list();
        cx.notify();
    }

    /// Changes that are not saved, and the ways out.
    fn unsaved(&self, board: &Entity<Board>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let error = board.read(cx).unsaved.clone()?;
        let s = Theme::scaled;
        let clash = !matches!(error, SaveError::Failed(_));
        let text = match error {
            SaveError::Changed => localization::text("kusto_studio.dashboards.save.changed"),
            SaveError::Gone => localization::text("kusto_studio.dashboards.save.gone"),
            SaveError::Failed(problem) => problem,
        };
        let (keep, discard) = (board.downgrade(), board.downgrade());
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(s(8.0)))
                .px(px(s(12.0)))
                .py(px(s(6.0)))
                .child(problem(text).flex_1().min_w(px(s(240.0))))
                .child(
                    Button::new("kusto-dashboards-keep")
                        .small()
                        .outline()
                        .label(localization::text(if clash {
                            "kusto_studio.dashboards.save.copy_button"
                        } else {
                            "kusto_studio.dashboards.save.retry_button"
                        }))
                        .on_click(move |_, _, cx| {
                            let _ = keep.update(cx, |board, cx| {
                                if clash {
                                    board.save_as_copy(cx);
                                } else {
                                    board.save_now(cx);
                                }
                            });
                        }),
                )
                .child(
                    Button::new("kusto-dashboards-discard")
                        .small()
                        .outline()
                        .label(localization::text(
                            "kusto_studio.dashboards.save.discard_button",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let _ = discard.update(cx, |board, _| board.discard_changes());
                            this.leave(cx);
                        })),
                )
                .into_any_element(),
        )
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = cx
                .background_executor()
                .spawn(async move { load(&path) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match read {
                Ok((dashboard, issues)) => {
                    let report = issues.map(|issues| Report {
                        exported: false,
                        issues,
                    });
                    this.adopt(dashboard, true, report, false, window, cx);
                }
                Err(problem) => {
                    this.message = Some(problem);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Write the open dashboard to a file, in the web UI's format with
    /// `for_adx`.
    fn save_file(&mut self, for_adx: bool, cx: &mut Context<Self>) {
        let Some(board) = self.open.clone() else {
            return;
        };
        let doc = board.read(cx).doc.clone();
        let (text, issues) = if for_adx {
            let database = self.ctx.database();
            let out = adx::export(&doc, &self.ctx.profile.server, &database);
            (out.json, Some(out.issues))
        } else {
            (doc.to_json(), None)
        };
        let name = format!("{}.json", schedule::file_stem(&title_of(&doc)));
        let chosen =
            cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let written = crate::fs_safe::write_document_atomic(&path, text.as_bytes());
            board.update(cx, |board, cx| {
                match written {
                    Ok(()) => {
                        board.report = issues.map(|issues| Report {
                            exported: true,
                            issues,
                        });
                    }
                    Err(e) => {
                        board.notice = Some(localization::format(
                            "kusto_studio.dashboards.file.write_failed",
                            &[("reason", e.to_string())],
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_full_window(&mut self, cx: &mut Context<Self>) {
        let Some(board) = &self.open else {
            return;
        };
        let (doc, opening) = {
            let board = board.read(cx);
            let opening = Opening {
                store: None,
                mark: board.mark.clone(),
                values: board.values.clone(),
                page: Some(board.page.clone()),
                allowed: board.allowed.clone(),
            };
            (board.doc.clone(), opening)
        };
        let ctx = self.ctx.clone();
        let title = title_of(&doc);
        let this = cx.entity().downgrade();
        cx.defer(move |cx| {
            let options = crate::dialog::DetachedOptions::new(title.clone(), 1280.0, 800.0);
            let opened = crate::dialog::open_detached(options, None, cx, move |window, cx| {
                let board = cx.new(|cx| Board::new(ctx, doc, opening, window, cx));
                window.toggle_fullscreen();
                cx.new(|cx| FullWindow {
                    title,
                    board,
                    focus: cx.focus_handle(),
                })
            });
            let _ = this.update(cx, |this, cx| {
                match opened {
                    Some(full) => {
                        // Its handle is dead by then, which `render` checks.
                        cx.observe_release(&full, |_, _, cx| cx.notify()).detach();
                        this.full = Some(full.downgrade());
                    }
                    None => {
                        this.message = Some(localization::text(
                            "kusto_studio.dashboards.full.not_opened",
                        ));
                    }
                }
                cx.notify();
            });
        });
    }

    fn toolbar(&self, board: &Entity<Board>, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let (title, editing, refresh) = {
            let board = board.read(cx);
            (title_of(&board.doc), board.editing, board.doc.refresh)
        };
        let refresh_label = match refresh.interval() {
            Some(secs) => localization::format(
                "kusto_studio.dashboards.refresh.every",
                &[("interval", interval_name(secs))],
            ),
            None => localization::text("kusto_studio.dashboards.refresh.off"),
        };
        let (menu_board, now_board, edit_board) =
            (board.downgrade(), board.downgrade(), board.downgrade());
        let this = cx.entity().downgrade();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(8.0)))
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                Button::new("kusto-dashboards-back")
                    .small()
                    .outline()
                    .label(localization::text(
                        "kusto_studio.dashboards.list.back_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                Button::new("kusto-dashboards-refresh")
                    .small()
                    .outline()
                    .label(localization::text(
                        "kusto_studio.dashboards.refresh.now_button",
                    ))
                    .on_click(move |_, _, cx| {
                        let _ = now_board.update(cx, |board, cx| board.refresh_all(cx));
                    }),
            )
            .child(
                Button::new("kusto-dashboards-every")
                    .small()
                    .outline()
                    .dropdown_caret(true)
                    .label(refresh_label)
                    .dropdown_menu(move |mut menu, _, _| {
                        let choices = [None]
                            .into_iter()
                            .chain(refresh.choices().map(Some))
                            .collect::<Vec<Option<u64>>>();
                        for choice in choices {
                            let board = menu_board.clone();
                            let label = match choice {
                                Some(secs) => interval_name(secs),
                                None => localization::text("kusto_studio.dashboards.refresh.off"),
                            };
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .checked(choice == refresh.interval())
                                    .on_click(move |_, _, app| {
                                        let _ = board.update(app, |board, cx| {
                                            board.edit(cx, |doc| {
                                                doc.refresh.enabled = choice.is_some();
                                                if let Some(secs) = choice {
                                                    doc.refresh.every_secs = secs;
                                                }
                                            });
                                        });
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new("kusto-dashboards-edit")
                    .small()
                    .chosen(editing)
                    .label(localization::text(if editing {
                        "kusto_studio.dashboards.edit.done_button"
                    } else {
                        "kusto_studio.dashboards.edit.edit_button"
                    }))
                    .on_click(move |_, _, cx| {
                        let _ = edit_board.update(cx, |board, cx| {
                            board.editing = !board.editing;
                            board.save_now(cx);
                            board.run_needed(cx);
                        });
                    }),
            )
            .child(
                Button::new("kusto-dashboards-full")
                    .small()
                    .outline()
                    .label(localization::text(
                        "kusto_studio.dashboards.full.open_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.open_full_window(cx))),
            )
            .child(
                Button::new("kusto-dashboards-export")
                    .small()
                    .outline()
                    .dropdown_caret(true)
                    .label(localization::text(
                        "kusto_studio.dashboards.file.save_button",
                    ))
                    .dropdown_menu(move |menu, _, _| {
                        let (own, adx) = (this.clone(), this.clone());
                        menu.item(
                            PopupMenuItem::new(localization::text(
                                "kusto_studio.dashboards.file.sqlly_item",
                            ))
                            .on_click(move |_, _, app| {
                                let _ = own.update(app, |this, cx| this.save_file(false, cx));
                            }),
                        )
                        .item(
                            PopupMenuItem::new(localization::text(
                                "kusto_studio.dashboards.file.adx_item",
                            ))
                            .on_click(move |_, _, app| {
                                let _ = adx.update(app, |this, cx| this.save_file(true, cx));
                            }),
                        )
                    }),
            )
            .into_any_element()
    }

    fn list(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut page = kit::page(
            "kusto-dashboards",
            localization::text("kusto_studio.dashboards.list.title"),
            localization::text("kusto_studio.dashboards.list.summary"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .child(
                    Button::new("kusto-dashboards-new")
                        .small()
                        .primary()
                        .label(localization::text(
                            "kusto_studio.dashboards.list.new_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            let dashboard = Dashboard::new(
                                localization::text("kusto_studio.dashboards.list.new_title"),
                                localization::text("kusto_studio.dashboards.edit.time_filter"),
                            );
                            this.adopt(dashboard, false, None, true, window, cx);
                        })),
                )
                .child(
                    Button::new("kusto-dashboards-open-file")
                        .small()
                        .outline()
                        .label(localization::text(
                            "kusto_studio.dashboards.list.open_file_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))),
                ),
        );
        if let Some(message) = &self.message {
            page = page.child(problem(message.clone()));
        }
        let entries = match &self.entries {
            Ok(entries) => entries,
            Err(reason) => return page.child(problem(reason.clone())).into_any_element(),
        };
        if entries.is_empty() {
            return page
                .child(dim(localization::text(
                    "kusto_studio.dashboards.list.empty",
                )))
                .into_any_element();
        }
        page.children(
            entries
                .iter()
                .enumerate()
                .map(|(i, entry)| self.entry(i, entry, cx)),
        )
        .into_any_element()
    }

    fn entry(&self, index: usize, entry: &Entry, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let line = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .p(px(s(8.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::border());
        let dashboard = match entry {
            Entry::Ready(dashboard, _) => dashboard,
            Entry::Unreadable { title, newer } => {
                return line
                    .child(div().flex_1().child(title.clone()))
                    .child(dim(localization::text(if *newer {
                        "kusto_studio.dashboards.list.entry_newer"
                    } else {
                        "kusto_studio.dashboards.list.entry_damaged"
                    })))
                    .into_any_element();
            }
        };
        let confirming = self.deleting.as_deref() == Some(dashboard.id.as_str());
        let id = dashboard.id.clone();
        let (open, copy) = (id.clone(), id.clone());
        line.child(
            div()
                .flex_1()
                .min_w_0()
                .child(div().truncate().child(title_of(dashboard)))
                .child(dim(localization::format(
                    "kusto_studio.dashboards.list.tile_count",
                    &[("count", localization::count(dashboard.tiles.len()))],
                ))),
        )
        .child(
            Button::new(("kusto-dashboard-open", index))
                .small()
                .outline()
                .label(localization::text(
                    "kusto_studio.dashboards.list.open_button",
                ))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_saved(&open, window, cx);
                })),
        )
        .child(
            Button::new(("kusto-dashboard-copy", index))
                .small()
                .outline()
                .label(localization::text(
                    "kusto_studio.dashboards.list.duplicate_button",
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let Some((dashboard, mark)) = this.saved(&copy, cx) else {
                        return;
                    };
                    let added = this.store.add(&copy_of(&dashboard), mark.imported);
                    this.message = added.err();
                    this.entries = this.store.list();
                    cx.notify();
                })),
        )
        .child(
            Button::new(("kusto-dashboard-delete", index))
                .small()
                .map(|b| if confirming { b.danger() } else { b.outline() })
                .label(localization::text(if confirming {
                    "kusto_studio.dashboards.list.confirm_delete_button"
                } else {
                    "kusto_studio.dashboards.list.delete_button"
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.deleting.as_ref() == Some(&id) {
                        this.message = this.store.remove(&id).err();
                        this.entries = this.store.list();
                        this.deleting = None;
                    } else {
                        this.deleting = Some(id.clone());
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
    }
}

fn problem(text: String) -> gpui::Div {
    div().text_color(Theme::warning()).child(text)
}

fn interval_name(secs: u64) -> String {
    let (key, count) = match secs {
        0..=59 => ("kusto_studio.dashboards.refresh.seconds", secs),
        60..=3_599 => ("kusto_studio.dashboards.refresh.minutes", secs / 60),
        3_600..=86_399 => ("kusto_studio.dashboards.refresh.hours", secs / 3_600),
        _ => ("kusto_studio.dashboards.refresh.days", secs / 86_400),
    };
    localization::format(key, &[("count", localization::count(count))])
}

impl Render for Dashboards {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(board) = self.open.clone() else {
            return self.list(cx);
        };
        let body = if self.full.as_ref().is_some_and(|f| f.upgrade().is_some()) {
            // Not drawn here meanwhile, so it does not refresh twice.
            div()
                .p(px(Theme::scaled(20.0)))
                .child(dim(localization::text(
                    "kusto_studio.dashboards.full.shown_there",
                )))
                .into_any_element()
        } else {
            board.clone().into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.toolbar(&board, cx))
            .children(self.unsaved(&board, cx))
            .children(self.message.clone().map(problem))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

/// A dashboard on a screen of its own: no editing, Escape closes it.
struct FullWindow {
    title: String,
    board: Entity<Board>,
    focus: FocusHandle,
}

impl Render for FullWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        let s = Theme::scaled;
        div()
            .id("kusto-dashboard-full")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            // The app binds Escape to this action everywhere.
            .on_action(|_: &crate::app::CancelTabSwitcher, window, cx| {
                if crate::app::escape_belongs_to_open_popup(cx) {
                    cx.propagate();
                } else {
                    window.remove_window();
                }
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .px(px(s(12.0)))
                    .py(px(s(6.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(
                        div()
                            .flex_1()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.title.clone()),
                    )
                    .child(
                        Button::new("kusto-dashboard-full-close")
                            .small()
                            .outline()
                            .label(localization::text(
                                "kusto_studio.dashboards.full.close_button",
                            ))
                            .on_click(|_, window, _| window.remove_window()),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.board.clone()))
    }
}
