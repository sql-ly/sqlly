//! Explorer actions on document stores.

use super::*;
use crate::schema_tree::{ExplorerActionContext, NodeKind};

impl AppView {
    /// Read the first documents of the clicked collection or table in a new
    /// tab. Every run gate still applies.
    pub(super) fn browse_store_container(
        &mut self,
        context: &ExplorerActionContext,
        cx: &mut Context<Self>,
    ) {
        let NodeKind::StoreContainer { name, .. } = &context.kind else {
            return;
        };
        let Some(target) = self.resolve_explorer_target(
            context.server_id.as_ref(),
            context.database.as_deref(),
            cx,
        ) else {
            return;
        };
        let parent = crate::schema_tree::docstore::parent_of(&context.node_id);
        let Some(text) = sqlly_lang::docstore::browse_statement(
            target.database_type,
            parent.as_deref(),
            name,
            true,
        ) else {
            return;
        };
        self.with_explorer_target_active(Some(target), cx, move |app, cx| {
            app.new_tab(cx, Some(text));
            app.execute_query(app.active_tab, cx);
            cx.notify();
        });
    }
}
