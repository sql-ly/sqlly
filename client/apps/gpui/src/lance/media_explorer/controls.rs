//! Inputs and selects for the Media Explorer form, kept in step with it.

use super::*;

impl MediaExplorerView {
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.syncing_controls = true;
        let schema = self.schema.as_ref();
        let sources = schema.map(source_candidates).unwrap_or_default();
        let source_index = self
            .form
            .source_column
            .as_deref()
            .and_then(|selected| sources.iter().position(|source| *source == selected));
        let sources = sources.into_iter().map(ToOwned::to_owned).collect();
        sync_select(&self.source_select, sources, source_index, window, cx);
        let ids = schema
            .map(|schema| schema.id_columns.clone())
            .unwrap_or_default();
        let id_index = self
            .form
            .id_column
            .as_deref()
            .and_then(|selected| ids.iter().position(|id| id == selected));
        sync_select(&self.id_select, ids, id_index, window, cx);
        sync_select(
            &self.kind_select,
            vec![
                text("lance.media.source_inline"),
                text("lance.media.source_scoped"),
            ],
            Some(
                if self.form.source_kind == MediaSourceKind::InlineBinaryColumn {
                    0
                } else {
                    1
                },
            ),
            window,
            cx,
        );
        let vectors: Vec<String> = schema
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
        let vector_index =
            self.form
                .vector_column
                .as_deref()
                .zip(schema)
                .and_then(|(selected, schema)| {
                    schema
                        .vector_columns
                        .iter()
                        .position(|column| column.path == selected)
                });
        sync_select(
            &self.vector_select,
            std::iter::once(text("lance.media.no_vector"))
                .chain(vectors)
                .collect(),
            vector_index.map(|index| index + 1).or(Some(0)),
            window,
            cx,
        );
        let labels = schema
            .map(|schema| self.label_options_for(schema))
            .unwrap_or_default();
        for (select, selected) in [
            (&self.label_select, self.form.label_column.as_deref()),
            (
                &self.expected_select,
                self.form.expected_label_column.as_deref(),
            ),
        ] {
            let index = selected
                .and_then(|selected| labels.iter().position(|label| label == selected))
                .map(|index| index + 1)
                .unwrap_or(0);
            sync_select(
                select,
                std::iter::once(text("lance.media.no_label"))
                    .chain(labels.clone())
                    .collect(),
                Some(index),
                window,
                cx,
            );
        }
        sync_select(
            &self.metric_select,
            vec![
                text("lance.media.metric_l2"),
                text("lance.media.metric_cosine"),
                text("lance.media.metric_dot"),
            ],
            Some(metric_index(self.form.metric)),
            window,
            cx,
        );
        let filter_items = [
            text("lance.media.filter_all"),
            text("lance.media.filter_needs_review"),
            text("lance.media.filter_label_mismatch"),
            text("lance.media.filter_duplicates"),
            text("lance.media.filter_blocked_or_corrupt"),
        ]
        .into_iter()
        .chain(self.label_values.iter().map(|label| option_label(label)))
        .collect::<Vec<_>>();
        sync_select(
            &self.filter_select,
            filter_items,
            Some(self.filter.option_index(&self.label_values)),
            window,
            cx,
        );
        let approved_root = self.form.approved_root.clone().unwrap_or_default();
        self.approved_root_input.update(cx, |input, cx| {
            input.set_value(approved_root, window, cx);
        });
        let limit = self.form.limit.clone();
        self.limit_input
            .update(cx, |input, cx| input.set_value(limit, window, cx));
        let offset = self.form.offset.clone();
        self.offset_input
            .update(cx, |input, cx| input.set_value(offset, window, cx));
        let top_k = self.form.top_k.clone();
        self.top_k_input
            .update(cx, |input, cx| input.set_value(top_k, window, cx));
        let threshold = self.form.near_duplicate_threshold.clone();
        self.threshold_input.update(cx, |input, cx| {
            input.set_value(threshold, window, cx);
        });
        self.sync_extra_controls(window, cx);
        self.sync_label_controls(window, cx);
        self.syncing_controls = false;
        self.controls_dirty = false;
    }
}

pub(super) fn text_input(
    cx: &mut Context<MediaExplorerView>,
    window: &mut Window,
    value: &str,
    placeholder: Option<&'static str>,
) -> Entity<InputState> {
    cx.new(|cx| {
        let input = InputState::new(window, cx).default_value(value);
        match placeholder {
            Some(key) => input.placeholder(crate::localization::input_placeholder(window, cx, key)),
            None => input,
        }
    })
}

pub(super) fn select_subscription(
    select: &Entity<SelectState<Vec<String>>>,
    window: &mut Window,
    cx: &mut Context<MediaExplorerView>,
    apply: impl Fn(&mut MediaExplorerView, usize, &mut Context<MediaExplorerView>) + 'static,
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
            // The message described the form before this choice.
            this.validation = None;
            cx.notify();
        },
    )
}

pub(super) fn change_subscription(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut Context<MediaExplorerView>,
    apply: impl Fn(&mut MediaExplorerView, &str, &mut Context<MediaExplorerView>) + 'static,
) -> Subscription {
    cx.subscribe_in(
        input,
        window,
        move |this, input, event: &InputEvent, _window, cx| match event {
            InputEvent::Change if !this.syncing_controls => {
                let value = input.read(cx).value().to_string();
                apply(this, &value, cx);
                this.validation = None;
                cx.notify();
            }
            _ => {}
        },
    )
}

pub(super) fn sync_select(
    select: &Entity<SelectState<Vec<String>>>,
    items: Vec<String>,
    index: Option<usize>,
    window: &mut Window,
    cx: &mut Context<MediaExplorerView>,
) {
    select.update(cx, |select, cx| {
        select.set_items(items, window, cx);
        select.set_selected_index(index.map(IndexPath::new), window, cx);
    });
}
