//! pgvector: the column picker, and one pane each for search, map and
//! indexes of the picked column.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{Context, Entity, Render, Window};
use sqlly_services::masking::MASKED;
use sqlly_services::pg_cockpit::vectors::{
    COLUMNS_SQL, INDEXES_SQL, VectorColumn, VectorIndex, read_columns, read_indexes,
};

use super::super::kit::{self, CancelOnDrop, Load};
use super::indexes::IndexesPane;
use super::map::{MapPane, SearchFrom};
use super::search::SearchPane;
use super::ui::{Choice, Hidden};
use super::{Target, ui};
use crate::localization;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Search,
    Map,
    Indexes,
}

/// The panes of one column.
struct Open {
    search: Entity<SearchPane>,
    map: Entity<MapPane>,
    indexes: Entity<IndexesPane>,
}

struct Found {
    columns: Vec<VectorColumn>,
    indexes: Arc<Vec<VectorIndex>>,
    truncated: bool,
}

pub(super) struct VectorsPane {
    target: Target,
    hidden: Hidden,
    /// Set by the first read, joined with the second.
    columns: Option<(Vec<VectorColumn>, bool)>,
    found: Load<Found>,
    grid: ui::Grid,
    picker: Option<Choice>,
    tab: Tab,
    open: Option<Open>,
    _work: Option<CancelOnDrop>,
}

impl VectorsPane {
    pub fn new(target: Target, cx: &mut Context<Self>) -> Self {
        let hidden = Hidden::load(&target.profile);
        let mut this = Self {
            target,
            hidden,
            columns: None,
            found: Load::Idle,
            grid: None,
            picker: None,
            tab: Tab::Search,
            open: None,
            _work: None,
        };
        if this.target.installed("vector").is_some() {
            this.load(cx);
        }
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.found = Load::Loading;
        let read = kit::run_read(
            &self.target.ctx,
            &self.target.profile,
            COLUMNS_SQL,
            cx,
            |this: &mut Self, result, cx| match result {
                Ok(table) => {
                    this.columns = Some((read_columns(&table), table.truncated));
                    this.load_indexes(cx);
                }
                Err(error) => this.found = Load::Error(error),
            },
        );
        self._work = Some(read);
    }

    fn load_indexes(&mut self, cx: &mut Context<Self>) {
        let read = kit::run_read(
            &self.target.ctx,
            &self.target.profile,
            INDEXES_SQL,
            cx,
            |this: &mut Self, result, cx| match result {
                Ok(table) => {
                    let (columns, cut) = this.columns.take().unwrap_or_default();
                    let indexes = Arc::new(read_indexes(&table));
                    this.grid = overview(&columns, &indexes, cx);
                    this.found = Load::Ready(Found {
                        columns,
                        indexes,
                        truncated: cut || table.truncated,
                    });
                }
                Err(error) => this.found = Load::Error(error),
            },
        );
        self._work = Some(read);
    }

    /// Go by the connection and the masking rules as they are now. New masks
    /// close the panes, with what they show.
    fn refresh(&mut self) {
        self.target.refresh();
        if self.hidden.refresh(&self.target.profile) {
            self.open = None;
        }
    }

    /// Panes of the picked column, made on the first paint after the pick.
    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(found) = self.found.ready() else {
            return;
        };
        if self.picker.is_none() {
            let names = found.columns.iter().map(VectorColumn::title).collect();
            let first = (!found.columns.is_empty()).then_some(0);
            self.picker = Some(Choice::new(names, first, window, cx).on_pick(
                window,
                cx,
                |this: &mut Self, _, _| this.open = None,
            ));
        }
        if self.open.is_some() {
            return;
        }
        let picked = self.picker.as_ref().and_then(|picker| picker.index(cx));
        let Some(column) = picked.and_then(|i| found.columns.get(i)).cloned() else {
            return;
        };
        let (target, hidden) = (&self.target, &self.hidden);
        let search = cx.new(|cx| {
            SearchPane::new(
                target.clone(),
                column.clone(),
                found.indexes.clone(),
                hidden.clone(),
                window,
                cx,
            )
        });
        let map =
            cx.new(|cx| MapPane::new(target.clone(), column.clone(), hidden.clone(), window, cx));
        let indexes =
            cx.new(|cx| IndexesPane::new(target.clone(), column, &found.indexes, window, cx));
        cx.subscribe_in(
            &map,
            window,
            |this: &mut Self, _, event: &SearchFrom, window, cx| {
                this.tab = Tab::Search;
                if let Some(open) = &this.open {
                    open.search.update(cx, |search, cx| {
                        search.set_key(&event.0, window, cx);
                        search.start(cx);
                    });
                }
                cx.notify();
            },
        )
        .detach();
        self.open = Some(Open {
            search,
            map,
            indexes,
        });
    }
}

