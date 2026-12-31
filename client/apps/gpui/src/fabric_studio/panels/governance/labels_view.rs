//! Labels and domains: which items carry a sensitivity label, what the
//! labels are called, and which domain each workspace belongs to.

use super::*;

/// Label names are kept on this computer, one file per account.
#[cfg(not(target_arch = "wasm32"))]
fn names_file(account_id: &str) -> Option<std::path::PathBuf> {
    Some(
        store_fs::data_dir("fabric-labels")?
            .join(format!("{}.json", store_fs::account_stem(account_id))),
    )
}

fn label_text(names: &BTreeMap<String, String>, id: &str) -> String {
    names
        .get(&id.to_lowercase())
        .cloned()
        .unwrap_or_else(|| id.to_string())
}

fn item_rows(
    report: &LabelReport,
    names: &BTreeMap<String, String>,
    needle: &str,
) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = vec![
        t("fabric_studio.access.col_item"),
        t("fabric_studio.access.col_item_type"),
        t("fabric_studio.access.col_workspace"),
        t("fabric_studio.governance.col_label"),
    ];
    let rows = report
        .items()
        .map(|(w, i)| {
            vec![
                i.name.clone(),
                item_type_label(&i.item_type),
                w.name.clone(),
                i.label_id.as_ref().map_or_else(
                    || t("fabric_studio.governance.label_none"),
                    |id| label_text(names, id),
                ),
            ]
        })
        .filter(|row| {
            needle.is_empty() || row.iter().any(|cell| cell.to_lowercase().contains(needle))
        })
        .collect();
    (headers, rows)
}

fn domain_rows(
    report: &LabelReport,
    names: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = vec![
        t("fabric_studio.governance.col_domain"),
        t("fabric_studio.governance.col_parent_domain"),
        t("fabric_studio.governance.col_default_label"),
        t("fabric_studio.governance.col_workspaces"),
        t("fabric_studio.governance.col_labelled"),
    ];
    let rows = report
        .domain_rows()
        .into_iter()
        .map(|d| {
            let listed = d.workspaces.join(", ");
            vec![
                d.name.unwrap_or(d.id),
                d.parent.unwrap_or_default(),
                d.default_label_id
                    .map(|id| label_text(names, &id))
                    .unwrap_or_default(),
                if d.workspaces_whole {
                    listed
                } else {
                    tf(
                        "fabric_studio.governance.domain_partial",
                        &[("workspaces", listed.as_str())],
                    )
                },
                tf(
                    "fabric_studio.governance.labelled_of",
                    &[
                        ("labelled", d.labelled.to_string().as_str()),
                        ("total", d.items.to_string().as_str()),
                    ],
                ),
            ]
        })
        .collect();
    (headers, rows)
}

/// A line for a source that was refused, cut short or skipped.
fn unread<T>(what: &str, layer: &Layer<T>) -> Option<Div> {
    let named = [("source", what)];
    match layer {
        Layer::NotApplicable | Layer::Ready { complete: true, .. } => None,
        Layer::NotRead => Some(tf("fabric_studio.governance.gap_not_read", &named)),
        Layer::Ready { .. } => Some(tf("fabric_studio.governance.gap_cut_short", &named)),
        Layer::Failed(f) => Some(tf(
            "fabric_studio.governance.gap_failed",
            &[("source", what), ("reason", failure_words(f).as_str())],
        )),
    }
    .map(|text| note(true, text))
}

