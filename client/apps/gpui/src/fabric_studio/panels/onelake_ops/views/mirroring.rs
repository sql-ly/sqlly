//! Mirroring status and the check of a source against the documented limits.

use super::*;

impl FabricStudioView {
    pub(super) fn render_mirroring(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let load = self.panels.onelake_ops.data.mirrors.get(&item.key);
        let report = match load {
            Some(Load::Ready(r)) => self.render_mirror_report(item, r, cx),
            Some(Load::Failed(f)) => self.render_ops_start(Some(f), cx),
            _ => self.render_ops_start(None, cx),
        };
        div()
            .flex()
            .flex_col()
            .gap(s(16.0))
            .pb(s(16.0))
            .child(report)
            .child(div().px(s(16.0)).child(self.render_limits(cx)))
            .into_any_element()
    }

    fn render_mirror_report(
        &self,
        item: &Item,
        r: &MirrorReport,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tone = match r.verdict {
            MirrorVerdict::Healthy if !r.needs_attention() => Tone::Good,
            MirrorVerdict::Starting if !r.needs_attention() => Tone::Info,
            _ => Tone::Warning,
        };
        let stopped_replicating = matches!(
            r.verdict,
            MirrorVerdict::Paused | MirrorVerdict::CapacityPaused | MirrorVerdict::Stopped
        );
        let earlier = self.panels.onelake_ops.data.earlier_mirrors.get(&item.key);
        let since = earlier.map(|e| r.rows_since(e));
        let this = cx.entity().downgrade();
        let gap = segmented_control(
            "fabric-onelake-max-lag",
            [900u64, 3_600, 21_600, 86_400].map(|secs| {
                let key = match secs {
                    900 => "fabric_studio.onelake_ops.lag_quarter_hour",
                    3_600 => "fabric_studio.onelake_ops.lag_hour",
                    21_600 => "fabric_studio.onelake_ops.lag_six_hours",
                    _ => "fabric_studio.onelake_ops.lag_day",
                };
                (secs, t(key))
            }),
            r.max_lag_secs,
            move |secs, _w, cx| {
                let _ = this.update(cx, |this, cx| this.set_max_lag(secs, cx));
            },
        );
        let portal = portal_workspace_url(&item.key.workspace_id);
        let grid = self.ops_grid(
            0,
            format!(
                "mirror|{:?}|{}|{}|{:?}",
                item.key,
                r.read_at,
                r.max_lag_secs,
                earlier.map(|e| e.read_at)
            ),
            r.tables.len(),
            || {
                (
                    vec![
                        "fabric_studio.onelake_ops.col.table",
                        "fabric_studio.onelake_ops.col.state",
                        "fabric_studio.onelake_ops.col.lag",
                        "fabric_studio.onelake_ops.col.lag_from",
                        "fabric_studio.onelake_ops.col.last_sync",
                        "fabric_studio.onelake_ops.col.reported_status",
                        "fabric_studio.onelake_ops.col.changes",
                        "fabric_studio.onelake_ops.col.changes_since",
                        "fabric_studio.onelake_ops.col.replicated",
                        "fabric_studio.onelake_ops.col.error",
                    ],
                    r.tables
                        .iter()
                        .enumerate()
                        .map(|(ix, row)| {
                            let (lag, basis) = lag_text(row);
                            let count = |n: Option<u64>| n.map_or_else(unknown, |n| n.to_string());
                            let new_rows = since.as_ref().and_then(|s| s.get(ix).copied());
                            vec![
                                shown_name(&row.table.display()),
                                table_verdict_text(row.verdict),
                                lag,
                                basis,
                                time_or(row.table.last_sync, || {
                                    t("fabric_studio.onelake_ops.never")
                                }),
                                shown_name(&row.table.status),
                                count(row.table.processed_rows),
                                new_rows.map_or_else(String::new, count),
                                row.table.processed_bytes.map_or_else(unknown, bytes_text),
                                row.table
                                    .error
                                    .as_ref()
                                    .map(|e| shown_name(&e.message))
                                    .unwrap_or_default(),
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
            .gap(s(12.0))
            .p(s(16.0))
            .child(
                column_body()
                    .child(line(tone, mirror_text(r.verdict, r.complete)))
                    .when_some(r.error.as_ref(), |d, e| {
                        d.child(line(
                            Tone::Warning,
                            tf(
                                "fabric_studio.onelake_ops.mirror.service_error",
                                &[("message", shown_name(&e.message))],
                            ),
                        ))
                    })
                    .child(div().text_color(Theme::text_dim()).child(tf(
                        "fabric_studio.onelake_ops.mirror.scope",
                        &[
                            ("problems", r.problem_tables().to_string()),
                            ("count", r.tables.len().to_string()),
                            ("status", shown_name(r.status.api_name())),
                            (
                                "capacity",
                                r.capacity_state.as_deref().map_or_else(unknown, shown_name),
                            ),
                            ("time", utc(r.read_at)),
                            ("source", source_label(r.source)),
                        ],
                    )))
                    .when(!r.complete, |d| {
                        d.child(line(
                            Tone::Warning,
                            t("fabric_studio.onelake_ops.partial_list"),
                        ))
                    })
                    .child(
                        wrap_row()
                            .child(t("fabric_studio.onelake_ops.mirror.accepted_gap"))
                            .child(gap)
                            .when(stopped_replicating, |d| {
                                d.child(
                                    Button::new("fabric-onelake-portal")
                                        .small()
                                        .outline()
                                        .label(t("fabric_studio.onelake_ops.mirror.open_portal"))
                                        .tooltip(portal.clone())
                                        .on_click(move |_, _, cx| cx.open_url(&portal)),
                                )
                            }),
                    ),
            )
            .child(grid)
            .child(
                column_body()
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .whitespace_normal()
                            .child(t("fabric_studio.onelake_ops.lag.explained")),
                    )
                    .child(
                        wrap_row()
                            .child(doc_link(
                                "fabric-onelake-doc-monitor",
                                t("fabric_studio.onelake_ops.docs.monitoring"),
                                DOCS_MONITOR,
                            ))
                            .child(doc_link(
                                "fabric-onelake-doc-trouble",
                                t("fabric_studio.onelake_ops.docs.troubleshooting"),
                                DOCS_TROUBLESHOOTING,
                            )),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_limits(&self, cx: &mut Context<Self>) -> Div {
        let panel = &self.panels.onelake_ops;
        let this = cx.entity().downgrade();
        let sources = segmented_control(
            "fabric-onelake-limit-source",
            MirrorSource::ALL.map(|source| (source, source.product_name())),
            panel.limit_source,
            move |source, _w, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.panels.onelake_ops.limit_source = source;
                    // The rules differ, so the last answer is not this one's.
                    this.panels.onelake_ops.data.limits = None;
                    cx.notify();
                });
            },
        );
        let docs = panel.limit_source.docs_url();
        let result = match &panel.data.limits {
            None => None,
            Some(Err(error)) => Some(
                line(
                    Tone::Warning,
                    match error {
                        None => t("fabric_studio.onelake_ops.limits.clipboard_empty"),
                        Some(_) => t("fabric_studio.onelake_ops.limits.not_a_result"),
                    },
                )
                .into_any_element(),
            ),
            Some(Ok(report)) => Some(self.render_limits_report(report, cx)),
        };
        div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .child(heading(t("fabric_studio.onelake_ops.limits.title")))
            .child(
                div()
                    .max_w(s(SECTION_MAX_WIDTH))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.onelake_ops.limits.body")),
            )
            .child(
                wrap_row()
                    .child(sources)
                    .child(
                        Button::new("fabric-onelake-limits-script")
                            .small()
                            .outline()
                            .label(t("fabric_studio.onelake_ops.limits.open_script"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_limits_script(cx))),
                    )
                    .child(
                        Button::new("fabric-onelake-limits-check")
                            .small()
                            .outline()
                            .label(if self.state.is_sample() {
                                t("fabric_studio.onelake_ops.limits.check_sample")
                            } else {
                                t("fabric_studio.onelake_ops.limits.check_copied")
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.check_copied_limits(cx))),
                    )
                    .child(doc_link(
                        "fabric-onelake-doc-limits",
                        t("fabric_studio.onelake_ops.docs.limits"),
                        docs,
                    )),
            )
            .children(result)
    }

    fn render_limits_report(&self, r: &LimitsReport, cx: &mut Context<Self>) -> AnyElement {
        let blocked = r.count(Impact::BlocksDatabase) + r.count(Impact::BlocksTable);
        let summary = if r.findings.is_empty() {
            line(
                Tone::Good,
                t("fabric_studio.onelake_ops.limits.nothing_found"),
            )
        } else {
            line(
                if blocked > 0 {
                    Tone::Warning
                } else {
                    Tone::Info
                },
                tf(
                    "fabric_studio.onelake_ops.limits.found",
                    &[
                        ("blocked", blocked),
                        ("columns", r.count(Impact::DropsColumn)),
                        ("values", r.count(Impact::ChangesValues)),
                    ],
                ),
            )
        };
        let not_checked = line(
            Tone::Info,
            t("fabric_studio.onelake_ops.limits.not_checked"),
        );
        let body = div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .child(summary)
            .child(not_checked);
        if r.findings.is_empty() {
            return body.into_any_element();
        }
        let sig = format!("limits|{}", self.panels.onelake_ops.limits_rev);
        body.child(self.ops_grid(
            1,
            sig,
            r.findings.len(),
            || {
                (
                    vec![
                        "fabric_studio.onelake_ops.col.impact",
                        "fabric_studio.onelake_ops.col.table",
                        "fabric_studio.onelake_ops.col.column",
                        "fabric_studio.onelake_ops.col.reason",
                    ],
                    r.findings
                        .iter()
                        .map(|f| {
                            vec![
                                impact_text(f.impact),
                                shown_name(&f.table),
                                shown_name(&f.column),
                                rule_text(f),
                            ]
                        })
                        .collect(),
                )
            },
            cx,
        ))
        .child(
            wrap_row().child(
                Button::new("fabric-onelake-limits-copy")
                    .small()
                    .outline()
                    .label(t("fabric_studio.health.copy_csv"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let csv = match &this.panels.onelake_ops.data.limits {
                            Some(Ok(report)) => limits_sheet(report).to_csv(),
                            _ => return,
                        };
                        this.copy(csv, "fabric_studio.notices.copied", cx);
                    })),
            ),
        )
        .into_any_element()
    }
}
