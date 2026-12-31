//! Default tier and lifecycle rules of the workspace.

use super::*;

impl FabricStudioView {
    pub(super) fn render_lifecycle(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let workspace = &item.key.workspace_id;
        let l = match self.panels.onelake_ops.data.lifecycle.get(workspace) {
            Some(Load::Ready(l)) => l,
            Some(Load::Failed(f)) => return self.render_ops_start(Some(f), cx),
            _ => return self.render_ops_start(None, cx),
        };
        let name = self
            .state
            .inventory
            .ready()
            .and_then(|inv| inv.workspace(workspace))
            .map_or_else(|| workspace.clone(), |w| w.display_name.clone());
        let sent = |v: &Option<String>| {
            v.as_deref().map_or_else(
                || t("fabric_studio.onelake_ops.lifecycle.not_sent"),
                shown_name,
            )
        };
        let deleted = match (&l.settings.soft_delete, l.settings.soft_delete_days) {
            (Some(status), Some(days)) => tf(
                "fabric_studio.onelake_ops.lifecycle.soft_delete_days",
                &[("status", shown_name(status)), ("days", days.to_string())],
            ),
            (status, _) => sent(status),
        };
        let facts = div()
            .flex()
            .flex_col()
            .child(self.fact_row(
                t("fabric_studio.onelake_ops.lifecycle.default_tier"),
                sent(&l.settings.default_tier),
                false,
                None,
                cx,
            ))
            .child(self.fact_row(
                t("fabric_studio.onelake_ops.lifecycle.policy"),
                sent(&l.settings.policy),
                false,
                None,
                cx,
            ))
            .child(self.fact_row(
                t("fabric_studio.onelake_ops.lifecycle.soft_delete"),
                deleted,
                false,
                None,
                cx,
            ));
        let rules = match &l.rules {
            Err(e) => line(
                Tone::Warning,
                tf(
                    "fabric_studio.onelake_ops.lifecycle.rules_unread",
                    &[("message", api_error_line(e))],
                ),
            )
            .into_any_element(),
            Ok(rules) if rules.is_empty() => line(
                Tone::Info,
                t("fabric_studio.onelake_ops.lifecycle.no_rules"),
            )
            .into_any_element(),
            Ok(rules) => self
                .ops_grid(
                    0,
                    format!("lifecycle|{workspace}|{rules:?}"),
                    rules.len(),
                    || {
                        (
                            vec![
                                "fabric_studio.onelake_ops.col.rule",
                                "fabric_studio.onelake_ops.col.enabled",
                                "fabric_studio.onelake_ops.col.moves",
                                "fabric_studio.onelake_ops.col.applies_to",
                            ],
                            rules.iter().map(rule_row).collect(),
                        )
                    },
                    cx,
                )
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap(s(16.0))
            .p(s(16.0))
            .child(
                column_body()
                    .child(heading(tf(
                        "fabric_studio.onelake_ops.lifecycle.title",
                        &[("workspace", shown_name(&name))],
                    )))
                    .child(facts),
            )
            .child(rules)
            .child(wrap_row().child(doc_link(
                "fabric-onelake-doc-lifecycle",
                t("fabric_studio.onelake_ops.docs.tiers"),
                DOCS_TIERS,
            )))
            .into_any_element()
    }
}
