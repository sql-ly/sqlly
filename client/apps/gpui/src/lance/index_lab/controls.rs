//! Keeps the Index Autopsy's inputs and selects in step with its form.

use super::*;

impl IndexLabView {
    pub(super) fn rebuild_lane_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lanes: Vec<String> = self.form.lanes.iter().map(|lane| lane.id.clone()).collect();
        if self
            .lane_inputs
            .iter()
            .map(|inputs| inputs.id.as_str())
            .eq(lanes.iter().map(String::as_str))
        {
            return;
        }
        self.lane_inputs.clear();
        for lane in self.form.lanes.iter() {
            let default_name = lane.id.clone();
            let name = cx.new(|cx| {
                let placeholder =
                    crate::localization::input_placeholder_with(window, cx, move || {
                        super::text::configuration_label(&default_name)
                    });
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(&lane.name)
            });
            let nprobes = text_input(cx, window, &lane.nprobes);
            let refine = text_input(cx, window, &lane.refine_factor);
            let ef = text_input(cx, window, &lane.ef);
            self.lane_inputs.push(LaneInputs {
                id: lane.id.clone(),
                name: name.clone(),
                nprobes: nprobes.clone(),
                refine: refine.clone(),
                ef: ef.clone(),
            });
            let name_id = lane.id.clone();
            self._subscriptions.push(change_subscription(
                &name,
                window,
                cx,
                move |this, value, _cx| {
                    if let Some(lane) = this.form.lanes.iter_mut().find(|lane| lane.id == name_id) {
                        lane.name = value.to_owned();
                    }
                    this.validation = None;
                    // The next run takes the new name. Finished results stay:
                    // a name does not change what was measured.
                    this.prepared = None;
                },
            ));
            let nprobes_id = lane.id.clone();
            self._subscriptions.push(change_subscription(
                &nprobes,
                window,
                cx,
                move |this, value, _cx| {
                    if let Some(lane) = this
                        .form
                        .lanes
                        .iter_mut()
                        .find(|lane| lane.id == nprobes_id)
                    {
                        lane.nprobes = value.to_owned();
                    }
                    this.validation = None;
                    this.invalidate_prepared();
                },
            ));
            let refine_id = lane.id.clone();
            self._subscriptions.push(change_subscription(
                &refine,
                window,
                cx,
                move |this, value, _cx| {
                    if let Some(lane) = this.form.lanes.iter_mut().find(|lane| lane.id == refine_id)
                    {
                        lane.refine_factor = value.to_owned();
                    }
                    this.validation = None;
                    this.invalidate_prepared();
                },
            ));
            let ef_id = lane.id.clone();
            self._subscriptions.push(change_subscription(
                &ef,
                window,
                cx,
                move |this, value, _cx| {
                    if let Some(lane) = this.form.lanes.iter_mut().find(|lane| lane.id == ef_id) {
                        lane.ef = value.to_owned();
                    }
                    this.validation = None;
                    this.invalidate_prepared();
                },
            ));
        }
    }

    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.syncing_controls = true;
        let vectors = self
            .schema
            .as_ref()
            .map(|schema| {
                schema
                    .vector_columns
                    .iter()
                    .map(|column| {
                        format!(
                            "{} ({})",
                            column.path,
                            crate::localization::format(
                                "lance.index_lab.dimensions_suffix",
                                &[("dimensions", &column.dimensions.to_string())],
                            )
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let vector_index = self.form.vector_column.as_ref().and_then(|selected| {
            self.schema
                .as_ref()?
                .vector_columns
                .iter()
                .position(|column| &column.path == selected)
        });
        self.vector_select.update(cx, |select, cx| {
            select.set_items(vectors, window, cx);
            select.set_selected_index(vector_index.map(IndexPath::new), window, cx);
        });
        let ids = self
            .schema
            .as_ref()
            .map(|schema| schema.id_columns.clone())
            .unwrap_or_default();
        let id_index = self
            .form
            .id_column
            .as_ref()
            .and_then(|selected| ids.iter().position(|id| id == selected));
        self.id_select.update(cx, |select, cx| {
            select.set_items(ids, window, cx);
            select.set_selected_index(id_index.map(IndexPath::new), window, cx);
        });
        // The select shows the same names as the grids ("Current index",
        // not "ann_current"); its handler maps the picked index back to an id.
        let configuration_index = self.selected_configuration.as_ref().and_then(|selected| {
            self.configuration_rows
                .iter()
                .position(|row| &row.id == selected)
        });
        let configurations = self
            .configuration_rows
            .iter()
            .map(|row| super::text::configuration_label(&row.id))
            .collect::<Vec<_>>();
        self.configuration_select.update(cx, |select, cx| {
            select.set_items(configurations, window, cx);
            select.set_selected_index(configuration_index.map(IndexPath::new), window, cx);
        });
        let queries = self
            .query_rows
            .iter()
            .map(|row| row.query_id.clone())
            .collect::<Vec<_>>();
        let query_index = self
            .selected_query
            .as_ref()
            .and_then(|selected| queries.iter().position(|id| id == selected));
        self.query_select.update(cx, |select, cx| {
            select.set_items(queries, window, cx);
            select.set_selected_index(query_index.map(IndexPath::new), window, cx);
        });
        let objective_kind = objective_index(self.objective_form.kind);
        self.objective_select.update(cx, |select, cx| {
            select.set_items(objective_items(), window, cx);
            select.set_selected_index(Some(IndexPath::new(objective_kind)), window, cx);
        });
        self.rehearsal_metric_select.update(cx, |select, cx| {
            select.set_selected_index(
                Some(IndexPath::new(metric_index(self.rehearsal_form.metric))),
                window,
                cx,
            );
        });
        let apply_preview = self
            .apply_review
            .as_ref()
            .map(|review| review.preview.preview_id);
        if self.synced_apply_preview != apply_preview {
            self.synced_apply_preview = apply_preview;
            let confirmation = self
                .apply_review
                .as_ref()
                .map(|review| review.typed_confirmation.clone())
                .unwrap_or_default();
            self.apply_hash_input.update(cx, |input, cx| {
                input.set_value(confirmation, window, cx);
            });
        }
        let workspace = self.workspace.clone();
        let current = self.workspace_input.read(cx).value().to_string();
        if current != workspace {
            self.workspace_input.update(cx, |input, cx| {
                input.set_value(workspace, window, cx);
            });
        }
        self.syncing_controls = false;
        self.controls_dirty = false;
    }
}

pub(super) fn text_input(
    cx: &mut Context<IndexLabView>,
    window: &mut Window,
    value: &str,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).default_value(value))
}

pub(super) fn select_subscription(
    select: &Entity<SelectState<Vec<String>>>,
    window: &mut Window,
    cx: &mut Context<IndexLabView>,
    apply: impl Fn(&mut IndexLabView, usize, &mut Context<IndexLabView>) + 'static,
) -> Subscription {
    cx.subscribe_in(
        select,
        window,
        move |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
            if this.syncing_controls || !matches!(event, SelectEvent::Confirm(Some(_))) {
                return;
            }
            let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                return;
            };
            apply(this, index, cx);
            cx.notify();
        },
    )
}

pub(super) fn change_subscription(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut Context<IndexLabView>,
    apply: impl Fn(&mut IndexLabView, &str, &mut Context<IndexLabView>) + 'static,
) -> Subscription {
    cx.subscribe_in(
        input,
        window,
        move |this, input, event: &InputEvent, _window, cx| match event {
            InputEvent::Change if !this.syncing_controls => {
                let value = input.read(cx).value().to_string();
                apply(this, &value, cx);
                cx.notify();
            }
            _ => {}
        },
    )
}
