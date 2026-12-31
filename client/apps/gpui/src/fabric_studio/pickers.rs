//! The searchable pickers (item, run item, snapshot pair, drift table,
//! account) and keeping their options in step with the state.

use super::*;

/// A row in one of the section pickers: a name, a muted detail (type or
/// workspace) and an optional type glyph.
#[derive(Clone)]
pub(super) struct PickerOption<V> {
    value: V,
    title: SharedString,
    detail: SharedString,
    glyph: Option<AppIcon>,
}

impl<V> PickerOption<V> {
    /// A name and a muted detail, without a glyph.
    pub(super) fn plain(value: V, title: String, detail: String) -> Self {
        Self {
            value,
            title: title.into(),
            detail: detail.into(),
            glyph: None,
        }
    }
}

impl<V: Clone + PartialEq + 'static> SelectItem for PickerOption<V> {
    type Value = V;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn render(&self, _: &mut Window, _: &mut gpui::App) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(6.0))
            .min_w_0()
            .when_some(self.glyph, |d, g| d.child(icon(g, Theme::text_dim())))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(self.title.clone()),
            )
            .when(!self.detail.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(Theme::text_dim())
                        .child(self.detail.clone()),
                )
            })
    }

    fn value(&self) -> &V {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        self.title.to_lowercase().contains(&q) || self.detail.to_lowercase().contains(&q)
    }
}

pub(super) type ItemPicker = SelectState<SearchableVec<SelectGroup<PickerOption<ResourceKey>>>>;

pub(super) type RunItemPicker = SelectState<SearchableVec<PickerOption<Option<ResourceKey>>>>;

pub(super) type SnapshotPicker = SelectState<SearchableVec<PickerOption<usize>>>;

