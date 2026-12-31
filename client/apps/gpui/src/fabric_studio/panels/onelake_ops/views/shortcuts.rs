//! Where shortcuts lead, who pays, and whether a read worked.

use super::*;

impl FabricStudioView {
    pub(super) fn render_shortcuts(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let data = &self.panels.onelake_ops.data;
        let list = match data.shortcuts.get(&item.key) {
            Some(Load::Ready(l)) => l,
            Some(Load::Failed(f)) => return self.render_ops_start(Some(f), cx),
            _ => return self.render_ops_start(None, cx),
        };
        if list.items.is_empty() {
            return self.render_pane_empty(
                t("fabric_studio.onelake_ops.shortcuts.none"),
                if list.complete {
                    String::new()
                } else {
                    t("fabric_studio.onelake_ops.partial_list")
                },
            );
        }
        let test_of = |s: &ShortcutInfo| data.read_tests.get(&(item.key.clone(), s.full_path()));
        let access: Vec<String> = list.items.iter().map(|s| access_text(test_of(s))).collect();
        let grid = self.ops_grid(
            0,
            format!("shortcuts|{:?}|{:?}|{access:?}", item.key, list.items),
            list.items.len(),
            || {
                (
                    vec![
                        "fabric_studio.onelake_ops.col.shortcut",
                        "fabric_studio.onelake_ops.col.target_kind",
                        "fabric_studio.onelake_ops.col.target",
                        "fabric_studio.onelake_ops.col.storage_paid",
                        "fabric_studio.onelake_ops.col.reads_paid",
                        "fabric_studio.onelake_ops.col.identity",
                        "fabric_studio.onelake_ops.col.access",
                    ],
                    list.items
                        .iter()
                        .zip(&access)
                        .map(|(s, access)| {
                            let (storage, reads) = match s.billing(&item.key) {
                                ShortcutBilling::OtherItem => (
                                    t("fabric_studio.onelake_ops.pays.target_capacity"),
                                    t("fabric_studio.onelake_ops.pays.this_capacity"),
                                ),
                                ShortcutBilling::SameWorkspace => (
                                    t("fabric_studio.onelake_ops.pays.this_capacity"),
                                    t("fabric_studio.onelake_ops.pays.this_capacity"),
                                ),
                                ShortcutBilling::OutsideProvider => (
                                    t("fabric_studio.onelake_ops.pays.provider"),
                                    t("fabric_studio.onelake_ops.pays.provider"),
                                ),
                                ShortcutBilling::Unknown => (unknown(), unknown()),
                            };
                            let identity = match s.identity() {
                                ShortcutIdentity::Reader => {
                                    t("fabric_studio.onelake_ops.identity.reader")
                                }
                                ShortcutIdentity::Connection => {
                                    t("fabric_studio.onelake_ops.identity.connection")
                                }
                                ShortcutIdentity::Unknown => unknown(),
                            };
                            let target = s.target_text();
                            vec![
                                shown_name(&s.full_path()),
                                shown_name(s.kind()),
                                if target.is_empty() {
                                    t("fabric_studio.onelake_ops.shortcuts.hidden_target")
                                } else {
                                    shown_name(&target)
                                },
                                storage,
                                reads,
                                identity,
                                access.clone(),
                            ]
                        })
                        .collect(),
                )
            },
            cx,
        );
        let (pager, shown) = self.render_list_pager(list.items.len(), cx);
        let tests = list.items[shown].iter().enumerate().map(|(ix, s)| {
            let test = test_of(s);
            let (item, shortcut) = (item.key.clone(), s.clone());
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s_gap())
                .child(name_cell(&s.full_path()))
                // The grid's Access column is often scrolled out of sight.
                .when(test.is_some(), |d| {
                    d.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_right()
                            .text_color(Theme::text_dim())
                            .child(access_text(test)),
                    )
                })
                .child(
                    Button::new(("fabric-onelake-test-read", ix))
                        .small()
                        .outline()
                        .label(t("fabric_studio.onelake_ops.shortcuts.test_read"))
                        .disabled(test.is_some_and(Load::is_loading))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.test_shortcut(item.clone(), shortcut.clone(), cx);
                        })),
                )
        });
        let tests: Vec<Div> = tests.collect();
        div()
            .flex()
            .flex_col()
            .gap(s(16.0))
            .p(s(16.0))
            .when(!list.complete, |d| {
                d.child(line(
                    Tone::Warning,
                    t("fabric_studio.onelake_ops.partial_list"),
                ))
            })
            .child(grid)
            .child(
                column_body()
                    .child(heading(t("fabric_studio.onelake_ops.shortcuts.test_title")))
                    .child(line(
                        Tone::Info,
                        t("fabric_studio.onelake_ops.shortcuts.test_body"),
                    ))
                    .children(tests)
                    .children(pager)
                    .child(
                        wrap_row()
                            .child(doc_link(
                                "fabric-onelake-doc-shortcuts",
                                t("fabric_studio.onelake_ops.docs.shortcuts"),
                                DOCS_SHORTCUTS,
                            ))
                            .child(doc_link(
                                "fabric-onelake-doc-shortcut-security",
                                t("fabric_studio.onelake_ops.docs.shortcut_security"),
                                DOCS_SHORTCUT_SECURITY,
                            )),
                    ),
            )
            .into_any_element()
    }
}
