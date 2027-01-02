//! Catalog facts for an AI question. "Explain error", "Explain plan" and
//! "Analyze last run" open the AI panel with a prompt; this adds the tables
//! behind it (columns, keys, indexes, row estimates) as an attachment the
//! user can read or remove before asking.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

/// Facts for an earlier question must not land on a later one.
static LATEST: AtomicU64 = AtomicU64::new(0);

impl AppView {
    pub(super) fn attach_catalog_facts(
        &mut self,
        tab_index: usize,
        sql: String,
        cx: &mut Context<Self>,
    ) {
        if !crate::workbench::Surface::Privacy.is_released() {
            return;
        }
        let label = crate::localization::text("workbench.privacy.facts_label");
        let turn = self
            .ai_panel
            .update(cx, |panel, cx| panel.clear_facts(&label, cx));
        let request = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(tab) = self.tabs.get(tab_index) else {
            return;
        };
        let target = tab.connection_target.as_ref();
        let store = crate::connection::ConnectionStore::global();
        // The connection the results came from, then the tab's own.
        let ran_on = tab.results.read(cx).result_connections();
        let Some(profile) = ran_on
            .first()
            .and_then(|id| store.get(*id))
            .or_else(|| target.and_then(|target| store.get(target.profile_id)))
            .or_else(|| self.active_profile.clone())
        else {
            return;
        };
        let database = target
            .filter(|target| target.profile_id == profile.id.0)
            .and_then(|target| target.database.clone())
            .or_else(|| profile.database.clone())
            .unwrap_or_default();
        let services = self.services_for_profile(&profile);
        let executor = services.queries.clone();
        let lists = sqlly_services::mcp::table_access::TableAccess::new(
            &services,
            crate::mcp_settings::saved_policy(),
        );
        let task = crate::tokio_handle().spawn(async move {
            sqlly_services::ai_privacy::grounding::catalog_facts(
                executor,
                &lists,
                &profile,
                &database,
                &sql,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
        });
        let panel = self.ai_panel.downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(Some(facts)) = task.await else {
                return;
            };
            if LATEST.load(Ordering::Relaxed) == request {
                let _ = panel.update(cx, |panel, cx| panel.attach_facts(&label, &facts, turn, cx));
            }
        })
        .detach();
    }
}
