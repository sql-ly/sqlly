//! How far back each table can be read.

use super::*;

impl FabricStudioView {
    pub(super) fn render_retention(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let r = match self.panels.onelake_ops.data.retention.get(&item.key) {
            Some(Load::Ready(r)) => r,
            Some(Load::Failed(f)) => return self.render_ops_start(Some(f), cx),
            _ => return self.render_ops_start(None, cx),
        };
        let mirror = r.mirror.as_ref().map(|m| match m {
            Ok(m) => match m.retention_days {
                Some(days) => line(
                    if days <= 1 { Tone::Warning } else { Tone::Info },
                    tf(
                        "fabric_studio.onelake_ops.retention.mirror_days",
                        &[("days", days)],
                    ),
                ),
                None => line(
                    Tone::Warning,
                    t("fabric_studio.onelake_ops.retention.mirror_unset"),
                ),
            },
            Err(f) => line(
                Tone::Warning,
                tf(
                    "fabric_studio.onelake_ops.retention.mirror_unread",
                    &[("message", failure_line(f))],
                ),
            ),
        });
        let grid = self.ops_grid(
            0,
            format!("retention|{:?}|{}", item.key, r.read_at),
            r.tables.len(),
            || {
                (
                    vec![
                        "fabric_studio.onelake_ops.col.table",
                        "fabric_studio.onelake_ops.col.safe_since",
                        "fabric_studio.onelake_ops.col.old_files",
                        "fabric_studio.onelake_ops.col.history",
                        "fabric_studio.onelake_ops.col.oldest_version",
                        "fabric_studio.onelake_ops.col.last_vacuum",
                    ],
                    r.tables
                        .iter()
                        .map(|row| {
                            vec![
                                shown_name(&row.table),
                                time_or(row.safe_since, unknown),
                                duration_text(&row.old_files),
                                duration_text(&row.history),
                                row.oldest_version.map_or_else(unknown, |v| v.to_string()),
                                time_or(row.last_vacuum, || {
                                    t("fabric_studio.onelake_ops.retention.no_vacuum_seen")
                                }),
                            ]
                        })
                        .collect(),
                )
            },
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap(s(16.0))
            .p(s(16.0))
            .child(
                column_body()
                    .children(mirror)
                    .child(line(
                        Tone::Info,
                        t("fabric_studio.onelake_ops.retention.explained"),
                    ))
                    .when(r.partial, |d| {
                        d.child(line(
                            Tone::Warning,
                            t("fabric_studio.onelake_ops.partial_list"),
                        ))
                    }),
            )
            .child(grid)
            .child(wrap_row().child(doc_link(
                "fabric-onelake-doc-retention",
                t("fabric_studio.onelake_ops.docs.retention"),
                DOCS_MIRROR_RETENTION,
            )))
            .into_any_element()
    }
}
