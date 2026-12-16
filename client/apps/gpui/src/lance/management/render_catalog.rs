//! The Tables tab: create-table schema editor, drop-table action and the
//! shared catalog preview, approval and receipt.

use super::catalog::{CatalogAction, catalog_form_error_text};
use super::*;
use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::{DisabledWhy as _, reason};

impl LanceManagementView {
    pub(super) fn render_catalog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy =
            self.catalog.preview_operation.is_active() || self.catalog.commit_operation.is_active();
        let gate = self.review.preview_gate().err();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        // The gate line keeps its slot when ticking "Allow changes" clears
        // it, so the form below does not jump up under the pointer.
        body = body.child(
            div()
                .min_h(px(Theme::font_size_ratio(0.85) * 1.4))
                .children(gate.map(|gate| {
                    warning_text(
                        crate::lance::view_support::cloud_gate_text(
                            gate,
                            self.profile.is_lance_remote(),
                        )
                        .unwrap_or_else(|| preview_gate_text(gate)),
                    )
                })),
        );
        body = body
            .child(section_label("lance.catalog.create_heading"))
            .child(field(
                "lance.catalog.table_name_label",
                Input::new(&self.catalog.name_input)
                    .w(px(Theme::scaled(260.0)))
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(field(
                "lance.catalog.columns_label",
                Textarea::new(&self.catalog.columns_input)
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(note_text("lance.catalog.columns_help"))
            .child(field(
                "lance.catalog.metadata_label",
                Textarea::new(&self.catalog.metadata_input)
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(
                Button::new("lance-catalog-preview-create")
                    .primary()
                    .disabled_why(
                        gate.map(preview_gate_text)
                            .or_else(|| reason(busy, "lance.disabled_reason.busy")),
                    )
                    .label(crate::localization::text(
                        "lance.catalog.preview_create_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.preview_create_table(cx))),
            );
        // A "New Lance table" tab has no open table to drop.
        if self.create_only {
            return self.render_catalog_outcome(body, busy, cx);
        }
        body = body
            .child(section_label("lance.catalog.drop_heading"))
            .child(note(crate::localization::format(
                "lance.catalog.drop_environment",
                &[
                    ("table_name", &self.table),
                    ("connection_name", &self.profile.name),
                    ("location", &self.profile.server),
                    (
                        "environment",
                        &crate::localization::text(if self.profile.is_lance_remote() {
                            "lance.catalog.environment_remote"
                        } else {
                            "lance.catalog.environment_local"
                        }),
                    ),
                ],
            )))
            .child(warning_text(crate::localization::format(
                "lance.catalog.drop_permanence_warning",
                &[("table_name", &self.table)],
            )))
            .child(danger_style(
                Button::new("lance-catalog-preview-drop")
                    .label(crate::localization::text(
                        "lance.catalog.preview_drop_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.preview_drop_table(cx))),
                !busy && gate.is_none(),
            ));
        self.render_catalog_outcome(body, busy, cx)
    }

    /// Form errors, the preview and the receipt under the create/drop forms.
    fn render_catalog_outcome(
        &mut self,
        mut body: gpui::Div,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(error) = &self.catalog.form_error {
            body = body.child(warning_text(catalog_form_error_text(error)));
        }
        if self.catalog.preview_operation.is_active() {
            body = body.child(note_text("lance.catalog.preview_loading"));
        }
        if let Some(error) = &self.catalog.error {
            body = body
                .child(error_text(management_error_message(error)))
                .child(note(management_error_next_step(error)));
        }
        if let Some(element) = self.render_catalog_preview(busy, cx) {
            body = body.child(element);
        }
        if let Some((action, receipt)) = &self.catalog.receipt {
            let key = match action {
                CatalogAction::Create => "lance.catalog.create_receipt",
                CatalogAction::Drop => "lance.catalog.drop_receipt",
            };
            body = body.child(
                div()
                    .text_color(Theme::success())
                    .child(crate::localization::format(
                        key,
                        &[
                            ("table_name", &receipt.table),
                            (
                                "version",
                                &receipt
                                    .new_version
                                    .map_or_else(|| "-".to_owned(), |version| version.to_string()),
                            ),
                        ],
                    )),
            );
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(body)
            .into_any_element()
    }

    fn render_catalog_preview(&self, busy: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let preview = self.catalog.preview.as_ref()?;
        let action = self.catalog.action?;
        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .p(px(Theme::scaled(8.0)))
            .border_1()
            .border_color(Theme::border())
            .child(section_label("lance.catalog.preview_heading"))
            .child(note(crate::localization::format(
                "lance.catalog.preview_summary",
                &[
                    ("summary", &preview.summary),
                    ("operation_hash", &preview.operation_hash),
                ],
            )));
        if action == CatalogAction::Create {
            let empty = self
                .catalog
                .draft
                .as_ref()
                .is_some_and(|draft| draft.is_empty_schema());
            block = if empty {
                block.child(note_text("lance.catalog.empty_schema_note"))
            } else {
                block.child(crate::lance::view_support::sized_grid_pane(
                    "lance.catalog.draft_schema_label",
                    self.catalog.draft_grid.as_ref(),
                    "lance.catalog.draft_schema_empty",
                    140.0,
                    cx,
                ))
            };
        } else {
            block = block.child(field(
                "lance.catalog.drop_name_label",
                Input::new(&self.catalog.drop_name_input)
                    .w(px(Theme::scaled(260.0)))
                    .disabled(busy)
                    .into_any_element(),
            ));
        }
        let commit_label = match action {
            CatalogAction::Create => "lance.catalog.commit_create_button",
            CatalogAction::Drop => "lance.catalog.commit_drop_button",
        };
        block = block
            .child(
                Checkbox::new("lance-catalog-approve")
                    .label(crate::localization::text("lance.catalog.approve_checkbox"))
                    .checked(self.catalog.approved)
                    .disabled(busy)
                    .on_click(cx.listener(|this, approved: &bool, _, cx| {
                        this.set_catalog_approved(*approved, cx);
                    })),
            )
            .child(if self.catalog.commit_operation.is_active() {
                Button::new("lance-catalog-commit-running")
                    .disabled_edged(true)
                    .label(crate::localization::text("lance.catalog.committing"))
            } else {
                let button = Button::new("lance-catalog-commit")
                    .label(crate::localization::text(commit_label));
                let enabled = !busy && self.catalog.approved;
                let button = if action == CatalogAction::Drop {
                    danger_style(button, enabled)
                } else {
                    button.primary()
                };
                button
                    .disabled_edged(!enabled)
                    .on_click(cx.listener(|this, _, _, cx| this.commit_catalog(cx)))
            });
        Some(block.into_any_element())
    }
}
