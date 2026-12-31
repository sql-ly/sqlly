//! Live, soft-deleted and billed bytes, and what a tier move costs.

use sqlly_fabric::capacity::price::format_amount;

use super::super::super::capacity::SectionPrice;
use super::*;

impl FabricStudioView {
    pub(super) fn render_storage(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let r = match self.panels.onelake_ops.data.storage.get(&item.key) {
            Some(Load::Ready(r)) => r,
            Some(Load::Failed(f)) => return self.render_ops_start(Some(f), cx),
            _ => return self.render_ops_start(None, cx),
        };
        let prices = StoragePrices::default();
        // A total that is missing something reads "at least".
        let total = |bytes: u64, whole: bool| {
            if whole {
                bytes_text(bytes)
            } else {
                tf(
                    "fabric_studio.onelake_ops.storage.at_least",
                    &[("size", bytes_text(bytes))],
                )
            }
        };
        let deleted_whole = r.complete && r.deleted_folders == 0;
        let billed = match (r.billing, r.billed_bytes()) {
            (Billing::NotBilled, _) => bytes_text(0),
            (_, Some(bytes)) => total(bytes, !r.is_lower_bound()),
            (Billing::FreeAllowance, None) => {
                t("fabric_studio.onelake_ops.storage.depends_on_allowance")
            }
            (Billing::AllBytes, None) => unknown(),
        };
        let mut facts = div()
            .flex()
            .flex_col()
            .child(self.fact_row(
                t("fabric_studio.onelake_ops.storage.live"),
                total(r.live_bytes, r.complete),
                false,
                None,
                cx,
            ))
            .child(
                self.fact_row(
                    t("fabric_studio.onelake_ops.storage.deleted"),
                    r.deleted_bytes
                        .map_or_else(unknown, |b| total(b, deleted_whole)),
                    false,
                    None,
                    cx,
                ),
            )
            .child(self.fact_row(
                t("fabric_studio.onelake_ops.storage.billed"),
                billed,
                false,
                None,
                cx,
            ));
        if let Some(cost) = r.monthly_cost(&prices) {
            let amount = tf(
                "fabric_studio.onelake_ops.storage.monthly_value",
                &[
                    ("amount", format!("{cost:.2}")),
                    ("currency", prices.currency.clone()),
                ],
            );
            facts = facts.child(self.fact_row(
                t("fabric_studio.onelake_ops.storage.monthly"),
                if r.is_lower_bound() {
                    tf(
                        "fabric_studio.onelake_ops.storage.at_least",
                        &[("size", amount)],
                    )
                } else {
                    amount
                },
                false,
                None,
                cx,
            ));
        }
        for tier in Tier::ALL {
            let used = r.tiers.get(&tier).copied().unwrap_or_default();
            facts = facts.child(self.fact_row(
                tf(
                    "fabric_studio.onelake_ops.storage.in_tier",
                    &[("tier", tier_text(tier))],
                ),
                total(used.bytes, r.complete),
                false,
                None,
                cx,
            ));
        }
        let mut notes = Vec::new();
        if !r.complete {
            notes.push(match &r.stopped {
                Some(e) => tf(
                    "fabric_studio.onelake_ops.storage.stopped",
                    &[
                        ("count", r.entries_read.to_string()),
                        ("message", api_error_line(e)),
                    ],
                ),
                None => tf(
                    "fabric_studio.onelake_ops.storage.cut_short",
                    &[("count", r.entries_read.to_string())],
                ),
            });
        }
        if r.deleted_folders > 0 {
            notes.push(tf(
                "fabric_studio.onelake_ops.storage.deleted_folders",
                &[("count", r.deleted_folders)],
            ));
        }
        if r.deleted_bytes.is_none() {
            notes.push(t("fabric_studio.onelake_ops.storage.deleted_unknown"));
        }
        if r.unknown_tier.files > 0 {
            notes.push(tf(
                "fabric_studio.onelake_ops.storage.unknown_tier",
                &[("size", bytes_text(r.unknown_tier.bytes))],
            ));
        }
        if r.shortcut_files > 0 {
            notes.push(tf(
                "fabric_studio.onelake_ops.storage.behind_shortcuts",
                &[("size", bytes_text(r.shortcut_bytes))],
            ));
        }
        if !r.shortcuts_known {
            notes.push(t("fabric_studio.onelake_ops.storage.shortcuts_unknown"));
        }
        let grid = self.ops_grid(
            0,
            format!("storage|{:?}|{}", item.key, r.read_at),
            r.folders.len(),
            || {
                (
                    vec![
                        "fabric_studio.onelake_ops.col.folder",
                        "fabric_studio.onelake_ops.col.live_size",
                        "fabric_studio.onelake_ops.col.live_files",
                        "fabric_studio.onelake_ops.col.deleted_size",
                        "fabric_studio.onelake_ops.col.deleted_files",
                    ],
                    r.folders
                        .iter()
                        .map(|f| {
                            let known = r.deleted_bytes.is_some();
                            vec![
                                shown_name(&f.folder),
                                bytes_text(f.live_bytes),
                                f.live_files.to_string(),
                                if known {
                                    bytes_text(f.deleted_bytes)
                                } else {
                                    unknown()
                                },
                                if known {
                                    f.deleted_files.to_string()
                                } else {
                                    unknown()
                                },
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
                    .child(div().text_color(Theme::text_dim()).child(tf(
                        "fabric_studio.onelake_ops.storage.scope",
                        &[
                            ("count", r.entries_read.to_string()),
                            ("time", utc(r.read_at)),
                            ("source", source_label(r.source)),
                        ],
                    )))
                    .child(facts)
                    .when(r.billing == Billing::FreeAllowance, |d| {
                        d.child(line(
                            Tone::Info,
                            t("fabric_studio.onelake_ops.storage.allowance"),
                        ))
                    })
                    .children(notes.into_iter().map(|n| line(Tone::Warning, n)))
                    .child(line(
                        Tone::Info,
                        t("fabric_studio.onelake_ops.storage.system_data"),
                    )),
            )
            .child(grid)
            .child(self.render_tier_move(item, r, &prices, cx))
            .child(
                wrap_row()
                    .child(doc_link(
                        "fabric-onelake-doc-size",
                        t("fabric_studio.onelake_ops.docs.item_size"),
                        DOCS_ITEM_SIZE,
                    ))
                    .child(doc_link(
                        "fabric-onelake-doc-soft-delete",
                        t("fabric_studio.onelake_ops.docs.soft_delete"),
                        DOCS_SOFT_DELETE,
                    ))
                    .child(doc_link(
                        "fabric-onelake-doc-tiers",
                        t("fabric_studio.onelake_ops.docs.tiers"),
                        DOCS_TIERS,
                    )),
            )
            .into_any_element()
    }

    fn render_tier_move(
        &self,
        item: &Item,
        r: &StorageReport,
        prices: &StoragePrices,
        cx: &mut Context<Self>,
    ) -> Div {
        let panel = &self.panels.onelake_ops;
        let (from, to) = (panel.move_from, panel.move_to);
        let picker = |id: &'static str, chosen: Tier, set: fn(&mut PanelState, Tier)| {
            let this = cx.entity().downgrade();
            segmented_control(id, tier_choices(), chosen, move |tier, _w, cx| {
                let _ = this.update(cx, |this, cx| {
                    set(&mut this.panels.onelake_ops, tier);
                    cx.notify();
                });
            })
        };
        let moved: TierUse = r.tiers.get(&from).copied().unwrap_or_default();
        let result = if r.billing != Billing::AllBytes {
            line(
                Tone::Info,
                t("fabric_studio.onelake_ops.move.mirrors_exempt"),
            )
        } else if from == to || moved.files == 0 {
            line(
                Tone::Info,
                t("fabric_studio.onelake_ops.move.nothing_to_move"),
            )
        } else {
            let cost = move_cost(from, to, moved, prices);
            let saving = line(
                Tone::Info,
                tf(
                    if cost.monthly_saving >= 0.0 {
                        "fabric_studio.onelake_ops.move.saves"
                    } else {
                        "fabric_studio.onelake_ops.move.adds"
                    },
                    &[
                        ("amount", format!("{:.2}", cost.monthly_saving.abs())),
                        ("currency", prices.currency.clone()),
                    ],
                ),
            );
            let mut lines = div()
                .flex()
                .flex_col()
                .gap(s(4.0))
                .child(line(
                    Tone::Info,
                    tf(
                        "fabric_studio.onelake_ops.move.once",
                        &[
                            ("low", format!("{:.0}", cost.cu_seconds_low())),
                            ("high", format!("{:.0}", cost.cu_seconds_high())),
                            ("files", moved.files.to_string()),
                            ("size", bytes_text(moved.bytes)),
                        ],
                    ),
                ))
                .child(saving);
            let dim = |text: String| {
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(text)
            };
            match self.workspace_price(&item.key.workspace_id, cx) {
                Some(SectionPrice { price, source }) => {
                    let money = |cu_seconds: f64| {
                        format_amount(price.amount_for_cu_seconds(cu_seconds), &price.currency)
                    };
                    lines = lines.child(line(
                        Tone::Info,
                        tf(
                            "fabric_studio.onelake_ops.move.once_amount",
                            &[
                                ("low", money(cost.cu_seconds_low())),
                                ("high", money(cost.cu_seconds_high())),
                            ],
                        ),
                    ));
                    if let Some(months) = cost.months_to_pay_back(&price, prices) {
                        lines = lines.child(line(
                            Tone::Info,
                            tf(
                                "fabric_studio.onelake_ops.move.pays_back",
                                &[("months", format!("{months:.1}"))],
                            ),
                        ));
                    } else if !price.currency.eq_ignore_ascii_case(&prices.currency) {
                        lines = lines.child(line(
                            Tone::Info,
                            tf(
                                "fabric_studio.onelake_ops.move.two_currencies",
                                &[
                                    ("storage_currency", prices.currency.clone()),
                                    ("capacity_currency", price.currency.clone()),
                                ],
                            ),
                        ));
                    }
                    lines = lines.children(source.map(dim));
                }
                None => {
                    lines = lines.child(dim(t("fabric_studio.capacity.price_unknown_here")));
                }
            }
            if cost.early_deletion_fee_max > 0.0 {
                lines = lines.child(line(
                    Tone::Warning,
                    tf(
                        "fabric_studio.onelake_ops.move.early_fee",
                        &[
                            ("tier", tier_text(from)),
                            ("days", from.minimum_days().to_string()),
                            ("amount", format!("{:.2}", cost.early_deletion_fee_max)),
                            ("currency", prices.currency.clone()),
                        ],
                    ),
                ));
            }
            lines
        };
        column_body()
            .child(heading(t("fabric_studio.onelake_ops.move.title")))
            .child(
                wrap_row()
                    .child(t("fabric_studio.onelake_ops.move.from"))
                    .child(picker("fabric-onelake-move-from", from, |p, tier| {
                        p.move_from = tier;
                    }))
                    .child(t("fabric_studio.onelake_ops.move.to"))
                    .child(picker("fabric-onelake-move-to", to, |p, tier| {
                        p.move_to = tier;
                    })),
            )
            .child(result)
            .child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(tf(
                        "fabric_studio.onelake_ops.move.prices",
                        &[
                            ("hot", prices.hot.to_string()),
                            ("cool", prices.cool.to_string()),
                            ("cold", prices.cold.to_string()),
                            ("currency", prices.currency.clone()),
                        ],
                    )),
            )
    }
}
