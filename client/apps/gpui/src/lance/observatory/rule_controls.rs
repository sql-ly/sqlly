//! Inputs for the rule editor and the repair policy, kept in step with the
//! drafts in `rules_model`.

use sqlly_services::embedding_lab::AnomalyClass;

use super::rule_grids::rule_kind_key;
use super::rules_model::{RuleKind, anomaly_class_key};
use super::*;

pub(super) struct RuleControls {
    pub kind_select: Entity<SelectState<Vec<String>>>,
    pub class_select: Entity<SelectState<Vec<String>>>,
    pub value_input: Entity<InputState>,
    pub maximum_input: Entity<InputState>,
    pub label_input: Entity<InputState>,
    pub description_input: Entity<InputState>,
    pub repair_max_input: Entity<InputState>,
}

fn kind_items() -> Vec<String> {
    RuleKind::ALL
        .iter()
        .map(|kind| crate::localization::text(rule_kind_key(*kind)).to_string())
        .collect()
}

fn class_items() -> Vec<String> {
    AnomalyClass::ALL
        .iter()
        .map(|class| crate::localization::text(anomaly_class_key(*class)).to_string())
        .collect()
}

impl RuleControls {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<ObservatoryView>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Self {
        let kind_select =
            cx.new(|cx| SelectState::new(kind_items(), Some(IndexPath::new(0)), window, cx));
        let class_select =
            cx.new(|cx| SelectState::new(class_items(), Some(IndexPath::new(0)), window, cx));
        let placeholder =
            |key: &'static str, window: &mut Window, cx: &mut Context<ObservatoryView>| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(crate::localization::input_placeholder(window, cx, key))
                })
            };
        let value_input = placeholder("lance.observatory.rule_value_placeholder", window, cx);
        let maximum_input = placeholder("lance.observatory.rule_maximum_placeholder", window, cx);
        let label_input = placeholder("lance.observatory.rule_label_placeholder", window, cx);
        let description_input =
            placeholder("lance.observatory.rule_description_placeholder", window, cx);
        let repair_max_input = text_input(
            cx,
            window,
            &super::rules_model::RepairDraft::default().max_ids,
        );

        subscriptions.push(select_subscription(
            &kind_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(kind) = RuleKind::ALL.get(index) {
                    this.rule_draft.kind = *kind;
                    this.rule_validation = None;
                }
            },
        ));
        subscriptions.push(select_subscription(
            &class_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(class) = AnomalyClass::ALL.get(index) {
                    this.rule_draft.class = *class;
                    this.rule_validation = None;
                }
            },
        ));
        for (input, apply) in [
            (
                &value_input,
                (|this: &mut ObservatoryView, value: &str| this.rule_draft.value = value.to_owned())
                    as fn(&mut ObservatoryView, &str),
            ),
            (&maximum_input, |this, value| {
                this.rule_draft.maximum = value.to_owned()
            }),
            (&label_input, |this, value| {
                this.rule_draft.label = value.to_owned()
            }),
            (&description_input, |this, value| {
                this.rule_draft.description = value.to_owned()
            }),
        ] {
            subscriptions.push(change_subscription(
                input,
                window,
                cx,
                move |this, value, _cx| {
                    apply(this, value);
                    this.rule_validation = None;
                },
            ));
        }
        subscriptions.push(change_subscription(
            &repair_max_input,
            window,
            cx,
            |this, value, _cx| {
                this.repair_draft.max_ids = value.to_owned();
                this.repair_validation = None;
                this.repair.clear();
                this.review_grid = None;
            },
        ));
        Self {
            kind_select,
            class_select,
            value_input,
            maximum_input,
            label_input,
            description_input,
            repair_max_input,
        }
    }

    /// Re-reads the select labels after a language change.
    pub(super) fn sync(
        &self,
        draft_kind: RuleKind,
        draft_class: AnomalyClass,
        window: &mut Window,
        cx: &mut App,
    ) {
        let kind = RuleKind::ALL.iter().position(|kind| *kind == draft_kind);
        let class = AnomalyClass::ALL
            .iter()
            .position(|class| *class == draft_class);
        for (select, items, index) in [
            (&self.kind_select, kind_items(), kind),
            (&self.class_select, class_items(), class),
        ] {
            select.update(cx, |state, cx| {
                state.set_items(items, window, cx);
                if let Some(index) = index {
                    state.set_selected_index(Some(IndexPath::new(index)), window, cx);
                }
            });
        }
    }
}