impl FabricStudioView {
    pub(super) fn load_label_report(&mut self, cx: &mut Context<Self>) {
        if self.panels.governance.labels.is_loading() {
            return;
        }
        let admin = self.panels.governance.admin;
        self.panels.governance.rev += 1;
        if self.state.is_sample() {
            let panel = &mut self.panels.governance;
            panel.labels = Load::Ready(demo::sample_labels(Utc::now(), admin));
            if panel.label_names.is_empty() {
                panel.label_names = demo::LABEL_NAMES
                    .iter()
                    .map(|(id, name)| (id.to_string(), name.to_string()))
                    .collect();
            }
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(inventory) = self.state.inventory.ready().cloned() else {
                return;
            };
            self.panels.governance.labels = Load::Loading;
            self.read_label_names();
            self.with_token(
                Op::Panel(Section::Governance),
                cx,
                async move |live, _progress| {
                    live.client()
                        .load_labels(&inventory, admin, Utc::now())
                        .await
                },
                |this, result, _cx| {
                    let panel = &mut this.panels.governance;
                    panel.rev += 1;
                    panel.labels = match result {
                        Ok(report) => Load::Ready(report),
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_label_names(&mut self) {
        let Some(path) = self
            .live_account
            .as_ref()
            .and_then(|a| names_file(&a.account_id))
        else {
            return;
        };
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(names) => self.panels.governance.label_names = names,
                Err(_) => store_fs::quarantine(&path),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("could not read Fabric label names: {e}"),
        }
    }

    fn save_label_name(&mut self, cx: &mut Context<Self>) {
        let panel = &mut self.panels.governance;
        let Some(id) = panel.naming.take() else {
            return;
        };
        let name = panel.label_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            panel.label_names.remove(&id);
        } else {
            panel.label_names.insert(id, name);
        }
        panel.rev += 1;
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(self.state.mode, Mode::Live { .. })
            && let Some(path) = self
                .live_account
                .as_ref()
                .and_then(|a| names_file(&a.account_id))
            && let Ok(bytes) = serde_json::to_vec_pretty(&self.panels.governance.label_names)
            && let Err(e) = store_fs::write_private_atomic(&path, &bytes)
        {
            tracing::warn!("could not save Fabric label names: {e}");
            self.notice = Some("fabric_studio.governance.label_not_saved");
        }
        cx.notify();
    }

    pub(super) fn render_labels(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.governance;
        let report = match &panel.labels {
            Load::Ready(report) => report,
            Load::Failed(f) => {
                return self.render_failure(f, RetryTarget::Panel(Section::Governance), cx);
            }
            other => {
                return self.governance_empty(
                    other.is_loading(),
                    "fabric_studio.governance.labels_empty_title",
                    "fabric_studio.governance.labels_empty_body",
                );
            }
        };
        let names = &panel.label_names;
        let mut col = div()
            .flex()
            .flex_col()
            .child(observed(report.source, report.observed_at))
            .child(note(false, t("fabric_studio.governance.label_ids_note")));
        for w in &report.workspaces {
            col = col.children(unread(&w.name, &w.items));
        }
        col = col.child(heading(t("fabric_studio.governance.label_names_title")));
        for (ix, (id, count)) in report.label_counts().into_iter().enumerate() {
            col = col.child(self.label_row(ix, id, count, cx));
        }

        col = col
            .child(heading(t("fabric_studio.governance.items_title")))
            .child(self.governance_filter());
        let sig = self.governance_sig();
        let needle = sig.2.clone();
        col = col.child(grid(&panel.items, sig, cx, || {
            item_rows(report, names, &needle)
        }));

        col = col.child(heading(t("fabric_studio.governance.domains_title")));
        col = col.children(match &report.domains {
            Layer::NotRead => Some(note(
                false,
                t("fabric_studio.governance.domains_admin_note"),
            )),
            other => unread(&t("fabric_studio.governance.domain_list"), other),
        });
        for w in &report.workspaces {
            if matches!(w.domain, Layer::Failed(_)) {
                col = col.children(unread(
                    &tf(
                        "fabric_studio.governance.domain_of",
                        &[("workspace", w.name.as_str())],
                    ),
                    &w.domain,
                ));
            }
        }
        let sig = (
            panel.rev,
            crate::localization::chrome_revision(),
            String::new(),
        );
        col.child(grid(&panel.domains, sig, cx, || domain_rows(report, names)))
            .into_any_element()
    }

    /// One label: its name or ID, how many items carry it, and naming it.
    fn label_row(&self, ix: usize, id: String, count: usize, cx: &mut Context<Self>) -> Div {
        let panel = &self.panels.governance;
        let named = panel.label_names.get(&id).cloned();
        let row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .py(s(3.0));
        if panel.naming.as_ref() == Some(&id) {
            return row
                .child(
                    div()
                        .w(s(240.0))
                        .child(Input::new(&panel.label_input).small()),
                )
                .child(
                    Button::new("fabric-governance-label-save")
                        .small()
                        .primary()
                        .label(t("fabric_studio.governance.save_name"))
                        .on_click(cx.listener(|this, _, _, cx| this.save_label_name(cx))),
                )
                .child(
                    div()
                        .font_family(mono())
                        .text_color(Theme::text_dim())
                        .child(id),
                );
        }
        row.children(
            named
                .clone()
                .map(|name| div().text_color(Theme::text()).child(name)),
        )
        .child(
            div()
                .font_family(mono())
                .text_color(Theme::text_dim())
                .child(id.clone()),
        )
        .child(div().text_color(Theme::text_dim()).child(tf(
            "fabric_studio.governance.label_items",
            &[("count", count.to_string().as_str())],
        )))
        .child(
            Button::new(("fabric-governance-label-name", ix))
                .xsmall()
                .ghost()
                .label(t("fabric_studio.governance.name_label"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let panel = &mut this.panels.governance;
                    panel.naming = Some(id.clone());
                    let input = panel.label_input.clone();
                    let name = named.clone().unwrap_or_default();
                    input.update(cx, |input, cx| {
                        input.set_value(name, window, cx);
                        input.focus(window, cx);
                    });
                    cx.notify();
                })),
        )
    }
}
