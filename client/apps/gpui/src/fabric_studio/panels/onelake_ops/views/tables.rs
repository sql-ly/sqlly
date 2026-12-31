//! Tables as Delta and Iceberg clients see them.

use super::*;

impl FabricStudioView {
    pub(super) fn render_tables(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.onelake_ops;
        let list = match panel.data.tables.get(&item.key) {
            Some(Load::Ready(l)) => l,
            Some(Load::Failed(f)) => return self.render_ops_start(Some(f), cx),
            _ => return self.render_ops_start(None, cx),
        };
        if list.items.is_empty() {
            return self.render_pane_empty(
                t("fabric_studio.onelake_ops.tables.none"),
                if list.complete {
                    String::new()
                } else {
                    t("fabric_studio.onelake_ops.partial_list")
                },
            );
        }
        let this = cx.entity().downgrade();
        let format = segmented_control(
            "fabric-onelake-table-format",
            [(false, "Delta"), (true, "Iceberg")],
            panel.iceberg,
            move |iceberg, _w, cx| {
                let _ = this.update(cx, |this, cx| {
                    let panel = &mut this.panels.onelake_ops;
                    panel.iceberg = iceberg;
                    let open = panel
                        .data
                        .table
                        .as_ref()
                        .map(|(item, table, _)| (item.clone(), table.clone()));
                    if let Some((item, table)) = open {
                        this.open_table(item, table, cx);
                    }
                    cx.notify();
                });
            },
        );
        let open = panel.data.table.as_ref().filter(|(i, ..)| i == &item.key);
        let (pager, shown) = self.render_list_pager(list.items.len(), cx);
        let rows: Vec<Div> = list.items[shown]
            .iter()
            .enumerate()
            .map(|(ix, table)| {
                let (key, chosen) = (item.key.clone(), table.clone());
                let is_open = open.is_some_and(|(_, t, _)| t == table);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s_gap())
                    .child(name_cell(&table.display()))
                    .child(
                        div()
                            .flex_none()
                            .text_color(Theme::text_dim())
                            .child(shown_name(&table.format)),
                    )
                    .child(
                        Button::new(("fabric-onelake-table", ix))
                            .small()
                            .map(|button| chosen_button(button, is_open))
                            .label(t("fabric_studio.onelake_ops.tables.details"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_table(key.clone(), chosen.clone(), cx);
                            })),
                    )
            })
            .collect();
        let details = open.map(|(_, table, load)| self.render_table_details(table, load, cx));
        div()
            .flex()
            .flex_col()
            .gap(s(16.0))
            .p(s(16.0))
            .child(wrap_row().child(format).child(doc_link(
                "fabric-onelake-doc-table-apis",
                t("fabric_studio.onelake_ops.docs.table_apis"),
                DOCS_TABLE_APIS,
            )))
            .children(details)
            .when(!list.complete, |d| {
                d.child(line(
                    Tone::Warning,
                    t("fabric_studio.onelake_ops.partial_list"),
                ))
            })
            .child(column_body().children(rows).children(pager))
            .into_any_element()
    }

    fn render_table_details(
        &self,
        table: &TableRef,
        load: &Load<TableDetails>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let details = match load {
            Load::Ready(d) => d,
            Load::Failed(f) => {
                return line(
                    Tone::Warning,
                    tf(
                        "fabric_studio.onelake_ops.tables.failed",
                        &[
                            ("table", code(&shown_name(&table.display()))),
                            ("message", failure_line(f)),
                        ],
                    ),
                )
                .into_any_element();
            }
            _ => {
                return div()
                    .child(t("fabric_studio.onelake_ops.progress.reading"))
                    .into_any_element();
            }
        };
        let fact = |label: &str, value: String, cx: &mut Context<Self>| {
            self.fact_row(t(label), value, true, None, cx)
        };
        let mut body = column_body().child(heading(shown_name(&table.display())));
        let columns = match details {
            TableDetails::Delta(d) => {
                body = body
                    .child(fact(
                        "fabric_studio.onelake_ops.tables.format",
                        shown_name(&d.format),
                        cx,
                    ))
                    .child(fact(
                        "fabric_studio.onelake_ops.tables.stored_at",
                        shown_name(&d.location),
                        cx,
                    ))
                    .child(fact(
                        "fabric_studio.onelake_ops.tables.updated",
                        time_or(d.updated, unknown),
                        cx,
                    ));
                &d.columns
            }
            TableDetails::Iceberg(d) => {
                let format = match d.format_version {
                    Some(v) => format!("Iceberg v{v}"),
                    None => "Iceberg".to_string(),
                };
                body = body
                    .child(fact("fabric_studio.onelake_ops.tables.format", format, cx))
                    .child(fact(
                        "fabric_studio.onelake_ops.tables.stored_at",
                        shown_name(&d.location),
                        cx,
                    ))
                    .child(fact(
                        "fabric_studio.onelake_ops.tables.updated",
                        time_or(d.updated, unknown),
                        cx,
                    ))
                    .when(d.made_from_delta, |b| {
                        b.child(line(
                            Tone::Info,
                            t("fabric_studio.onelake_ops.tables.made_from_delta"),
                        ))
                    });
                &d.columns
            }
        };
        let kind = match details {
            TableDetails::Delta(_) => "delta",
            TableDetails::Iceberg(_) => "iceberg",
        };
        let grid = self.ops_grid(
            0,
            format!("table|{kind}|{}|{columns:?}", table.location),
            columns.len(),
            || column_rows(columns),
            cx,
        );
        let snapshots = match details {
            TableDetails::Iceberg(d) if !d.snapshots.is_empty() => Some(self.ops_grid(
                1,
                format!("snapshots|{}|{:?}", table.location, d.snapshots.first()),
                d.snapshots.len().min(SNAPSHOTS_SHOWN),
                || {
                    let count = |n: Option<u64>| n.map_or_else(unknown, |n| n.to_string());
                    (
                        vec![
                            "fabric_studio.onelake_ops.col.snapshot",
                            "fabric_studio.onelake_ops.col.time",
                            "fabric_studio.onelake_ops.col.operation",
                            "fabric_studio.onelake_ops.col.rows",
                            "fabric_studio.onelake_ops.col.live_files",
                            "fabric_studio.onelake_ops.col.live_size",
                        ],
                        d.snapshots
                            .iter()
                            .take(SNAPSHOTS_SHOWN)
                            .map(|s| {
                                vec![
                                    s.id.clone(),
                                    time_or(s.at, unknown),
                                    shown_name(&s.operation),
                                    count(s.total_records),
                                    count(s.total_files),
                                    s.total_bytes.map_or_else(unknown, bytes_text),
                                ]
                            })
                            .collect(),
                    )
                },
                cx,
            )),
            _ => None,
        };
        div()
            .flex()
            .flex_col()
            .gap(s(12.0))
            .child(body)
            .child(grid)
            .children(snapshots)
            .into_any_element()
    }
}
