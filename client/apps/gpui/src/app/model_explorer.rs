//! Opens the Model Explorer tab from the explorer menu or the command
//! palette: one tab per model.

use super::*;
use crate::semantic_model::explorer::{ModelExplorerEvent, ModelExplorerView};

fn tab_title(model: Option<&str>) -> String {
    match model.filter(|model| !model.is_empty()) {
        Some(model) => {
            crate::localization::format("semantic_model.explorer.tab_title", &[("model", model)])
        }
        None => crate::localization::text("semantic_model.explorer.title"),
    }
}

impl AppView {
    /// Open the explorer for the model of `context`, or of the active
    /// connection when there is none.
    pub(super) fn open_model_explorer(
        &mut self,
        context: Option<&crate::schema_tree::ExplorerActionContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut profile = match context {
            Some(context) => context.profile.as_deref().cloned(),
            None => self.active_profile.clone(),
        };
        if let (Some(profile), Some(database)) = (
            profile.as_mut(),
            context.and_then(|context| context.database.clone()),
        ) {
            profile.database = Some(database);
        }
        let Some(profile) = profile.filter(|p| p.database_type.is_dax()) else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("semantic_model.explorer.needs_connection"),
            );
            cx.notify();
            return;
        };
        let open = self.tabs.iter().position(|tab| {
            tab.model_explorer
                .as_ref()
                .is_some_and(|view| view.read(cx).shows(&profile))
        });
        if let Some(open) = open {
            self.active_tab = open;
        } else {
            let services = self.services_for_profile(&profile);
            let title = tab_title(profile.database.as_deref());
            let tool = crate::tool_dialog::ToolDialogContext::new(profile, services);
            let view = cx.new(|cx| ModelExplorerView::new(tool, window, cx));
            cx.subscribe(&view, Self::handle_model_explorer_event)
                .detach();
            let editor = cx.new(SqlEditor::new);
            let results = cx.new(ResultsView::new);
            self.tab_counter += 1;
            let mut tab =
                QueryTab::new(format!("tab-{}", self.tab_counter), title, editor, results);
            tab.auto_named = false;
            tab.model_explorer = Some(view);
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
        }
        self.record_tab_activation(self.active_tab);
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    /// Open explorers of an edited connection drop what they show and read
    /// again as the identity it names now.
    pub(super) fn refresh_model_explorers(
        &mut self,
        saved: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let open: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|tab| tab.model_explorer.clone())
            .filter(|view| view.read(cx).profile().id == saved.id)
            .collect();
        for view in open {
            let before = view.read(cx).profile().database.clone();
            view.update(cx, |view, cx| view.drop_view(saved, cx));
            let now = view.read(cx).profile().database.clone();
            if now != before {
                // The tab is named after the model it shows.
                let (old, new) = (tab_title(before.as_deref()), tab_title(now.as_deref()));
                for tab in self
                    .tabs
                    .iter_mut()
                    .filter(|tab| tab.name == old && tab.model_explorer.as_ref() == Some(&view))
                {
                    tab.name = new.clone();
                }
            }
            if !saved.database_type.is_dax() {
                continue;
            }
            let edit = view.read(cx).edit();
            self.with_entra_sql_token(saved.clone(), cx, move |app, profile, cx| {
                // Edited again since: that edit brings its own sign-in.
                if view.read(cx).edit() != edit {
                    return;
                }
                let services = app.services_for_profile(&profile);
                let context = crate::tool_dialog::ToolDialogContext::new(profile, services);
                view.update(cx, |view, cx| view.adopt(context, cx));
            });
        }
    }

    fn handle_model_explorer_event(
        &mut self,
        view: Entity<ModelExplorerView>,
        event: &ModelExplorerEvent,
        cx: &mut Context<Self>,
    ) {
        let ModelExplorerEvent::OpenQuery(query) = event;
        let profile = view.read(cx).profile().clone();
        self.new_tab(cx, Some(query.clone()));
        // The query belongs to this model whatever is active by now; it
        // waits for Run.
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                profile_id: profile.id.0,
                database: profile.database.clone().filter(|d| !d.is_empty()),
            });
            tab.restored_connection_inert = true;
            let database_type = profile.database_type;
            tab.editor
                .clone()
                .update(cx, |e, cx| e.set_database_type(database_type, cx));
        }
        cx.notify();
    }
}
