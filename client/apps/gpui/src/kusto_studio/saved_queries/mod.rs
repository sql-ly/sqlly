//! Queries worth keeping: the SQL Library's KQL files, Azure Monitor query
//! packs, tabs saved together as one file, and what Kusto.Explorer has.

pub(super) mod files;

mod explorer;
mod library;
mod pack_list;
mod packs;
mod sets;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Window, div, px};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;

use super::history::{column, dim, row, text_cell};
use super::{StudioContext, kit};
use crate::app::AppView;
use crate::localization;
use crate::segmented::segmented_control;
use crate::theme::Theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Library,
    Packs,
    Sets,
    Explorer,
}

struct SavedQueriesView {
    part: Part,
    library: Entity<library::LibraryPart>,
    packs: Entity<packs::PacksPart>,
    sets: Entity<sets::SetsPart>,
    explorer: Entity<explorer::ExplorerPart>,
}

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    let library = cx.new(|cx| library::LibraryPart::new(ctx.clone(), window, cx));
    let packs = cx.new(|cx| packs::PacksPart::new(ctx.clone(), cx));
    let sets = cx.new(sets::SetsPart::new);
    let explorer = cx.new(|_| explorer::ExplorerPart::new(ctx));
    cx.new(|_| SavedQueriesView {
        part: Part::Library,
        library,
        packs,
        sets,
        explorer,
    })
    .into()
}

impl SavedQueriesView {
    /// Tabs, files and accounts may have changed since a part was last seen.
    fn show(&mut self, part: Part, cx: &mut Context<Self>) {
        self.part = part;
        match part {
            Part::Library => self.library.update(cx, |part, cx| part.load(cx)),
            Part::Packs => self.packs.update(cx, |part, cx| part.refresh(cx)),
            Part::Sets => self.sets.update(cx, |part, cx| part.refresh(cx)),
            Part::Explorer => {}
        }
        cx.notify();
    }
}

impl Render for SavedQueriesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let switch = segmented_control(
            "kusto-saved-part",
            [
                (
                    Part::Library,
                    localization::text("kusto_studio.saved_queries.library_option"),
                ),
                (
                    Part::Packs,
                    localization::text("kusto_studio.saved_queries.packs_option"),
                ),
                (
                    Part::Sets,
                    localization::text("kusto_studio.saved_queries.sets_option"),
                ),
                (
                    Part::Explorer,
                    localization::text("kusto_studio.saved_queries.explorer_option"),
                ),
            ],
            self.part,
            move |part, _, cx| {
                let _ = this.update(cx, |this, cx| this.show(part, cx));
            },
        );
        kit::page(
            "kusto-saved-queries",
            localization::text("kusto_studio.saved_queries.title"),
            localization::text("kusto_studio.saved_queries.summary"),
        )
        .child(row().child(switch))
        .child(match self.part {
            Part::Library => self.library.clone().into_any_element(),
            Part::Packs => self.packs.clone().into_any_element(),
            Part::Sets => self.sets.clone().into_any_element(),
            Part::Explorer => self.explorer.clone().into_any_element(),
        })
    }
}

/// Run `read` on the app window's view, then `done` on this one. Deferred,
/// because the window is in use while a click or a render runs.
fn with_app<V: 'static, R: 'static>(
    cx: &mut Context<V>,
    read: impl FnOnce(&mut AppView, &mut Context<AppView>) -> R + 'static,
    done: impl FnOnce(&mut V, R, &mut Context<V>) + 'static,
) {
    let this = cx.entity().downgrade();
    cx.defer(move |cx| {
        let Some(value) = AppView::update_active_app_view(cx, |app, _, cx| read(app, cx)) else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            done(this, value, cx);
            cx.notify();
        });
    });
}

/// The library panel lists the same folder: have it look again.
pub(super) fn tell_library(cx: &mut App) {
    cx.defer(|cx| {
        AppView::update_active_app_view(cx, |app, _, cx| app.library_changed(cx));
    });
}

/// Open a query on the studio's database. A query kept for another
/// connection or database says so in its first line.
fn open_query(
    ctx: &StudioContext,
    name: &str,
    text: &str,
    connection: Option<&str>,
    database: Option<&str>,
    cx: &mut App,
) {
    let elsewhere = connection.is_some_and(|c| !c.eq_ignore_ascii_case(&ctx.profile.name))
        || database.is_some_and(|d| !d.eq_ignore_ascii_case(&ctx.database()));
    let text = if elsewhere {
        let place = [connection, database]
            .into_iter()
            .flatten()
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ");
        let line = localization::format(
            "kusto_studio.saved_queries.kept_for_comment",
            &[("place", place)],
        );
        format!("// {line}\n{text}")
    } else {
        text.to_string()
    };
    ctx.open_kql(name, text, cx);
}

/// What an action did, or why it did not.
struct Note {
    problem: bool,
    text: String,
}

impl Note {
    fn done(text: String) -> Option<Self> {
        Some(Self {
            problem: false,
            text,
        })
    }

    fn problem(text: String) -> Option<Self> {
        Some(Self {
            problem: true,
            text,
        })
    }
}

fn note_line(note: Option<&Note>) -> Option<AnyElement> {
    note.map(|note| {
        div()
            .text_color(if note.problem {
                Theme::warning()
            } else {
                Theme::text_dim()
            })
            .child(note.text.clone())
            .into_any_element()
    })
}

fn part_body() -> gpui::Div {
    div().flex().flex_col().gap(px(Theme::scaled(10.0)))
}

fn grid_box(grid: Option<&Entity<SqllyDataTable>>) -> Option<AnyElement> {
    grid.cloned().map(|grid| {
        div()
            .h(px(Theme::scaled(340.0)))
            .child(grid)
            .into_any_element()
    })
}

fn selected(grid: Option<&Entity<SqllyDataTable>>, cx: &App) -> Vec<usize> {
    grid.map(|grid| crate::tool_dialog::selected_source_rows(grid, cx))
        .unwrap_or_default()
}

/// A grid of text columns.
fn text_grid(
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let table = RawTable {
        columns: columns
            .into_iter()
            .map(|name| column(name, "string"))
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(text_cell).collect::<Vec<CellValue>>())
            .collect(),
        truncated: false,
    };
    kit::grid(&table, cx)
}
