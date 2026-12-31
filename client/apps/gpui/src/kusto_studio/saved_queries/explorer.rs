//! Scripts, recovered tabs and connection groups from a Kusto.Explorer
//! folder. Reading changes nothing there.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{Context, Entity, Window};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::saved_queries::SavedQuery;

use super::files::{self, Draft, ExplorerFiles};
use super::{Note, dim, grid_box, note_line, part_body, row, selected, text_grid, with_app};
use crate::kusto_studio::StudioContext;
use crate::localization;

/// Name, folder, text, cluster and database of a script.
type Picked = (String, String, String, Option<String>, Option<String>);

pub struct ExplorerPart {
    ctx: StudioContext,
    own_folder: Option<PathBuf>,
    found: Option<ExplorerFiles>,
    grid: Option<Entity<SqllyDataTable>>,
    reading: bool,
    note: Option<Note>,
}

impl ExplorerPart {
    pub fn new(ctx: StudioContext) -> Self {
        Self {
            ctx,
            own_folder: files::explorer_folder(),
            found: None,
            grid: None,
            reading: false,
            note: None,
        }
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                localization::text("kusto_studio.saved_queries.choose_folder_prompt").into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.read(folder, cx));
        })
        .detach();
    }

    fn read(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.reading = true;
        self.note = None;
        let read = cx.background_spawn(async move { files::read_explorer_folder(&folder) });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                this.reading = false;
                match result {
                    Ok(found) => this.show(found, cx),
                    Err(error) => {
                        this.note = Note::problem(localization::format(
                            "kusto_studio.saved_queries.folder_unreadable",
                            &[("error", error)],
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn show(&mut self, found: ExplorerFiles, cx: &mut Context<Self>) {
        let rows: Vec<_> = found
            .scripts
            .iter()
            .map(|script| {
                let (cluster, database) = script.cluster.clone().unzip();
                vec![
                    Some(script.name.clone()),
                    Some(script.folder.clone()),
                    cluster,
                    database.flatten(),
                ]
            })
            .collect();
        self.grid = if rows.is_empty() {
            None
        } else {
            text_grid(
                vec![
                    localization::text("kusto_studio.saved_queries.script_column"),
                    localization::text("kusto_studio.saved_queries.script_folder_column"),
                    localization::text("kusto_studio.saved_queries.script_cluster_column"),
                    localization::text("kusto_studio.saved_queries.script_database_column"),
                ],
                rows,
                cx,
            )
        };
        self.found = Some(found);
    }

    /// The selected scripts.
    fn picked(&mut self, cx: &gpui::App) -> Vec<Picked> {
        let scripts = self
            .found
            .as_ref()
            .map(|f| f.scripts.as_slice())
            .unwrap_or_default();
        let picked: Vec<_> = selected(self.grid.as_ref(), cx)
            .into_iter()
            .filter_map(|row| scripts.get(row))
            .map(|script| {
                let (cluster, database) = script.cluster.clone().unzip();
                (
                    script.name.clone(),
                    script.folder.clone(),
                    files::without_connect_line(&script.text),
                    cluster,
                    database.flatten(),
                )
            })
            .collect();
        self.note = if picked.is_empty() {
            Note::problem(localization::text(
                "kusto_studio.saved_queries.select_scripts_first",
            ))
        } else {
            None
        };
        picked
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        for (name, _, text, cluster, database) in self.picked(cx) {
            // The commented `#connect` line already names its cluster.
            let database = database.filter(|_| cluster.is_none());
            super::open_query(&self.ctx, &name, &text, None, database.as_deref(), cx);
        }
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let picked = self.picked(cx);
        cx.notify();
        if picked.is_empty() {
            return;
        }
        let save = cx.background_spawn(async move {
            let root = files::library_root();
            let mut saved = 0;
            let mut problem = None;
            for (name, folder, text, _, database) in picked {
                let draft = Draft {
                    name,
                    folder: format!("Kusto.Explorer/{folder}"),
                    query: SavedQuery {
                        database,
                        text,
                        ..SavedQuery::default()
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
                let saved = localization::count(saved);
                this.note = match problem {
                    Some(error) => Note::problem(localization::format(
                        "kusto_studio.saved_queries.scripts_not_saved",
                        &[("saved", saved), ("error", error)],
                    )),
                    None => Note::done(localization::format(
                        "kusto_studio.saved_queries.scripts_saved",
                        &[("saved", saved)],
                    )),
                };
                super::tell_library(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn review_connections(&mut self, cx: &mut Context<Self>) {
        if let Some(found) = &self.found {
            let connections = found.connections.clone();
            with_app(
                cx,
                move |app, cx| app.review_imported_connections(connections, None, cx),
                |_, (), _| {},
            );
        }
    }
}

impl Render for ExplorerPart {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut start = row().child(
            Button::new("kusto-explorer-choose")
                .small()
                .primary()
                .disabled(self.reading)
                .label(localization::text(
                    "kusto_studio.saved_queries.choose_folder_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.choose(cx))),
        );
        if let Some(folder) = self.own_folder.clone() {
            start = start.child(
                Button::new("kusto-explorer-own")
                    .small()
                    .disabled(self.reading)
                    .label(localization::text(
                        "kusto_studio.saved_queries.own_folder_button",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| this.read(folder.clone(), cx))),
            );
        }
        let mut body = part_body()
            .child(dim(localization::text(
                "kusto_studio.saved_queries.explorer_help",
            )))
            .child(start)
            .children(note_line(self.note.as_ref()));
        let Some(found) = &self.found else {
            return body;
        };
        let connections = found.connections.connections.len();
        body = body.child(dim(localization::format(
            "kusto_studio.saved_queries.explorer_found",
            &[
                ("scripts", localization::count(found.scripts.len())),
                ("connections", localization::count(connections)),
                ("unread", localization::count(found.unread)),
            ],
        )));
        if found.cut {
            body = body.child(dim(localization::text(
                "kusto_studio.saved_queries.explorer_cut",
            )));
        }
        let mut actions = row();
        if !found.scripts.is_empty() {
            actions = actions
                .child(
                    Button::new("kusto-explorer-open")
                        .small()
                        .label(localization::text(
                            "kusto_studio.saved_queries.open_scripts_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.open(cx))),
                )
                .child(
                    Button::new("kusto-explorer-save")
                        .small()
                        .label(localization::text(
                            "kusto_studio.saved_queries.save_scripts_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                );
        }
        if connections > 0 {
            actions = actions.child(
                Button::new("kusto-explorer-connections")
                    .small()
                    .label(localization::text(
                        "kusto_studio.saved_queries.review_connections_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.review_connections(cx))),
            );
        }
        body.child(actions).children(grid_box(self.grid.as_ref()))
    }
}
