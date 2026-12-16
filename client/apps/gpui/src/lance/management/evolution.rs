//! Schema evolution, keyed merge and the rename check in the Change rows
//! tab. Column changes and merges reuse the preview, one-time approval and
//! commit flow in `mutation.rs`; renaming is only checked against the
//! engine, which reports it as unsupported, and is never committed here.

use crate::lance::view_support::{DisabledWhy as _, reason};
use sqlly_lance::ddl::CatalogIntent;
use sqlly_lance::mutation::MergePreviewCounts;

use super::super::lab_backend::{NativeCatalogBackend, SharedCatalogBackend};
use super::evolution_model::{self, RenameCheck};
use super::*;

/// Controls and state for the schema, merge and rename forms.
pub(super) struct EvolutionControls {
    pub schema_input: Entity<TextareaState>,
    pub merge_keys_input: Entity<InputState>,
    pub new_name_input: Entity<InputState>,
    pub table_name_input: Entity<InputState>,
    pub new_name: String,
    /// The table name typed to confirm a destructive commit.
    pub typed_table_name: String,
    /// Opened on the first rename check.
    pub catalog_backend: Option<SharedCatalogBackend>,
    pub rename_operation: OperationState,
    pub rename: Option<RenameCheck>,
}

/// The labels of the operation picker, in [`MutationFormKind::ALL`] order.
pub(super) fn mutation_kind_labels() -> Vec<String> {
    MutationFormKind::ALL
        .iter()
        .map(|kind| {
            crate::localization::text(match kind {
                MutationFormKind::Update => "lance.management.operation_update",
                MutationFormKind::Append => "lance.management.operation_append",
                MutationFormKind::Delete => "lance.management.operation_delete",
                MutationFormKind::Merge => "lance.management.operation_merge",
                MutationFormKind::AddColumns => "lance.management.operation_add_columns",
                MutationFormKind::DropColumns => "lance.management.operation_drop_columns",
                MutationFormKind::AlterColumns => "lance.management.operation_alter_columns",
                MutationFormKind::RenameTable => "lance.management.operation_rename_table",
            })
        })
        .collect()
}

