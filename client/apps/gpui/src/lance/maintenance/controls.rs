//! The panel's selects and inputs: construction, change subscriptions and
//! syncing them back from the form state.

use gpui::{AppContext as _, Context, Entity, Subscription, Window};
use gpui_component::IndexPath;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{SelectEvent, SelectState};
use sqlly_lance::DistanceMetric;

use super::cleanup_model::{CleanupForm, RetentionMode};
use super::maintenance_model::{
    FtsBaseTokenizer, FtsLanguage, IndexTypeDraft, MaintenanceAction, MaintenanceForm,
};
use super::{Controls, LanceMaintenanceView};

type View = LanceMaintenanceView;
type Select = Entity<SelectState<Vec<String>>>;

fn select(cx: &mut Context<View>, window: &mut Window) -> Select {
    cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx))
}

fn text_input(cx: &mut Context<View>, window: &mut Window, value: &str) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).default_value(value))
}

fn on_select(
    select: &Select,
    window: &mut Window,
    cx: &mut Context<View>,
    apply: impl Fn(&mut View, usize) + 'static,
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
            apply(this, index);
            cx.notify();
        },
    )
}

fn on_change(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut Context<View>,
    apply: impl Fn(&mut View, &str) + 'static,
) -> Subscription {
    cx.subscribe_in(
        input,
        window,
        move |this, input, event: &InputEvent, _window, cx| {
            if matches!(event, InputEvent::Change) && !this.syncing_controls {
                let value = input.read(cx).value().to_string();
                apply(this, &value);
                cx.notify();
            }
        },
    )
}

pub(super) fn build(
    form: &MaintenanceForm,
    cleanup: &CleanupForm,
    window: &mut Window,
    cx: &mut Context<View>,
) -> (Controls, Vec<Subscription>) {
    let controls = Controls {
        action_select: select(cx, window),
        index_type_select: select(cx, window),
        column_select: select(cx, window),
        metric_select: select(cx, window),
        fts_language_select: select(cx, window),
        fts_tokenizer_select: select(cx, window),
        existing_index_select: select(cx, window),
        optimize_scope_select: select(cx, window),
        cleanup_mode_select: select(cx, window),
        partitions_input: text_input(cx, window, &form.num_partitions),
        index_name_input: text_input(cx, window, &form.index_name),
        hash_input: text_input(cx, window, ""),
        cleanup_value_input: text_input(cx, window, &cleanup.value),
        cleanup_name_input: text_input(cx, window, ""),
    };
    let subscriptions = vec![
        on_select(&controls.action_select, window, cx, |this, index| {
            if let Some(action) = MaintenanceAction::available(&this.support)
                .get(index)
                .copied()
                && action != this.form.action
            {
                this.form.action = action;
                this.drop_review();
                this.controls_dirty = true;
            }
        }),
        on_select(&controls.index_type_select, window, cx, |this, index| {
            if let Some(index_type) = IndexTypeDraft::at(index)
                && index_type != this.form.index_type
            {
                this.form.set_index_type(index_type, this.schema.as_ref());
                this.drop_review();
                this.controls_dirty = true;
            }
        }),
        on_select(&controls.column_select, window, cx, |this, index| {
            let selected = this.schema.as_ref().and_then(|schema| {
                this.form
                    .column_candidates(schema)
                    .get(index)
                    .map(|column| (*column).to_owned())
            });
            if let Some(selected) = selected
                && this.form.column.as_ref() != Some(&selected)
            {
                this.form.column = Some(selected);
                this.drop_review();
            }
        }),
        on_select(&controls.metric_select, window, cx, |this, index| {
            if let Some(metric) = maintenance_metric_at(index)
                && metric != this.form.metric
            {
                this.form.metric = metric;
                this.drop_review();
            }
        }),
        on_select(&controls.fts_language_select, window, cx, |this, index| {
            if let Some(language) = FtsLanguage::at(index)
                && language != this.form.fts.language
            {
                this.form.fts.language = language;
                this.drop_review();
            }
        }),
        on_select(&controls.fts_tokenizer_select, window, cx, |this, index| {
            if let Some(tokenizer) = FtsBaseTokenizer::at(index)
                && tokenizer != this.form.fts.base_tokenizer
            {
                this.form.fts.base_tokenizer = tokenizer;
                this.drop_review();
            }
        }),
        on_select(
            &controls.existing_index_select,
            window,
            cx,
            |this, index| {
                let selected = this.indexes.get(index).map(|index| index.name.clone());
                if let Some(selected) = selected
                    && this.form.existing_index.as_ref() != Some(&selected)
                {
                    this.form.existing_index = Some(selected);
                    this.drop_review();
                }
            },
        ),
        on_select(
            &controls.optimize_scope_select,
            window,
            cx,
            |this, index| {
                let names = MaintenanceForm::index_names(&this.indexes);
                this.form.select_optimize_scope(index, &names);
                this.drop_review();
            },
        ),
        on_select(&controls.cleanup_mode_select, window, cx, |this, index| {
            if let Some(mode) = RetentionMode::at(index)
                && mode != this.cleanup_form.mode
            {
                this.cleanup_form.set_mode(mode);
                this.drop_cleanup_review();
                this.controls_dirty = true;
            }
        }),
        on_change(&controls.partitions_input, window, cx, |this, value| {
            this.form.num_partitions = value.to_owned();
            this.drop_review();
        }),
        on_change(&controls.index_name_input, window, cx, |this, value| {
            this.form.index_name = value.to_owned();
            this.drop_review();
        }),
        on_change(&controls.hash_input, window, cx, |this, value| {
            if let Some(review) = this.review.as_mut() {
                review.typed_confirmation = value.to_owned();
            }
        }),
        on_change(&controls.cleanup_value_input, window, cx, |this, value| {
            this.cleanup_form.value = value.to_owned();
            this.drop_cleanup_review();
        }),
        on_change(&controls.cleanup_name_input, window, cx, |this, value| {
            if let Some(review) = this.cleanup_review.as_mut() {
                review.typed_table_name = value.to_owned();
            }
            this.cleanup_validation = None;
        }),
    ];
    (controls, subscriptions)
}

