//! Query-tab inputs that diagnose a text or row query directly: the query is
//! first turned into a vector (by the configured provider, or from a stored
//! row), then frozen as the raw vector every later check replays.

use super::*;
use crate::lance::query_input_model::{EmbedderKind, QueryInputMode};
use crate::lance::query_input_ui::{embedder_labels, embedder_panel, query_mode_labels};

pub(super) struct SourceControls {
    mode_select: Entity<SelectState<Vec<String>>>,
    text_input: Entity<InputState>,
    record_input: Entity<InputState>,
    embedder_select: Entity<SelectState<Vec<String>>>,
    embedder_model_input: Entity<InputState>,
}

/// Mode options: the pasted vector first, then the shared text/row modes.
fn mode_labels() -> Vec<String> {
    let mut labels = vec![crate::localization::text("lance.detective.query_mode_raw")];
    labels.extend(query_mode_labels());
    labels
}

fn mode_at(index: usize) -> Option<Option<QueryInputMode>> {
    match index {
        0 => Some(None),
        index => QueryInputMode::from_index(index - 1).map(Some),
    }
}

impl SourceControls {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<RetrievalDetectiveView>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Self {
        let mode_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, mode_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let text_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.detective.query_text_placeholder",
            ))
        });
        let record_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.detective.source_record_placeholder",
            ))
        });
        let embedder_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, embedder_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let embedder_model_input = cx.new(|cx| InputState::new(window, cx));
        subscriptions.push(select_subscription(
            &mode_select,
            window,
            cx,
            |this, index| {
                if let Some(mode) = mode_at(index) {
                    this.form.query_mode = mode;
                    this.invalidate_query_without_notify();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &embedder_select,
            window,
            cx,
            |this, index| {
                let Some(kind) = EmbedderKind::from_index(index) else {
                    return;
                };
                this.form.embedder.kind = kind;
                // Pre-fill the frozen model so the common case matches.
                if kind != EmbedderKind::None && this.form.embedder.model_name.trim().is_empty() {
                    this.form.embedder.model_name =
                        this.form.template.model.provider_model_id.clone();
                    this.controls_dirty = true;
                }
                this.validation = None;
            },
        ));
        for (input, field) in [
            (&text_input, 0),
            (&record_input, 1),
            (&embedder_model_input, 2),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change if !this.syncing_controls => {
                        let value = input.read(cx).value().to_string();
                        match field {
                            0 => this.form.query_text = value,
                            1 => this.form.query_record_id = value,
                            _ => this.form.embedder.model_name = value,
                        }
                        this.invalidate_query(cx);
                    }
                    InputEvent::PressEnter { .. } if field < 2 => this.run_search(cx),
                    _ => {}
                },
            ));
        }
        Self {
            mode_select,
            text_input,
            record_input,
            embedder_select,
            embedder_model_input,
        }
    }
}

impl RetrievalDetectiveView {
    pub(super) fn sync_source_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = match self.form.query_mode {
            None => 0,
            Some(QueryInputMode::TextToVector) => 1,
            Some(QueryInputMode::SimilarToRow) => 2,
        };
        let controls = &self.source_controls;
        controls.mode_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(mode)), window, cx);
        });
        let kind = self.form.embedder.kind.index();
        controls.embedder_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(kind)), window, cx);
        });
        for (input, value) in [
            (&controls.text_input, self.form.query_text.clone()),
            (&controls.record_input, self.form.query_record_id.clone()),
            (
                &controls.embedder_model_input,
                self.form.embedder.model_name.clone(),
            ),
        ] {
            input.update(cx, |input, cx| {
                if input.value() != value.as_str() {
                    input.set_value(value, window, cx);
                }
            });
        }
    }

    /// Mode selector plus the inputs of the chosen mode. A pasted vector
    /// needs nothing more; text adds the shared provider panel.
    pub(super) fn render_source(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mode_field = field(
            "lance.detective.query_mode_label",
            Select::new(&self.source_controls.mode_select)
                .w(px(Theme::scaled(190.0)))
                .into_any_element(),
        );
        let mut output = Vec::new();
        match self.form.query_mode {
            None => output.push(mode_field),
            Some(QueryInputMode::TextToVector) => {
                output.push(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_end()
                        .gap(px(Theme::scaled(8.0)))
                        .child(mode_field)
                        .child(field(
                            "lance.detective.query_text_label",
                            Input::new(&self.source_controls.text_input)
                                .w(px(Theme::scaled(360.0)))
                                .into_any_element(),
                        ))
                        .into_any_element(),
                );
                output.extend(embedder_panel(
                    &self.source_controls.embedder_select,
                    &self.source_controls.embedder_model_input,
                    &self.form.embedder,
                    Some(&self.form.template.model),
                    true,
                    "detective-network-opt-in",
                    cx.listener(|this, checked: &bool, _, cx| {
                        this.form.embedder.network_opt_in = *checked;
                        this.invalidate_query(cx);
                    }),
                ));
            }
            Some(QueryInputMode::SimilarToRow) => {
                output.push(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_end()
                        .gap(px(Theme::scaled(8.0)))
                        .child(mode_field)
                        .child(field(
                            "lance.detective.source_record_label",
                            Input::new(&self.source_controls.record_input)
                                .w(px(Theme::scaled(200.0)))
                                .into_any_element(),
                        ))
                        .into_any_element(),
                );
                output.push(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text("lance.detective.source_row_note"))
                        .into_any_element(),
                );
            }
        }
        if let Some(evidence) = &self.query_evidence {
            output.push(
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "lance.detective.query_evidence",
                        &[("evidence", &readable_inline(evidence))],
                    ))
                    .into_any_element(),
            );
        }
        output
    }
}