impl LanceManagementView {
    pub(super) fn evolution_controls(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (EvolutionControls, Vec<Subscription>) {
        let schema_input = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(3, 8).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.management.schema_changes_placeholder",
                ),
            )
        });
        let merge_keys_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.management.merge_keys_placeholder",
            ))
        });
        let new_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.management.rename_new_name_placeholder",
            ))
        });
        let table_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.management.table_name_confirmation_placeholder",
            ))
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &schema_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                        let value = input.read(cx).value().to_string();
                        if this.form.schema_changes != value {
                            this.form.schema_changes = value;
                            this.invalidate_mutation(cx);
                        }
                    }
                },
            ),
            cx.subscribe_in(
                &merge_keys_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                        let value = input.read(cx).value().to_string();
                        if this.form.merge.key_columns != value {
                            this.form.merge.key_columns = value;
                            this.invalidate_mutation(cx);
                        }
                    }
                },
            ),
            cx.subscribe_in(
                &new_name_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.evolution.new_name = input.read(cx).value().to_string();
                        this.evolution.rename_operation.invalidate();
                        this.evolution.rename = None;
                        this.validation = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &table_name_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if this.syncing_inputs {
                        return;
                    }
                    if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                        let value = input.read(cx).value().to_string();
                        if this.evolution.typed_table_name != value {
                            this.evolution.typed_table_name = value;
                            this.validation = None;
                            cx.notify();
                        }
                    }
                },
            ),
        ];
        (
            EvolutionControls {
                schema_input,
                merge_keys_input,
                new_name_input,
                table_name_input,
                new_name: String::new(),
                typed_table_name: String::new(),
                catalog_backend: None,
                rename_operation: OperationState::default(),
                rename: None,
            },
            subscriptions,
        )
    }

    /// Clears the typed table name whenever the hash confirmation is reset,
    /// so a new preview always needs both typed again. Runs before
    /// `sync_controls` consumes the reset flag.
    pub(super) fn sync_evolution_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirmation_reset_pending && !self.evolution.typed_table_name.is_empty() {
            self.evolution.typed_table_name.clear();
            self.syncing_inputs = true;
            self.evolution.table_name_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.syncing_inputs = false;
        }
    }

    /// The typed table-name check for the reviewed operation, when it needs one.
    pub(super) fn table_name_gate(&self) -> Result<(), MutationFormError> {
        let needs_name = self
            .review
            .review()
            .is_some_and(|review| MutationFormKind::requires_table_name(review.ticket.kind));
        if needs_name {
            evolution_model::check_table_name(&self.evolution.typed_table_name, &self.table)
        } else {
            Ok(())
        }
    }

    /// Asks the engine whether the table can be renamed. The engine's own
    /// refusal is shown; nothing is ever committed from this check.
    pub(super) fn check_rename(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.evolution.rename_operation.is_active() {
            return;
        }
        let new_name = match evolution_model::rename_target(&self.evolution.new_name, &self.table) {
            Ok(new_name) => new_name,
            Err(error) => {
                self.validation = Some(PanelValidation::Form(error));
                cx.notify();
                return;
            }
        };
        if let Err(gate) = self.review.preview_gate() {
            self.validation = Some(PanelValidation::Gate(gate));
            cx.notify();
            return;
        }
        let profile = self.profile.clone();
        let backend = self
            .evolution
            .catalog_backend
            .get_or_insert_with(|| Arc::new(NativeCatalogBackend::new(profile)))
            .clone();
        let intent = CatalogIntent::RenameTable {
            table: self.table.clone(),
            new_name,
        };
        self.validation = None;
        self.evolution.rename = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.evolution.rename_operation,
            move |cancellation| async move { backend.preview(intent, cancellation).await },
            |this, generation, result, cx| {
                let settled = match &result {
                    Ok(_) => this.evolution.rename_operation.succeed(generation),
                    Err(error) => this
                        .evolution
                        .rename_operation
                        .fail(generation, lance_error_kind(error)),
                };
                if settled {
                    this.evolution.rename = RenameCheck::from_result(result);
                }
                cx.notify();
            },
        );
    }

    /// The form fields for merge, schema changes and rename.
    pub(super) fn render_evolution_form(
        &self,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let kind = self.form.kind;
        if kind.uses_schema_editor() {
            let hint = match kind {
                MutationFormKind::AddColumns => "lance.management.add_columns_hint",
                MutationFormKind::DropColumns => "lance.management.drop_columns_hint",
                _ => "lance.management.alter_columns_hint",
            };
            return Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(4.0)))
                    .child(field(
                        "lance.management.schema_changes_label",
                        Textarea::new(&self.evolution.schema_input)
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(note_text(hint))
                    .into_any_element(),
            );
        }
        match kind {
            MutationFormKind::Merge => Some(self.render_merge_form(busy, cx)),
            MutationFormKind::RenameTable => Some(self.render_rename_form(cx)),
            _ => None,
        }
    }

    fn render_merge_form(&self, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let merge = &self.form.merge;
        let policy =
            |id: &'static str, label: &'static str, checked: bool, set: fn(&mut Self, bool)| {
                Checkbox::new(id)
                    .label(crate::localization::text(label))
                    .checked(checked)
                    .disabled(busy)
                    .on_click(cx.listener(move |this, value: &bool, _window, cx| {
                        set(this, *value);
                        this.invalidate_mutation(cx);
                    }))
            };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(field(
                "lance.management.merge_keys_label",
                Input::new(&self.evolution.merge_keys_input)
                    .w(px(Theme::scaled(320.0)))
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(policy(
                "lance-merge-update-matched",
                "lance.management.merge_update_matched_checkbox",
                merge.update_matched,
                |this, value| this.form.merge.update_matched = value,
            ))
            .child(policy(
                "lance-merge-insert-unmatched",
                "lance.management.merge_insert_unmatched_checkbox",
                merge.insert_unmatched,
                |this, value| this.form.merge.insert_unmatched = value,
            ))
            .child(policy(
                "lance-merge-keep-first",
                "lance.management.merge_keep_first_checkbox",
                merge.keep_first_duplicate,
                |this, value| this.form.merge.keep_first_duplicate = value,
            ))
            .child(policy(
                "lance-merge-null-unmatched",
                "lance.management.merge_null_unmatched_checkbox",
                merge.null_keys_unmatched,
                |this, value| this.form.merge.null_keys_unmatched = value,
            ))
            .child(note_text("lance.management.merge_uniqueness_note"))
            .into_any_element()
    }

    fn render_rename_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let checking = self.evolution.rename_operation.is_active();
        let action = if checking {
            Button::new("lance-cancel-rename-check")
                .disabled_why(reason(
                    self.evolution.rename_operation.phase() == OperationPhase::CancelRequested,
                    "lance.disabled_reason.cancelling",
                ))
                .label(crate::localization::text(
                    "lance.management.rename_cancel_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.evolution.rename_operation.cancel();
                    cx.notify();
                }))
        } else {
            Button::new("lance-check-rename")
                .primary()
                .label(crate::localization::text(
                    "lance.management.rename_check_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.check_rename(cx)))
        };
        let mut form = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(field(
                "lance.management.rename_new_name_label",
                Input::new(&self.evolution.new_name_input)
                    .w(px(Theme::scaled(260.0)))
                    .disabled(checking)
                    .into_any_element(),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(action)
                    .when(checking, |element| {
                        element.child(note_text("lance.management.rename_checking"))
                    }),
            );
        form = match &self.evolution.rename {
            Some(RenameCheck::Unsupported { reason }) => form
                .child(warning_text(crate::localization::text(
                    "lance.management.rename_unsupported",
                )))
                .child(note(crate::localization::format(
                    "lance.management.rename_engine_reason",
                    &[("reason", reason)],
                ))),
            Some(RenameCheck::NotOfferedHere) => form.child(warning_text(
                crate::localization::text("lance.management.rename_not_offered"),
            )),
            Some(RenameCheck::Failed(error)) => {
                form.child(error_text(management_error_message(error)))
            }
            None => form,
        };
        form.into_any_element()
    }

    /// Preview warnings and exact merge counts, shown above the samples.
    pub(super) fn render_preview_details(preview: &MutationPreview) -> Option<AnyElement> {
        if preview.warnings.is_empty() && preview.merge_counts.is_none() {
            return None;
        }
        let warnings = preview
            .warnings
            .iter()
            .map(|warning| warning_text(mutation_warning_text(warning)));
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(3.0)))
                .children(warnings)
                .children(preview.merge_counts.as_ref().map(merge_counts_text))
                .into_any_element(),
        )
    }

    /// The typed table name a drop needs before Commit once.
    pub(super) fn render_table_name_confirmation(&self, enabled: bool) -> Option<AnyElement> {
        let needed = self
            .review
            .review()
            .is_some_and(|review| MutationFormKind::requires_table_name(review.ticket.kind));
        needed.then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(3.0)))
                .child(warning_text(crate::localization::format(
                    "lance.management.drop_permanence_warning",
                    &[("table_name", &self.table)],
                )))
                .child(field(
                    "lance.management.table_name_confirmation_label",
                    Input::new(&self.evolution.table_name_input)
                        .disabled(!enabled)
                        .into_any_element(),
                ))
                .into_any_element()
        })
    }
}

fn merge_counts_text(counts: &MergePreviewCounts) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(2.0)))
        .child(crate::localization::format(
            "lance.management.merge_counts_summary",
            &[
                (
                    "update_count",
                    &crate::localization::count(counts.expected_updates),
                ),
                (
                    "insert_count",
                    &crate::localization::count(counts.expected_inserts),
                ),
                (
                    "source_count",
                    &crate::localization::count(counts.source_rows),
                ),
            ],
        ))
        .child(note(crate::localization::format(
            "lance.management.merge_counts_detail",
            &[
                (
                    "matched_count",
                    &crate::localization::count(counts.matched_keys),
                ),
                (
                    "unmatched_count",
                    &crate::localization::count(counts.unmatched_source_rows),
                ),
                (
                    "duplicate_count",
                    &crate::localization::count(counts.duplicate_source_rows),
                ),
                (
                    "null_key_count",
                    &crate::localization::count(counts.null_key_source_rows),
                ),
            ],
        )))
        .into_any_element()
}