fn overview(
    columns: &[VectorColumn],
    indexes: &[VectorIndex],
    cx: &mut Context<VectorsPane>,
) -> ui::Grid {
    let rows = columns
        .iter()
        .map(|c| {
            let count = indexes
                .iter()
                .filter(|i| i.target.schema == c.target.schema && i.target.table == c.target.table)
                .count();
            vec![
                ui::string(format!("{}.{}", c.target.schema, c.target.table)),
                ui::string(c.column.clone()),
                ui::string(c.target.kind.name()),
                ui::whole(c.dimensions.map(u64::from)),
                ui::whole(c.size.rows),
                ui::optional(c.size.bytes.map(crate::number_format::short_bytes)),
                ui::whole(u64::try_from(count).ok()),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            localization::text("workbench.pg_cockpit.shared.table"),
            localization::text("workbench.pg_cockpit.vectors.column"),
            localization::text("workbench.pg_cockpit.vectors.type"),
            localization::text("workbench.pg_cockpit.vectors.dimensions"),
            localization::text("workbench.pg_cockpit.vectors.estimated_rows"),
            localization::text("workbench.pg_cockpit.vectors.table_size"),
            localization::text("workbench.pg_cockpit.vectors.table_indexes"),
        ],
        rows,
    );
    ui::grid(&table, cx)
}

impl Render for VectorsPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = ui::column();
        if self.target.installed("vector").is_none() {
            let available = self.target.extensions.iter().any(|e| e.name == "vector");
            return body.child(ui::note(localization::text(if available {
                "workbench.pg_cockpit.vectors.not_installed"
            } else {
                "workbench.pg_cockpit.vectors.not_available"
            })));
        }
        self.refresh();
        self.prepare(window, cx);
        let found = match &self.found {
            Load::Ready(found) => found,
            Load::Error(error) => return body.child(kit::error_block(error)),
            _ => return body.child(kit::loading()),
        };
        if found.columns.is_empty() {
            return body.child(ui::note(localization::text(
                "workbench.pg_cockpit.vectors.no_columns",
            )));
        }
        let this = cx.entity().downgrade();
        let tabs = crate::segmented::segmented_control(
            "pg-cockpit-vector-tabs",
            [
                (
                    Tab::Search,
                    localization::text("workbench.pg_cockpit.vectors.tab_search"),
                ),
                (
                    Tab::Map,
                    localization::text("workbench.pg_cockpit.vectors.tab_map"),
                ),
                (
                    Tab::Indexes,
                    localization::text("workbench.pg_cockpit.vectors.tab_indexes"),
                ),
            ],
            self.tab,
            move |tab, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    this.tab = tab;
                    cx.notify();
                });
            },
        );
        let body = body
            .when(found.truncated, |body| {
                body.child(ui::warning(ui::truncated_warning()))
            })
            .children(ui::grid_view(&self.grid, 170.0))
            .child(
                ui::row()
                    .children(self.picker.as_ref().map(|picker| {
                        ui::labeled(
                            localization::text("workbench.pg_cockpit.vectors.column"),
                            picker.view(),
                        )
                    }))
                    .child(tabs),
            );
        let picked = self.picker.as_ref().and_then(|picker| picker.index(cx));
        let (Some(open), Some(column)) = (&self.open, picked.and_then(|i| found.columns.get(i)))
        else {
            return body;
        };
        let masked = self.hidden.hides(&column.target, &column.column);
        match self.tab {
            Tab::Indexes => body.child(open.indexes.clone()),
            // Neighbours and positions tell about the hidden values.
            _ if masked => body.child(ui::warning(localization::format(
                "workbench.pg_cockpit.vectors.masked",
                &[("mask", MASKED)],
            ))),
            Tab::Search => body.child(open.search.clone()),
            Tab::Map => body.child(open.map.clone()),
        }
    }
}
