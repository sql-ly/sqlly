//! Inline progress, empty and error states shared by the sections.

use super::*;
use crate::lance::view_support::WholePointSize as _;
use crate::lance::view_support::{DisabledWhy as _, reason};

impl LanceTableView {
    pub(super) fn render_inline_operation(
        &self,
        section: LanceSection,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let operation = match section {
            LanceSection::Data => &self.scan_operation,
            LanceSection::Overview => &self.overview_operation,
            LanceSection::Schema => &self.schema_operation,
            LanceSection::Indexes => &self.indexes_operation,
            LanceSection::Versions => &self.versions_operation,
            LanceSection::Search => &self.search_operation,
            LanceSection::Detective
            | LanceSection::SearchLab
            | LanceSection::IndexLab
            | LanceSection::Observatory
            | LanceSection::Media
            | LanceSection::Management
            | LanceSection::Export
            | LanceSection::TimeMachine
            | LanceSection::Ingestion
            | LanceSection::Traces
            | LanceSection::Projects => {
                unreachable!("child sections render their own operation controls")
            }
        };
        let phase = operation.phase();
        let active = operation.is_active();
        if !active && phase != OperationPhase::Cancelled {
            return div().into_any_element();
        }
        let key = if active {
            "lance.operation.inline_cancel_button"
        } else {
            "lance.operation.inline_retry_button"
        };
        div()
            .flex()
            .justify_end()
            .px(px(Theme::scaled(8.0)))
            .child(
                Button::new(("lance-inline-operation", section_index(section)))
                    .xsmall_whole()
                    .disabled_why(reason(
                        phase == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text(key))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if active {
                            this.operation_mut(section).cancel();
                            cx.notify();
                        } else {
                            this.retry_operation(section, cx);
                        }
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_operation(
        &self,
        section: LanceSection,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let phase = self.operation_phase(section);
        if phase == OperationPhase::Idle {
            return div().flex_1().into_any_element();
        }
        let key = operation_message_key(phase, section);
        let action = if phase == OperationPhase::Cancelled {
            "lance.operation.panel_retry_button"
        } else {
            "lance.operation.panel_cancel_button"
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .child(crate::localization::text(key))
            .child(
                Button::new(("lance-operation", section_index(section)))
                    .small_whole()
                    .disabled_why(reason(
                        phase == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text(action))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if phase == OperationPhase::Cancelled {
                            this.retry_operation(section, cx);
                        } else {
                            this.operation_mut(section).cancel();
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }

    pub(super) fn operation_phase(&self, section: LanceSection) -> OperationPhase {
        match section {
            LanceSection::Data => self.scan_operation.phase(),
            LanceSection::Overview => self.overview_operation.phase(),
            LanceSection::Schema => self.schema_operation.phase(),
            LanceSection::Indexes => self.indexes_operation.phase(),
            LanceSection::Versions => self.versions_operation.phase(),
            LanceSection::Search => self.search_operation.phase(),
            LanceSection::Detective
            | LanceSection::SearchLab
            | LanceSection::IndexLab
            | LanceSection::Observatory
            | LanceSection::Media
            | LanceSection::Management
            | LanceSection::Export
            | LanceSection::TimeMachine
            | LanceSection::Ingestion
            | LanceSection::Traces
            | LanceSection::Projects => self.schema_operation.phase(),
        }
    }

    pub(super) fn render_empty(&self, key: &'static str) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .text_color(Theme::text_dim())
            .child(crate::localization::text(key))
            .into_any_element()
    }

    pub(super) fn render_error(&self, error: &BackendError, cx: &mut Context<Self>) -> AnyElement {
        self.render_error_for(self.section, error, cx)
    }

    pub(super) fn render_error_for(
        &self,
        section: LanceSection,
        error: &BackendError,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_error_with_retry(
            crate::localization::format(
                "lance.table.load_failed",
                &[("error", &error.display_text())],
            ),
            error,
            section,
            cx,
        )
    }

    pub(super) fn render_metadata_error(
        &self,
        error: &BackendError,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = match error.kind {
            LanceErrorKind::Unsupported => "lance.metadata.unsupported",
            LanceErrorKind::Unknown => "lance.metadata.unknown",
            LanceErrorKind::PermissionDenied => "lance.metadata.permission_denied",
            _ => "lance.table.load_failed",
        };
        let message = if key == "lance.table.load_failed" {
            crate::localization::format(key, &[("error", &error.display_text())])
        } else {
            crate::localization::text(key)
        };
        self.render_error_with_retry(message, error, self.section, cx)
    }

    pub(super) fn render_error_with_retry(
        &self,
        message: String,
        error: &BackendError,
        section: LanceSection,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let error_text = error.display_text();
        let detail = (error.has_message()
            && !error_text.is_empty()
            && !message.contains(&error_text))
        .then(|| {
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(error_text)
                .into_any_element()
        });
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(16.0)))
            .child(
                div()
                    .text_color(Theme::error())
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(message),
            )
            .children(detail)
            .child(
                Button::new("lance-retry")
                    .label(crate::localization::text("lance.table.retry_button"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.retry_operation(section, cx);
                    })),
            )
            .into_any_element()
    }
}
