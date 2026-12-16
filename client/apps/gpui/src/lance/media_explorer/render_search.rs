//! The Search and Timing tabs, the remote-media policy controls and their
//! grids.

use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui_component::checkbox::Checkbox;
use sqlly_services::media_lab::{
    ModelLocality, MultimodalSearchReport, RemoteBlockReason, TemporalMediaItem,
};

use super::search::{search_error_text, search_validation_text};
use super::search_model::{TemporalSource, remote_block, temporal_cell};
use super::*;

fn small(body: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .child(body)
        .into_any_element()
}

pub(super) fn remote_reason_text(reason: &RemoteBlockReason) -> String {
    use crate::localization::{format, text};
    match reason {
        RemoteBlockReason::FetchDisabled => text("lance.media.remote_fetch_disabled").to_string(),
        RemoteBlockReason::Unparseable => text("lance.media.remote_unparseable").to_string(),
        RemoteBlockReason::SchemeNotAllowed { scheme } => {
            format("lance.media.remote_scheme", &[("scheme", scheme)])
        }
        RemoteBlockReason::CredentialsInUrl => text("lance.media.remote_credentials").to_string(),
        RemoteBlockReason::HostNotAllowlisted { host } => {
            format("lance.media.remote_host_not_allowed", &[("host", host)])
        }
        RemoteBlockReason::ForbiddenAddress { address } => format(
            "lance.media.remote_forbidden_address",
            &[("address", address)],
        ),
        RemoteBlockReason::ResolutionFailed { detail } => format(
            "lance.media.remote_resolution_failed",
            &[("detail", detail)],
        ),
        RemoteBlockReason::RedirectRefused { status } => format(
            "lance.media.remote_redirect",
            &[("status", &status.to_string())],
        ),
        RemoteBlockReason::HttpStatus { status } => format(
            "lance.media.remote_http_status",
            &[("status", &status.to_string())],
        ),
        RemoteBlockReason::TooLarge { limit } => format(
            "lance.media.remote_too_large",
            &[("limit", &crate::localization::count(limit))],
        ),
        RemoteBlockReason::Transport { detail } => {
            format("lance.media.remote_transport", &[("detail", detail)])
        }
    }
}

pub(super) fn hits_grid(
    report: &MultimodalSearchReport,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if report.hits.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.media.search_rank_column", "UInt64"),
        column("lance.media.search_id_column", "Utf8"),
        column("lance.media.search_distance_column", "Float64"),
    ];
    let rows = report
        .hits
        .iter()
        .map(|hit| {
            vec![
                CellValue::I64(hit.rank as i64),
                CellValue::String(hit.id.clone()),
                CellValue::F64(f64::from(hit.distance)),
            ]
        })
        .collect();
    super::grids::distance_grid(columns, rows, "lance.media.search_distance_column", cx)
}