impl FabricStudioView {
    pub(super) fn sync_account_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.accounts_dirty) {
            return;
        }
        let names: Vec<String> = self
            .live
            .as_ref()
            .map(|l| {
                l.accounts
                    .iter()
                    .map(|a| a.username.clone().unwrap_or_else(|| a.account_id.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let chosen = self.selected_account.filter(|&ix| ix < names.len());
        self.account_select.update(cx, |st, cx| {
            st.set_items(names, window, cx);
            st.set_selected_index(chosen.map(gpui_component::IndexPath::new), window, cx);
        });
        self.selected_account = chosen;
    }

    /// Refills the header pickers when the inventory or run history changed
    /// and keeps their shown value on the current selection.
    pub(super) fn sync_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Definition offers only items whose definition can be read; the
        // other item-bound sections list every item.
        let definition_only = self.state.section == Section::Definition;
        let sig = (self.generation, self.state.inv_rev, definition_only);
        let refill = self.item_picker_sig != Some(sig);
        if refill {
            self.item_picker_sig = Some(sig);
            let groups: Vec<SelectGroup<PickerOption<ResourceKey>>> = if definition_only {
                self.state
                    .definition_picker_groups()
                    .into_iter()
                    .map(|(ws, items)| {
                        SelectGroup::new(workspace_title(ws)).items(items.into_iter().map(
                            |(i, missing)| {
                                PickerOption {
                                    value: i.key.clone(),
                                    title: i.display_name.clone().into(),
                                    detail: if missing {
                                        tf(
                                            "fabric_studio.definition.picker_no_sample_detail",
                                            &[("type", item_type_label(&i.item_type).as_str())],
                                        )
                                    } else {
                                        item_type_label(&i.item_type)
                                    }
                                    .into(),
                                    glyph: Some(item_icon(&i.item_type)),
                                }
                            },
                        ))
                    })
                    .collect()
            } else {
                self.state
                    .inventory
                    .ready()
                    .map(|inv| {
                        inv.workspaces
                            .iter()
                            .filter_map(|ws| {
                                let mut items: Vec<&Item> = inv.items_in(&ws.id).collect();
                                if items.is_empty() {
                                    return None;
                                }
                                items.sort_by_cached_key(|i| i.display_name.to_lowercase());
                                Some(SelectGroup::new(workspace_title(ws)).items(
                                    items.into_iter().map(|i| PickerOption {
                                        value: i.key.clone(),
                                        title: i.display_name.clone().into(),
                                        detail: item_type_label(&i.item_type).into(),
                                        glyph: Some(item_icon(&i.item_type)),
                                    }),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            self.item_picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(groups), window, cx)
            });
        }
        let want = self.state.selected.clone();
        if refill || self.item_picker_value != want {
            self.item_picker.update(cx, |st, cx| match &want {
                Some(key) => st.set_selected_value(key, window, cx),
                None => st.set_selected_index(None, window, cx),
            });
            self.item_picker_value = want;
        }

        // The runs on show are worked out once per change, not per frame;
        // the filter's items come from the same pass.
        let mut runs = self.runs_cache();
        if self
            .state
            .run_item
            .as_ref()
            .is_some_and(|k| !runs.items.contains(k))
        {
            self.state.run_item = None;
            runs = self.runs_cache();
        }
        if self.run_item_sig != Some(runs.serial) {
            let inv = self.state.inventory.ready();
            let multi_ws = runs
                .items
                .iter()
                .map(|k| k.workspace_id.as_str())
                .collect::<BTreeSet<_>>()
                .len()
                > 1;
            let mut options = vec![PickerOption {
                value: None,
                title: t("fabric_studio.runs.all_items").into(),
                detail: SharedString::default(),
                glyph: None,
            }];
            options.extend(runs.items.iter().map(|key| {
                let item = self.state.item(key);
                let detail = if multi_ws {
                    inv.and_then(|i| i.workspace(&key.workspace_id))
                        .map(workspace_title)
                        .unwrap_or_default()
                } else {
                    item.map(|i| item_type_label(&i.item_type))
                        .unwrap_or_default()
                };
                PickerOption {
                    value: Some(key.clone()),
                    title: item
                        .map(|i| i.display_name.clone())
                        .unwrap_or_else(|| key.item_id.clone())
                        .into(),
                    detail: detail.into(),
                    glyph: item.map(|i| item_icon(&i.item_type)),
                }
            }));
            self.run_item_picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(options), window, cx)
            });
            self.run_item_sig = Some(runs.serial);
        }
        let want = self.state.run_item.clone();
        if self.run_item_picker.read(cx).selected_value() != Some(&want) {
            self.run_item_picker
                .update(cx, |st, cx| st.set_selected_value(&want, window, cx));
        }

        let sig = (self.generation, self.state.snap_rev);
        if self.snap_sig != Some(sig) {
            let options: Vec<PickerOption<usize>> = self
                .state
                .snapshots
                .iter()
                .enumerate()
                .map(|(ix, snap)| PickerOption {
                    value: ix,
                    title: self.snapshot_label(snap).into(),
                    detail: format!("{} · {}", snap.workspace_name, utc(snap.captured_at)).into(),
                    glyph: None,
                })
                .collect();
            for picker in [&self.snap_before, &self.snap_after] {
                picker.update(cx, |st, cx| {
                    st.set_items(SearchableVec::new(options.clone()), window, cx)
                });
            }
            self.snap_sig = Some(sig);
        }
        for (picker, want) in [
            (self.snap_before.clone(), self.state.before),
            (self.snap_after.clone(), self.state.after),
        ] {
            if picker.read(cx).selected_value().copied() != want {
                picker.update(cx, |st, cx| match want {
                    Some(ix) => st.set_selected_value(&ix, window, cx),
                    None => st.set_selected_index(None, window, cx),
                });
            }
        }

        let tables = self.state.drift.ready().map_or(0, |t| t.len());
        let sig = (self.generation, self.state.drift_rev);
        if self.drift_sig != Some(sig) {
            let options: Vec<PickerOption<usize>> = self
                .state
                .drift
                .ready()
                .map(|targets| {
                    // Tables that drift first, each with its difference count.
                    state::drift_select_order(targets)
                        .into_iter()
                        .map(|ix| {
                            let tg = &targets[ix];
                            PickerOption {
                                value: ix,
                                title: tg.report.table.clone().into(),
                                detail: drift_picker_detail(
                                    &self.item_name(&tg.lakehouse),
                                    tg.report.difference_count(),
                                )
                                .into(),
                                glyph: None,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.drift_picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(options), window, cx)
            });
            self.drift_sig = Some(sig);
        }
        let want = (tables > 0).then_some(self.state.selected_table);
        if self.drift_picker.read(cx).selected_value().copied() != want {
            self.drift_picker.update(cx, |st, cx| match want {
                Some(ix) => st.set_selected_value(&ix, window, cx),
                None => st.set_selected_index(None, window, cx),
            });
        }
    }
}
