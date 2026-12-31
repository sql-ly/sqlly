//! Open tabs, saved together as one file or into the library, and the
//! workspace file.

use std::collections::HashSet;

use gpui::prelude::*;
use gpui::{Context, Window};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use sqlly_kusto::saved_queries::SavedQuery;

use super::files::{self, Draft};
use super::{Note, dim, note_line, part_body, row, with_app};
use crate::app::workspace_file::OpenQueryTab;
use crate::localization;

pub struct SetsPart {
    tabs: Vec<OpenQueryTab>,
    chosen: HashSet<String>,
    note: Option<Note>,
}

impl SetsPart {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut part = Self {
            tabs: Vec::new(),
            chosen: HashSet::new(),
            note: None,
        };
        part.refresh(cx);
        part
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        with_app(
            cx,
            |app, cx| app.open_query_tabs(cx),
            |this, tabs, _| {
                this.chosen
                    .retain(|id| tabs.iter().any(|tab| tab.id == *id));
                this.tabs = tabs;
            },
        );
    }

    /// True when at least one tab is ticked; says what to do otherwise.
    fn some_chosen(&mut self, cx: &mut Context<Self>) -> bool {
        self.note = if self.chosen.is_empty() {
            Note::problem(localization::text(
                "kusto_studio.saved_queries.choose_tabs_first",
            ))
        } else {
            None
        };
        cx.notify();
        !self.chosen.is_empty()
    }

    fn save_set(&mut self, cx: &mut Context<Self>) {
        if self.some_chosen(cx) {
            let chosen = self.chosen.clone();
            with_app(
                cx,
                move |app, cx| app.export_workspace_file(Some(chosen), cx),
                |_, (), _| {},
            );
        }
    }

    fn save_to_library(&mut self, cx: &mut Context<Self>) {
        if !self.some_chosen(cx) {
            return;
        }
        let chosen = self.chosen.clone();
        // Read the tabs again: their text may have changed since the list
        // was drawn.
        with_app(
            cx,
            |app, cx| app.open_query_tabs(cx),
            move |this, tabs, cx| this.write_to_library(tabs, &chosen, cx),
        );
    }

    fn write_to_library(
        &mut self,
        tabs: Vec<OpenQueryTab>,
        chosen: &HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let (kql, other): (Vec<_>, Vec<_>) = tabs
            .into_iter()
            .filter(|open| chosen.contains(&open.id))
            .partition(|open| open.connection.as_ref().is_some_and(|c| c.engine.is_kql()));
        let skipped = other.len();
        let save = cx.background_spawn(async move {
            let root = files::library_root();
            let mut saved = 0;
            let mut problem = None;
            for open in kql {
                let draft = Draft {
                    name: open.tab.title,
                    folder: String::new(),
                    query: SavedQuery {
                        connection: open.connection.map(|c| c.name),
                        database: open.tab.database,
                        // A tab opened from a library file keeps its tags.
                        ..SavedQuery::parse(&open.tab.text)
                    },
                };
                match files::save(&root, draft, None) {
                    Ok(_) => saved += 1,
                    Err(error) => problem = Some(error),
                }
            }
            (saved, problem)
        });
        cx.spawn(async move |this, cx| {
            let (saved, problem): (usize, Option<String>) = save.await;
            let _ = this.update(cx, |this, cx| {
                this.note = match problem {
                    Some(error) => Note::problem(localization::format(
                        "kusto_studio.saved_queries.tabs_not_saved",
                        &[("saved", localization::count(saved)), ("error", error)],
                    )),
                    None => Note::done(localization::format(
                        "kusto_studio.saved_queries.tabs_saved",
                        &[
                            ("saved", localization::count(saved)),
                            ("skipped", localization::count(skipped)),
                        ],
                    )),
                };
                super::tell_library(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for SetsPart {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = self.tabs.iter().enumerate().map(|(index, open)| {
            let id = open.id.clone();
            let label = match &open.connection {
                Some(connection) => format!("{} ({})", open.tab.title, connection.name),
                None => open.tab.title.clone(),
            };
            Checkbox::new(("kusto-set-tab", index))
                .checked(self.chosen.contains(&open.id))
                .label(label)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if *checked {
                        this.chosen.insert(id.clone());
                    } else {
                        this.chosen.remove(&id);
                    }
                    cx.notify();
                }))
        });
        let tabs: Vec<_> = tabs.collect();
        let empty = tabs.is_empty();
        part_body()
            .child(dim(localization::text(
                "kusto_studio.saved_queries.sets_help",
            )))
            .children(empty.then(|| {
                dim(localization::text(
                    "kusto_studio.saved_queries.no_open_tabs",
                ))
            }))
            .children(tabs)
            .child(
                row()
                    .child(
                        Button::new("kusto-set-save")
                            .small()
                            .primary()
                            .label(localization::text(
                                "kusto_studio.saved_queries.save_set_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.save_set(cx))),
                    )
                    .child(
                        Button::new("kusto-set-library")
                            .small()
                            .label(localization::text(
                                "kusto_studio.saved_queries.tabs_to_library_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.save_to_library(cx))),
                    )
                    .child(
                        Button::new("kusto-set-refresh")
                            .small()
                            .label(localization::text(
                                "kusto_studio.saved_queries.refresh_tabs_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .children(note_line(self.note.as_ref()))
            .child(dim(localization::text(
                "kusto_studio.saved_queries.workspace_help",
            )))
            .child(
                row()
                    .child(
                        Button::new("kusto-set-open")
                            .small()
                            .label(localization::text(
                                "kusto_studio.saved_queries.open_file_button",
                            ))
                            .on_click(cx.listener(|_, _, _, cx| {
                                with_app(
                                    cx,
                                    |app, cx| app.import_workspace_file(cx),
                                    |_, (), _| {},
                                );
                            })),
                    )
                    .child(
                        Button::new("kusto-workspace-export")
                            .small()
                            .label(localization::text(
                                "kusto_studio.saved_queries.export_workspace_button",
                            ))
                            .on_click(cx.listener(|_, _, _, cx| {
                                with_app(
                                    cx,
                                    |app, cx| app.export_workspace_file(None, cx),
                                    |_, (), _| {},
                                );
                            })),
                    ),
            )
    }
}
