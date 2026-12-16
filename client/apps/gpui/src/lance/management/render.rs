//! Management header, tabs, error panel and control syncing.

use super::*;

/// The dimmed line under the Management title: "connection · table", or
/// just the connection while a "New Lance table" tab has no table yet, so
/// it never ends in a dangling separator.
pub(super) fn management_target_text(connection_name: &str, table_name: &str) -> String {
    if table_name.is_empty() {
        connection_name.to_string()
    } else {
        crate::localization::format(
            "lance.management.target",
            &[
                ("connection_name", connection_name),
                ("table_name", table_name),
            ],
        )
    }
}

impl LanceManagementView {
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_evolution_controls(window, cx);
        self.sync_catalog_controls(window, cx);
        self.sync_transfer_sources(window, cx);
        if self.examples_pending {
            self.examples_pending = false;
            let examples = self.examples.borrow().clone();
            let predicate = super::predicate_placeholder(examples.as_ref());
            let assignments = super::assignments_placeholder(examples.as_ref());
            self.predicate_input.update(cx, |input, cx| {
                input.set_placeholder(predicate, window, cx);
            });
            self.assignments_input.update(cx, |input, cx| {
                input.set_placeholder(assignments, window, cx);
            });
        }
        if self.confirmation_reset_pending {
            self.confirmation_reset_pending = false;
            self.syncing_inputs = true;
            self.confirmation_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.syncing_inputs = false;
            self.review.confirm_typed("", |_, _| false);
        }
        if let Some(path) = self.pending_import_path.take() {
            let value = path.display().to_string();
            self.import_source = value.clone();
            self.syncing_inputs = true;
            self.import_source_input.update(cx, |input, cx| {
                input.set_value(value, window, cx);
            });
            self.syncing_inputs = false;
            self.invalidate_import(cx);
        }
        if let Some(path) = self.pending_export_path.take() {
            let value = path.display().to_string();
            self.export_destination = value.clone();
            self.syncing_inputs = true;
            self.export_destination_input.update(cx, |input, cx| {
                input.set_value(value, window, cx);
            });
            self.syncing_inputs = false;
            self.export_receipt = None;
            self.export_error = None;
        }
        if self.kind_select_dirty {
            self.syncing_kind = true;
            let index = self.form.kind.index();
            self.kind_select.update(cx, |select, cx| {
                select.set_selected_index(Some(IndexPath::new(index)), window, cx);
            });
            self.syncing_kind = false;
            self.kind_select_dirty = false;
        }
    }

    pub(super) fn render_header(
        &mut self,
        tabs: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let permission = self.review.permission();
        let offer_settings = !permission.profile_write_opt_in && !self.profile.is_lance_remote();
        // Only a reason the panel cannot write gets a line; when it can,
        // the checkbox alone shows whether changes are allowed. Under the
        // Change tabs a read-only connection is already said once, by the
        // note beside them; Export (under Browse) has no such note.
        let blocked_reason = if !permission.profile_write_opt_in {
            (self.export_only
                || crate::lance::model::LanceAccessChip::for_tab(&self.profile, None, None)
                    .allows_writes())
            .then(|| crate::localization::text("lance.management.profile_read_only"))
        } else if permission.runtime_read_only {
            Some(crate::localization::text(
                "lance.management.runtime_read_only",
            ))
        } else {
            permission.historical_checkout.map(|version| {
                crate::localization::format(
                    "lance.management.historical_read_only",
                    &[("version", &version.to_string())],
                )
            })
        };
        let title = if self.export_only {
            "lance.management.export_tab"
        } else {
            "lance.management.title"
        };
        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            // With sub-tabs, they stand in for the tool's name (see the end).
            .when(tabs.is_none(), |header| {
                header.child(
                    div()
                        .flex_1()
                        .min_w(px(Theme::scaled(180.0)))
                        .child(
                            div()
                                .text_size(px(Theme::font_size()))
                                .child(crate::localization::text(title)),
                        )
                        .child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.8)))
                                .text_color(Theme::text_dim())
                                .child(management_target_text(&self.profile.name, &self.table)),
                        ),
                )
            });
        // Export only reads the table: no write lock to show. Its status
        // sits at the header's right end, like a sub-tab bar's, rather than
        // in a blank band reserved above the form.
        if self.export_only {
            return header
                .child(tab_bar_status(self.render_validation()))
                .into_any_element();
        }
        header
            .children(blocked_reason.map(|reason| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::warning())
                    .child(reason)
            }))
            // A cloud connection has no write setting to open.
            .when(offer_settings, |element| {
                element.child(
                    Button::new("lance-request-write-opt-in")
                        .label(crate::localization::text(
                            "lance.management.open_connection_safety_button",
                        ))
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(LanceManagementEvent::WriteOptInRequested);
                        })),
                )
            })
            .when(permission.context_allows_writes(), |element| {
                element.child(
                    Checkbox::new("lance-enable-writes")
                        .label(crate::localization::text(
                            "lance.management.enable_writes_checkbox",
                        ))
                        .checked(self.review.panel_write_enabled())
                        .disabled(self.commit_operation.is_active())
                        .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                            this.review.set_panel_write_enabled(*enabled);
                            this.invalidate_mutation(cx);
                        })),
                )
            })
            // A "New Lance table" tab has no table yet, so no history to open.
            .when(!self.table.is_empty(), |element| {
                element.child(
                    Button::new("lance-open-time-machine")
                        .label(crate::localization::text(
                            "lance.management.open_time_machine_button",
                        ))
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(LanceManagementEvent::TimeMachineRequested);
                        })),
                )
            })
            .map(|controls| match tabs {
                Some(tabs) => crate::lance::view_support::tabbed_header(tabs, controls),
                None => controls.into_any_element(),
            })
    }

    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        sub_tab_bar(
            "lance-management-tabs",
            ManagementSection::TABS
                .into_iter()
                .map(|section| crate::localization::text(section.tab_key())),
            // Export has no sub-tab here; nothing is selected while it shows.
            self.section
                .index()
                .unwrap_or(ManagementSection::TABS.len()),
            move |index, _, app| {
                if let Some(section) = ManagementSection::at(*index) {
                    this.update(app, |this, cx| this.set_section(section, cx));
                }
            },
        )
        .suffix(tab_bar_status(self.render_validation()))
        .into_any_element()
    }

    /// The panel-level validation message, if any.
    pub(super) fn render_validation(&self) -> Option<AnyElement> {
        // No vertical padding: the status slot (create-only form) or the tab
        // bar already centres it, and a padded line would outgrow the slot's
        // reserved height, so the form below would still jump when it clears.
        self.validation.as_ref().map(|validation| {
            div()
                .px(px(Theme::scaled(12.0)))
                .child(warning_text(validation_text(validation)))
                .into_any_element()
        })
    }

    pub(super) fn render_error(
        &self,
        error: &ManagementError,
        section: ManagementSection,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Import's error sits right under Review import, which already runs
        // the review again, so it gets no second button.
        let retry = match section {
            ManagementSection::Mutation => Some("lance.management.retry_preview_button"),
            ManagementSection::Import => None,
            ManagementSection::Export | ManagementSection::Interop => {
                Some("lance.export.retry_button")
            }
            ManagementSection::Catalog => Some("lance.catalog.retry_button"),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(5.0)))
            .child(error_text(management_error_message(error)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::text_dim())
                    .child(management_error_next_step(error)),
            )
            .when_some(
                retry.filter(|_| {
                    !matches!(
                        error,
                        ManagementError::OutcomeUnknown { .. } | ManagementError::Cancelled
                    )
                }),
                |element, retry| {
                    // A row keeps the button at its own width; a bare child
                    // of the column stretches across the panel.
                    element.child(
                        div().flex().flex_row().child(
                            Button::new(("lance-management-retry", section as usize))
                                .label(crate::localization::text(retry))
                                .on_click(cx.listener(move |this, _, _, cx| match section {
                                    ManagementSection::Mutation => this.preview_mutation(cx),
                                    ManagementSection::Import => this.review_import(cx),
                                    ManagementSection::Export | ManagementSection::Interop => {
                                        this.export(cx)
                                    }
                                    ManagementSection::Catalog => this.preview_create_table(cx),
                                })),
                        ),
                    )
                },
            )
            .when(
                matches!(error, ManagementError::OutcomeUnknown { .. }),
                |element| {
                    element.child(
                        div().flex().flex_row().child(
                            Button::new("lance-outcome-open-history")
                                .label(crate::localization::text(
                                    "lance.management.inspect_history_button",
                                ))
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(LanceManagementEvent::TimeMachineRequested);
                                })),
                        ),
                    )
                },
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod target_text_tests {
    use super::management_target_text;

    #[test]
    fn a_new_table_tab_names_only_the_connection() {
        assert_eq!(
            management_target_text("Support Chunks", ""),
            "Support Chunks"
        );
        let both = management_target_text("Support Chunks", "chunks");
        assert!(both.starts_with("Support Chunks"));
        assert!(both.ends_with("chunks"));
    }
}
