//! The library's KQL files: find, open, and edit their name, folder, tags
//! and description.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{Context, Entity, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::saved_queries::{SavedQuery, parse_tags};

use super::files::{self, Draft, Entry, Library};
use super::{Note, dim, grid_box, note_line, open_query, part_body, row, selected, text_grid};
use crate::kusto_studio::StudioContext;
use crate::localization;
use crate::theme::Theme;

struct Edit {
    path: PathBuf,
    query: SavedQuery,
}

pub struct LibraryPart {
    ctx: StudioContext,
    filter: Entity<InputState>,
    name: Entity<InputState>,
    folder: Entity<InputState>,
    tags: Entity<InputState>,
    description: Entity<InputState>,
    library: Option<Result<Library, String>>,
    /// Entries the grid shows, in its row order.
    shown: Vec<usize>,
    grid: Option<Entity<SqllyDataTable>>,
    edit: Option<Edit>,
    note: Option<Note>,
}

impl LibraryPart {
    pub fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "kusto_studio.saved_queries.filter_placeholder",
            ))
        });
        cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.list(cx);
            }
        })
        .detach();
        let mut part = Self {
            ctx,
            filter,
            name: cx.new(|cx| InputState::new(window, cx)),
            folder: cx.new(|cx| InputState::new(window, cx)),
            tags: cx.new(|cx| InputState::new(window, cx)),
            description: cx.new(|cx| InputState::new(window, cx)),
            library: None,
            shown: Vec::new(),
            grid: None,
            edit: None,
            note: None,
        };
        part.load(cx);
        part
    }

    pub fn load(&mut self, cx: &mut Context<Self>) {
        let read = cx.background_spawn(async move { files::load(&files::library_root()) });
        cx.spawn(async move |this, cx| {
            let library = read.await;
            let _ = this.update(cx, |this, cx| {
                this.library = Some(library);
                this.list(cx);
            });
        })
        .detach();
    }

    fn entries(&self) -> &[Entry] {
        match &self.library {
            Some(Ok(library)) => &library.entries,
            _ => &[],
        }
    }

    fn list(&mut self, cx: &mut Context<Self>) {
        let needle = self.filter.read(cx).value().to_string();
        let shown: Vec<usize> = self
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, e)| e.query.matches(&e.name, &e.folder, &needle))
            .map(|(index, _)| index)
            .collect();
        let rows = shown
            .iter()
            .filter_map(|index| self.entries().get(*index))
            .map(|e| {
                vec![
                    Some(e.name.clone()),
                    Some(e.folder.clone()),
                    Some(e.query.tags.join(", ")),
                    e.query.description.clone(),
                    e.query.connection.clone(),
                    e.query.database.clone(),
                ]
            })
            .collect();
        self.grid = text_grid(
            vec![
                localization::text("kusto_studio.saved_queries.name_column"),
                localization::text("kusto_studio.saved_queries.folder_column"),
                localization::text("kusto_studio.saved_queries.tags_column"),
                localization::text("kusto_studio.saved_queries.description_column"),
                localization::text("kusto_studio.saved_queries.connection_column"),
                localization::text("kusto_studio.saved_queries.database_column"),
            ],
            rows,
            cx,
        );
        self.shown = shown;
        cx.notify();
    }

    fn picked(&self, cx: &gpui::App) -> Vec<&Entry> {
        selected(self.grid.as_ref(), cx)
            .into_iter()
            .filter_map(|row| self.entries().get(*self.shown.get(row)?))
            .collect()
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        let picked: Vec<(String, SavedQuery)> = self
            .picked(cx)
            .into_iter()
            .map(|e| (e.name.clone(), e.query.clone()))
            .collect();
        self.note = if picked.is_empty() {
            Note::problem(select_first())
        } else {
            None
        };
        for (name, query) in picked {
            open_query(
                &self.ctx,
                &name,
                &query.text,
                query.connection.as_deref(),
                query.database.as_deref(),
                cx,
            );
        }
        cx.notify();
    }

    fn start_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = self.picked(cx).first().map(|e| {
            (
                e.path.clone(),
                e.name.clone(),
                e.folder.clone(),
                e.query.clone(),
            )
        });
        let Some((path, name, folder, query)) = picked else {
            self.note = Note::problem(select_first());
            cx.notify();
            return;
        };
        for (input, value) in [
            (&self.name, name),
            (&self.folder, folder),
            (&self.tags, query.tags.join(", ")),
            (
                &self.description,
                query.description.clone().unwrap_or_default(),
            ),
        ] {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.note = None;
        self.edit = Some(Edit { path, query });
        cx.notify();
    }

    fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = &self.edit else {
            return;
        };
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let draft = Draft {
            name: value(&self.name),
            folder: value(&self.folder),
            query: SavedQuery {
                tags: parse_tags(&value(&self.tags)),
                description: Some(value(&self.description)).filter(|d| !d.is_empty()),
                ..edit.query.clone()
            },
        };
        let path = edit.path.clone();
        let save =
            cx.background_spawn(
                async move { files::save(&files::library_root(), draft, Some(&path)) },
            );
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(path) => {
                        this.edit = None;
                        this.note = Note::done(localization::format(
                            "kusto_studio.saved_queries.details_saved",
                            &[("path", path.display().to_string())],
                        ));
                    }
                    Err(error) => {
                        this.note = Note::problem(localization::format(
                            "kusto_studio.saved_queries.details_not_saved",
                            &[("error", error)],
                        ));
                    }
                }
                this.load(cx);
                super::tell_library(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn editor(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        self.edit.as_ref()?;
        let s = Theme::scaled;
        let field = |label: String, input: &Entity<InputState>, width: f32| {
            div()
                .w(px(s(width)))
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .child(dim(label))
                .child(Input::new(input).small())
        };
        Some(
            row()
                .child(field(
                    localization::text("kusto_studio.saved_queries.name_field"),
                    &self.name,
                    200.0,
                ))
                .child(field(
                    localization::text("kusto_studio.saved_queries.folder_field"),
                    &self.folder,
                    180.0,
                ))
                .child(field(
                    localization::text("kusto_studio.saved_queries.tags_field"),
                    &self.tags,
                    200.0,
                ))
                .child(field(
                    localization::text("kusto_studio.saved_queries.description_field"),
                    &self.description,
                    300.0,
                ))
                .child(
                    Button::new("kusto-library-save-details")
                        .small()
                        .primary()
                        .label(localization::text(
                            "kusto_studio.saved_queries.save_details_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.save_edit(cx))),
                )
                .child(
                    Button::new("kusto-library-cancel-details")
                        .small()
                        .label(localization::text(
                            "kusto_studio.saved_queries.cancel_details_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.edit = None;
                            cx.notify();
                        })),
                ),
        )
    }
}

impl Render for LibraryPart {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = match &self.library {
            None => Some(localization::text(
                "kusto_studio.saved_queries.reading_library",
            )),
            Some(Err(error)) => Some(localization::format(
                "kusto_studio.saved_queries.library_unreadable",
                &[("error", error)],
            )),
            Some(Ok(library)) if library.entries.is_empty() && library.unread == 0 => Some(
                localization::text("kusto_studio.saved_queries.library_empty"),
            ),
            Some(Ok(library)) if library.unread > 0 => Some(localization::format(
                "kusto_studio.saved_queries.library_unread",
                &[("count", localization::count(library.unread))],
            )),
            Some(Ok(_)) => None,
        };
        part_body()
            .child(
                row()
                    .child(
                        div()
                            .w(px(Theme::scaled(260.0)))
                            .child(Input::new(&self.filter).small()),
                    )
                    .child(
                        Button::new("kusto-library-open")
                            .small()
                            .primary()
                            .label(localization::text(
                                "kusto_studio.saved_queries.open_query_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.open(cx))),
                    )
                    .child(
                        Button::new("kusto-library-edit")
                            .small()
                            .label(localization::text(
                                "kusto_studio.saved_queries.edit_details_button",
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.start_edit(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("kusto-library-scratch")
                            .small()
                            .label(localization::text(
                                "kusto_studio.saved_queries.new_scratch_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ctx.open_kql(
                                    localization::text(
                                        "kusto_studio.saved_queries.scratch_tab_title",
                                    ),
                                    "",
                                    cx,
                                );
                            })),
                    ),
            )
            .children(note_line(self.note.as_ref()))
            .children(self.editor(cx))
            .children(state.map(dim))
            .children(grid_box(self.grid.as_ref()))
    }
}

fn select_first() -> String {
    localization::text("kusto_studio.saved_queries.select_library_query")
}