pub(super) fn temporal_grid(
    items: &[TemporalMediaItem],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if items.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.media.temporal_id_column", "Utf8"),
        column("lance.media.temporal_start_column", "Utf8"),
        column("lance.media.temporal_end_column", "Utf8"),
        column("lance.media.temporal_duration_column", "Utf8"),
    ];
    let temporal_value_cell = |value| {
        let (seconds, source, detail) = temporal_cell(value);
        let label = match source {
            TemporalSource::Column => crate::localization::format(
                "lance.media.temporal_from_column",
                &[("detail", &detail)],
            ),
            TemporalSource::Derived => {
                crate::localization::format("lance.media.temporal_derived", &[("detail", &detail)])
            }
            TemporalSource::Unavailable => crate::localization::format(
                "lance.media.temporal_unavailable",
                &[("detail", &detail)],
            ),
        };
        CellValue::String(if seconds.is_empty() {
            label
        } else {
            format!("{seconds} ({label})")
        })
    };
    let rows = items
        .iter()
        .map(|item| {
            vec![
                CellValue::String(item.id.clone()),
                temporal_value_cell(&item.segment_start),
                temporal_value_cell(&item.segment_end),
                temporal_value_cell(&item.duration),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

impl MediaExplorerView {
    /// Remote fetching is off by default; turning it on still needs hosts.
    pub(super) fn render_remote_policy(
        &mut self,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut column = div().flex().flex_col().gap(px(Theme::scaled(4.0))).child(
            Checkbox::new("media-remote-fetch")
                .label(text("lance.media.remote_allow_label"))
                .checked(self.extras.remote.allow_fetch)
                .disabled(disabled)
                .on_click(
                    cx.listener(|this, checked: &bool, _, cx| this.set_remote_fetch(*checked, cx)),
                ),
        );
        if self.extras.remote.allow_fetch {
            column = column.child(field(
                "lance.media.remote_hosts_label",
                Input::new(&self.extras.remote_hosts_input)
                    .disabled(disabled)
                    .into_any_element(),
            ));
            column = column.child(note_text("lance.media.remote_rules_note"));
        } else {
            column = column.child(note_text("lance.media.remote_off_note"));
        }
        if let Some(error) = &self.extras.remote_error {
            column = column.child(warning_text(error.clone()));
        }
        column.into_any_element()
    }

    /// Why the selected blocked item was not fetched under the current
    /// policy, from the static checks.
    pub(super) fn remote_block_detail(&self, source: Option<&str>) -> Option<String> {
        let policy = self.extras.remote.policy().ok()?;
        remote_block(source?, &policy).map(|reason| remote_reason_text(&reason))
    }

    pub(super) fn render_search(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.extras.search_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(note_text("lance.media.search_intro"));
        let Some(encoder) = self.extras.encoder.clone() else {
            body = body.child(warning_text(text("lance.media.search_no_encoder_note")));
            if let Some(issue) = &self.extras.encoder_issue {
                body = body.child(warning_text(crate::localization::format(
                    "lance.media.encoder_issue",
                    &[("reason", &super::search::encoder_issue_text(issue))],
                )));
            }
            return body
                .child(small(text("lance.media.search_encoder_setup_hint")))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(Theme::scaled(8.0)))
                        .child(
                            Button::new("media-open-encoder-settings")
                                .label(text("lance.media.open_encoder_settings_button"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_encoder_settings(window, cx)
                                })),
                        )
                        .child(
                            Button::new("media-reload-encoder-settings")
                                .label(text("lance.media.reload_encoder_settings_button"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.reload_encoder_settings(cx)),
                                ),
                        ),
                )
                .into_any_element();
        };
        let declaration = encoder.declaration();
        body = body.child(small(crate::localization::format(
            "lance.media.search_encoder",
            &[
                ("model", declaration.model.provider_model_id.as_str()),
                ("space", declaration.model.embedding_space.as_str()),
                ("dimensions", &declaration.model.dimensions.to_string()),
            ],
        )));
        body = body.child(small(crate::localization::format(
            "lance.media.search_space_hint",
            &[("space", declaration.model.embedding_space.as_str())],
        )));
        let remote = declaration.locality == ModelLocality::RemoteService;
        if let Some(corpus) = &self.extras.corpus {
            body = body.child(small(crate::localization::format(
                "lance.media.search_corpus",
                &[
                    ("model", corpus.model.provider_model_id.as_str()),
                    ("space", corpus.embedding_space.as_str()),
                    ("dimensions", &corpus.dimensions.to_string()),
                ],
            )));
        }
        let image_name = self
            .extras
            .search_form
            .image
            .as_ref()
            .map(|(name, _)| name.clone());
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.media.search_text_label",
                Input::new(&self.extras.search_text_input)
                    .disabled(busy || image_name.is_some())
                    .w(px(Theme::scaled(280.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.media.search_k_label",
                Input::new(&self.extras.search_k_input)
                    .disabled(busy)
                    .w(px(Theme::scaled(70.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(
                Button::new("media-search-image")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(text("lance.media.search_image_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_query_image(cx))),
            ));
        if image_name.is_some() {
            row = row.child(
                Button::new("media-search-clear-image")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(text("lance.media.search_clear_image_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.clear_query_image(cx))),
            );
        }
        row = row.child(
            Button::new("media-search-run")
                .primary()
                .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(|| {
                    reason(
                        self.backend.is_none(),
                        "lance.disabled_reason.media_opening",
                    )
                }))
                .label(text("lance.media.search_button"))
                .on_click(cx.listener(|this, _, _, cx| this.search_with_model(cx))),
        );
        body = body.child(row);
        if let Some(name) = image_name {
            body = body.child(small(crate::localization::format(
                "lance.media.search_image_chosen",
                &[("name", &name)],
            )));
        }
        if remote {
            body = body.child(
                Checkbox::new("media-search-network")
                    .label(text("lance.media.search_network_opt_in"))
                    .checked(self.extras.search_form.network_opt_in)
                    .disabled(busy)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_network_opt_in(*checked, cx)
                    })),
            );
        }
        if let Some(error) = self.extras.search_validation {
            body = body.child(warning_text(search_validation_text(error)));
        }
        if let Some(error) = &self.extras.search_error {
            body = body.child(error_text(crate::localization::format(
                "lance.media.search_refused",
                &[("reason", &search_error_text(error))],
            )));
        }
        if let Some(report) = &self.extras.search_report {
            body = body.child(small(crate::localization::format(
                "lance.media.search_report",
                &[
                    ("version", &report.resolved_version.to_string()),
                    ("count", &crate::localization::count(report.hits.len())),
                ],
            )));
            body = body.child(if report.exact_search {
                note_text("lance.media.search_exact")
            } else {
                note_text("lance.media.search_approximate")
            });
            for caveat in &report.caveats {
                body = body.child(note(multimodal_caveat_text(caveat)));
            }
        }
        body.child(resizable_pane(
            "lance.media.search_hits_label",
            self.extras.hits_grid.as_ref(),
            "lance.media.no_search_hits",
            260.0,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_timing(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.extras.temporal_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(note_text("lance.media.temporal_intro"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.media.temporal_start_label",
                        Select::new(&self.extras.start_select)
                            .disabled(busy)
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.media.temporal_end_label",
                        Select::new(&self.extras.end_select)
                            .disabled(busy)
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.media.temporal_duration_label",
                        Select::new(&self.extras.duration_select)
                            .disabled(busy)
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("media-temporal-load")
                            .primary()
                            .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(
                                || {
                                    reason(
                                        self.backend.is_none(),
                                        "lance.disabled_reason.media_opening",
                                    )
                                },
                            ))
                            .label(text("lance.media.temporal_load_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.load_temporal(cx))),
                    )),
            );
        if self.extras.temporal_form.is_empty() {
            body = body.child(note_text("lance.media.temporal_no_columns"));
        }
        if let Some(error) = &self.extras.temporal_error {
            body = body.child(error_text(management_error_message(error)));
        }
        body.child(resizable_pane(
            "lance.media.temporal_grid_label",
            self.extras.temporal_grid.as_ref(),
            "lance.media.no_temporal_rows",
            260.0,
            cx,
        ))
        .into_any_element()
    }
}

/// A search report caveat in the active language; the service stores fixed
/// English sentences, and any other text is shown as stored.
fn multimodal_caveat_text(caveat: &str) -> String {
    use sqlly_services::media_lab::MultimodalCaveat;
    match MultimodalCaveat::from_english(caveat) {
        Some(MultimodalCaveat::SimilarityNotIdentity) => {
            crate::localization::text("lance.media.search_caveat_similarity")
        }
        Some(MultimodalCaveat::FixtureEncoder) => {
            crate::localization::text("lance.media.search_caveat_fixture")
        }
        None => caveat.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_remote_block_reason_reads_as_localized_text() {
        for reason in [
            RemoteBlockReason::FetchDisabled,
            RemoteBlockReason::Unparseable,
            RemoteBlockReason::SchemeNotAllowed {
                scheme: "ftp".into(),
            },
            RemoteBlockReason::CredentialsInUrl,
            RemoteBlockReason::HostNotAllowlisted {
                host: "x.example.com".into(),
            },
            RemoteBlockReason::ForbiddenAddress {
                address: "10.0.0.1".into(),
            },
            RemoteBlockReason::ResolutionFailed {
                detail: "nxdomain".into(),
            },
            RemoteBlockReason::RedirectRefused { status: 302 },
            RemoteBlockReason::HttpStatus { status: 404 },
            RemoteBlockReason::TooLarge { limit: 4 },
            RemoteBlockReason::Transport {
                detail: "reset".into(),
            },
        ] {
            let text = remote_reason_text(&reason);
            assert!(!text.is_empty() && !text.starts_with("lance."), "{text}");
            assert!(!text.contains('{'), "unfilled placeholder in {text}");
        }
    }
}