impl LanceMaintenanceView {
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.syncing_controls = true;
        let controls = &self.controls;
        let mut set = |select: &Select, items: Vec<String>, selected: Option<usize>| {
            select.update(cx, |select, cx| {
                select.set_items(items, window, cx);
                select.set_selected_index(selected.map(IndexPath::new), window, cx);
            });
        };
        let available = MaintenanceAction::available(&self.support);
        let actions = available
            .iter()
            .map(|action| crate::localization::text(action.key()))
            .collect();
        let action_index = available
            .iter()
            .position(|action| *action == self.form.action);
        set(&controls.action_select, actions, action_index);
        let types = IndexTypeDraft::ALL
            .iter()
            .map(|index_type| crate::localization::text(index_type.key()))
            .collect();
        set(
            &controls.index_type_select,
            types,
            Some(self.form.index_type.index()),
        );
        let columns = self
            .schema
            .as_ref()
            .map(|schema| self.form.column_candidates(schema))
            .unwrap_or_default()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let column_index = self
            .form
            .column
            .as_ref()
            .and_then(|selected| columns.iter().position(|column| column == selected));
        set(&controls.column_select, columns, column_index);
        let metrics = METRICS
            .iter()
            .map(|metric| crate::localization::text(metric_key(*metric)))
            .collect();
        set(
            &controls.metric_select,
            metrics,
            Some(maintenance_metric_index(self.form.metric)),
        );
        let fts_languages = FtsLanguage::ALL
            .iter()
            .map(|language| crate::localization::text(language.key()))
            .collect();
        set(
            &controls.fts_language_select,
            fts_languages,
            Some(self.form.fts.language.index()),
        );
        let fts_tokenizers = FtsBaseTokenizer::ALL
            .iter()
            .map(|tokenizer| crate::localization::text(tokenizer.key()))
            .collect();
        set(
            &controls.fts_tokenizer_select,
            fts_tokenizers,
            Some(self.form.fts.base_tokenizer.index()),
        );
        let index_names = MaintenanceForm::index_names(&self.indexes);
        let index_selected = self
            .form
            .existing_index
            .as_ref()
            .and_then(|selected| index_names.iter().position(|name| name == selected));
        let scope_index = self.form.optimize_scope_index(&index_names);
        let mut scopes = vec![crate::localization::text(
            "lance.maintenance.optimize_scope_all",
        )];
        scopes.extend(index_names.iter().cloned());
        set(&controls.existing_index_select, index_names, index_selected);
        set(&controls.optimize_scope_select, scopes, Some(scope_index));
        let modes = RetentionMode::ALL
            .iter()
            .map(|mode| crate::localization::text(mode.key()))
            .collect();
        set(
            &controls.cleanup_mode_select,
            modes,
            Some(self.cleanup_form.mode.index()),
        );
        let typed_hash = self
            .review
            .as_ref()
            .map(|review| review.typed_confirmation.clone())
            .unwrap_or_default();
        let typed_name = self
            .cleanup_review
            .as_ref()
            .map(|review| review.typed_table_name.clone())
            .unwrap_or_default();
        for (input, value) in [
            (&controls.partitions_input, self.form.num_partitions.clone()),
            (&controls.index_name_input, self.form.index_name.clone()),
            (&controls.hash_input, typed_hash),
            (
                &controls.cleanup_value_input,
                self.cleanup_form.value.clone(),
            ),
            (&controls.cleanup_name_input, typed_name),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        self.syncing_controls = false;
        self.controls_dirty = false;
    }
}

