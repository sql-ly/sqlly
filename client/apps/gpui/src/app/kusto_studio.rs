//! Wiring for the Kusto Studio tab: open it from the palette, the Tools menu
//! or the explorer, one tab per connection and database.

use super::*;
use crate::kusto_studio::{KustoStudioEvent, KustoStudioView, Section};

impl AppView {
    pub(super) fn handle_kusto_studio(
        &mut self,
        _: &KustoStudio,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_kusto_studio(None, Section::Health, cx);
    }

    /// Palette commands `kusto.studio.<section>`.
    pub(super) fn open_kusto_studio_section(&mut self, id: &str, cx: &mut Context<Self>) {
        let section = Section::ALL
            .into_iter()
            .find(|s| s.id() == id)
            .unwrap_or(Section::Health);
        self.open_kusto_studio(None, section, cx);
    }

    /// Open the studio on `profile` (the active connection when `None`), or
    /// switch to its tab when one is open.
    pub(super) fn open_kusto_studio(
        &mut self,
        profile: Option<ConnectionProfile>,
        section: Section,
        cx: &mut Context<Self>,
    ) {
        let profile = profile.or_else(|| self.active_profile.clone());
        let Some(profile) = profile.filter(|p| KustoStudioView::available_for(Some(p))) else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("kusto_studio.shell.needs_kusto_connection"),
            );
            cx.notify();
            return;
        };
        let existing = self.tabs.iter().position(|t| {
            t.kusto_studio
                .as_ref()
                .is_some_and(|v| v.read(cx).targets(&profile))
        });
        if let Some(existing) = existing {
            self.active_tab = existing;
            if let Some(view) = self.tabs[existing].kusto_studio.clone() {
                view.update(cx, |view, cx| view.show(section, cx));
            }
        } else {
            let executor = self.services_for_profile(&profile).queries.clone();
            let title = crate::localization::format(
                "kusto_studio.shell.tab_title",
                &[("connection_name", profile.name.as_str())],
            );
            let view = cx.new(|cx| KustoStudioView::new(executor, profile, section, cx));
            cx.subscribe(&view, Self::handle_kusto_studio_event)
                .detach();
            let editor = cx.new(SqlEditor::new);
            let results = cx.new(ResultsView::new);
            self.tab_counter += 1;
            let mut tab =
                QueryTab::new(format!("tab-{}", self.tab_counter), title, editor, results);
            tab.auto_named = false;
            tab.kusto_studio = Some(view);
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
        }
        self.record_tab_activation(self.active_tab);
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    /// Explorer menu on a Kusto object or database.
    pub(super) fn open_kusto_studio_for_context(
        &mut self,
        context: &crate::schema_tree::ExplorerActionContext,
        page: crate::schema_tree::kusto::KustoStudioPage,
        cx: &mut Context<Self>,
    ) {
        use crate::schema_tree::kusto::{
            KustoStudioPage, PendingStudioTarget, StudioTarget, object_of,
        };
        let mut profile = context.profile.as_deref().cloned();
        if let (Some(profile), Some(database)) = (&mut profile, &context.database) {
            profile.database = Some(database.clone());
        }
        // Set first: a section that is not open yet reads it while it is built.
        let target = profile.as_ref().and_then(|profile| {
            let (kind, name) = object_of(&context.kind)?;
            Some(StudioTarget {
                profile: profile.id.0,
                database: profile.database.clone().unwrap_or_default(),
                page,
                kind,
                name: name.to_string(),
            })
        });
        cx.set_global(PendingStudioTarget(target));
        let section = match page {
            KustoStudioPage::Object => Section::Schema,
            KustoStudioPage::Profile => Section::TableProfile,
        };
        self.open_kusto_studio(profile, section, cx);
    }

    fn handle_kusto_studio_event(
        &mut self,
        view: Entity<KustoStudioView>,
        event: &KustoStudioEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            KustoStudioEvent::OpenUrl(url) => cx.open_url(url),
            KustoStudioEvent::OpenKql { title, text } => {
                let profile = view.read(cx).profile().clone();
                self.new_tab(cx, Some(text.clone()));
                // Pinned to the studio's connection and idle until Run.
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.name = title.clone();
                    tab.auto_named = false;
                    tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                        profile_id: profile.id.0,
                        database: profile.database.clone().filter(|d| !d.is_empty()),
                    });
                    tab.restored_connection_inert = true;
                    tab.editor
                        .clone()
                        .update(cx, |e, cx| e.set_database_type(profile.database_type, cx));
                }
                cx.notify();
            }
        }
    }
}
