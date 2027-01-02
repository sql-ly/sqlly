//! `AppView` host for the property graph schema dialogs (schema tree graph
//! actions, features 6-9): opens the generate-from-foreign-keys review, the
//! graph designer and the graph schema diagram in the one overlay slot, and
//! routes their events (status, reviewed scripts, designer hand-off).

use super::*;
use crate::graph::designer::{DesignerSeed, GraphDesignerView, ScriptMode};
use crate::graph::fk_generate_dialog::FkGenerateDialog;
use crate::graph::schema_diagram::GraphSchemaDiagramView;
use crate::graph::schema_tree::{GraphAction, GraphDialogEvent, GraphOverlay, script_for};
use crate::schema_tree::ExplorerActionContext;

impl AppView {
    /// A graph action from the schema tree's context menu.
    pub(super) fn handle_graph_action(
        &mut self,
        action: GraphAction,
        context: &ExplorerActionContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = context.profile.as_deref().cloned().or_else(|| {
            self.resolve_explorer_target(
                context.server_id.as_ref(),
                context.database.as_deref(),
                cx,
            )
        });
        let Some(mut profile) = profile else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("graph.schema_tree.connect_first"),
            );
            cx.notify();
            return;
        };
        let database = context
            .database
            .clone()
            .or_else(|| profile.database.clone())
            .unwrap_or_default();
        if !database.is_empty() {
            profile.database = Some(database.clone());
        }
        let tool = crate::tool_dialog::ToolDialogContext::new(
            profile.clone(),
            self.services_for_profile(&profile),
        );
        let graph = match &context.kind {
            NodeKind::PropertyGraph { graph } | NodeKind::PropertyGraphPart { graph, .. } => {
                Some(graph.clone())
            }
            _ => None,
        };
        match (action, graph) {
            (GraphAction::GenerateFromForeignKeys, _) => {
                let view = cx.new(|cx| FkGenerateDialog::new(tool, database, window, cx));
                self.subscribe_graph_dialog(&view, window, cx);
                self.overlays.graph_dialog = Some(GraphOverlay::Generate(view));
            }
            (GraphAction::NewGraph, _) => {
                let seed = DesignerSeed {
                    graph: sqlly_lang::graph::PropertyGraph::new("graph"),
                    target: None,
                    catalog: None,
                    mode: ScriptMode::Migration,
                    database,
                };
                self.open_graph_designer(tool, seed, window, cx);
            }
            (GraphAction::ShowSchemaDiagram, Some(graph)) => {
                let view = cx.new(|cx| GraphSchemaDiagramView::new(tool, &graph, window, cx));
                self.subscribe_graph_dialog(&view, window, cx);
                self.overlays.graph_dialog = Some(GraphOverlay::SchemaDiagram(view));
            }
            (GraphAction::EditInDesigner, Some(graph)) => {
                let seed = DesignerSeed {
                    target: graph.dialect.map(sqlly_intel::graph::GraphTarget::Native),
                    graph: (*graph).clone(),
                    catalog: None,
                    mode: ScriptMode::Replace,
                    database,
                };
                self.open_graph_designer(tool, seed, window, cx);
            }
            (GraphAction::ScriptCreate | GraphAction::ScriptDrop, Some(graph)) => {
                match script_for(&graph, action == GraphAction::ScriptDrop) {
                    Ok(sql) => {
                        self.with_explorer_target_active(Some(profile), cx, move |app, cx| {
                            app.new_tab(cx, Some(sql));
                            cx.notify();
                        })
                    }
                    Err(message) => self.set_status(StatusLevel::Error, message),
                }
            }
            (GraphAction::Statistics | GraphAction::IndexAdvisor, Some(graph)) => {
                let preset = graph
                    .dialect
                    .map(|d| crate::graph::stats_panel::GraphChoice {
                        graph: (*graph).clone(),
                        target: sqlly_intel::graph::GraphTarget::Native(d),
                    });
                if action == GraphAction::Statistics {
                    self.open_graph_stats_for(profile, preset, cx);
                } else {
                    self.open_graph_index_advisor_with(Some(profile), preset, Vec::new(), cx);
                }
            }
            // Graph-node actions without a graph cannot come from the menu.
            _ => {}
        }
        cx.notify();
    }

    fn open_graph_designer(
        &mut self,
        tool: crate::tool_dialog::ToolDialogContext,
        seed: DesignerSeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| GraphDesignerView::new(tool, seed, window, cx));
        self.subscribe_graph_dialog(&view, window, cx);
        // It closes by its button only, so the dialog frame leaves the keyboard
        // where it is: with the editor behind it.
        window.focus(&view.read(cx).focus_handle(cx), cx);
        self.overlays.graph_dialog = Some(GraphOverlay::Designer(view));
    }

    fn subscribe_graph_dialog<V: gpui::EventEmitter<GraphDialogEvent>>(
        &mut self,
        view: &Entity<V>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(
            view,
            window,
            |this, _view, event: &GraphDialogEvent, window, cx| {
                this.handle_graph_dialog_event(event, window, cx)
            },
        )
        .detach();
    }

    fn handle_graph_dialog_event(
        &mut self,
        event: &GraphDialogEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            GraphDialogEvent::Close => {
                let closed = self.overlays.graph_dialog.take();
                if matches!(closed, Some(GraphOverlay::Designer(_))) {
                    self.restore_editor_focus(cx);
                }
            }
            GraphDialogEvent::Status { level, message } => {
                self.set_status(*level, message.clone());
            }
            GraphDialogEvent::ScriptToEditor { sql, profile } => {
                // Bound to the dialog's own connection and database; the
                // workbench may have moved on while the dialog was open.
                let sql = sql.clone();
                self.with_explorer_target_active(
                    Some(profile.as_ref().clone()),
                    cx,
                    move |app, cx| {
                        app.new_tab(cx, Some(sql));
                        cx.notify();
                    },
                );
            }
            GraphDialogEvent::OpenDesigner(seed) => {
                // The review hands over to the designer on the same route.
                let tool = match &self.overlays.graph_dialog {
                    Some(GraphOverlay::Generate(view)) => view.read(cx).context(),
                    _ => None,
                };
                if let Some(tool) = tool {
                    self.open_graph_designer(tool, seed.as_ref().clone(), window, cx);
                }
            }
        }
        cx.notify();
    }
}