const METRICS: [DistanceMetric; 4] = [
    DistanceMetric::L2,
    DistanceMetric::Cosine,
    DistanceMetric::Dot,
    DistanceMetric::Hamming,
];

fn maintenance_metric_at(index: usize) -> Option<DistanceMetric> {
    METRICS.get(index).copied()
}

fn maintenance_metric_index(metric: DistanceMetric) -> usize {
    METRICS
        .iter()
        .position(|&candidate| candidate == metric)
        .unwrap_or(0)
}

pub(super) fn metric_key(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::L2 => "lance.maintenance.metric_l2",
        DistanceMetric::Cosine => "lance.maintenance.metric_cosine",
        DistanceMetric::Dot => "lance.maintenance.metric_dot",
        DistanceMetric::Hamming => "lance.maintenance.metric_hamming",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_options_round_trip() {
        for metric in METRICS {
            assert_eq!(
                maintenance_metric_at(maintenance_metric_index(metric)),
                Some(metric)
            );
        }
        assert_eq!(maintenance_metric_at(4), None);
    }

    #[test]
    fn action_type_and_mode_keys_are_distinct() {
        let actions = MaintenanceAction::ALL.map(MaintenanceAction::key);
        let types = IndexTypeDraft::ALL.map(IndexTypeDraft::key);
        let helps = IndexTypeDraft::ALL.map(IndexTypeDraft::help_key);
        let modes = RetentionMode::ALL.map(RetentionMode::key);
        for set in [
            actions.as_slice(),
            types.as_slice(),
            helps.as_slice(),
            modes.as_slice(),
        ] {
            for (index, key) in set.iter().enumerate() {
                assert!(!set[..index].contains(key), "{key} is not unique");
            }
        }
    }

    #[test]
    fn index_names_follow_the_index_list() {
        assert!(MaintenanceForm::index_names(&[]).is_empty());
        let mut form = MaintenanceForm {
            existing_index: Some("gone".into()),
            ..MaintenanceForm::default()
        };
        form.set_indexes(&[]);
        assert_eq!(form.existing_index, None);
    }
}
