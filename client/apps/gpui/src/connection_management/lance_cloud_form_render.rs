//! The cloud form's controls: provider and sign-in fields, file pickers, secret
//! status and the connection test row, plus the form's Render impl.

use super::*;

impl LanceCloudForm {
    pub(super) fn sync_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.provider else {
            return;
        };
        let options = LanceSignIn::options(provider);
        let labels: Vec<String> = options
            .iter()
            .map(|choice| choice.label(provider))
            .collect();
        let row = options
            .iter()
            .position(|choice| *choice == self.draft.sign_in);
        self.sign_in_select.update(cx, |state, cx| {
            state.set_items(labels, window, cx);
            state.set_selected_index(row.map(gpui_component::IndexPath::new), window, cx);
        });
        self.select_stale = false;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn browse_file(
        &mut self,
        field: Field,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (prompt_key, input) = match field {
            Field::KeyFile => (
                "lance.cloud_form.key_file_filter",
                self.key_file_input.clone(),
            ),
            _ => (
                "lance.cloud_form.ca_file_filter",
                self.ca_file_input.clone(),
            ),
        };
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::localization::text(prompt_key).into()),
        });
        self.file_prompt = Some(cx.spawn_in(window, async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_prompt = None;
                let Some(path) = path else {
                    return;
                };
                crate::sandbox_access::remember(&path);
                let value = path.to_string_lossy().into_owned();
                input.update(cx, |state, cx| state.set_value(value, window, cx));
            });
        }));
    }

    pub(super) fn field(label: String, control: impl IntoElement) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(control)
            .into_any_element()
    }

    pub(super) fn note(text: String) -> AnyElement {
        div()
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .whitespace_normal()
            .child(text)
            .into_any_element()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn file_row(
        &self,
        id: &'static str,
        input: &Entity<InputState>,
        field: Field,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(div().flex_1().child(Input::new(input)))
            .child(
                Button::new(id)
                    .outline()
                    .label(crate::localization::text(
                        "lance.cloud_form.browse_file_button",
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browse_file(field, window, cx);
                    })),
            )
            .into_any_element()
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn file_row(
        &self,
        _id: &'static str,
        input: &Entity<InputState>,
        _field: Field,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        Input::new(input).into_any_element()
    }

    pub(super) fn secret_status(&self, uses_stored: bool) -> Option<String> {
        if uses_stored {
            Some(crate::localization::text(
                "lance.cloud_form.secret_saved_note",
            ))
        } else if self.draft.duplicated {
            Some(crate::localization::text(
                "lance.cloud_form.secret_not_copied_note",
            ))
        } else {
            None
        }
    }

    pub(super) fn render_provider_fields(
        &self,
        provider: LanceRemoteProvider,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let emulator = matches!(
            provider,
            LanceRemoteProvider::S3 | LanceRemoteProvider::Azure
        );
        match provider {
            LanceRemoteProvider::S3 => rows.push(Self::field(
                crate::localization::text("lance.cloud_form.region_label"),
                Input::new(&self.region_input),
            )),
            LanceRemoteProvider::Azure => rows.push(Self::field(
                crate::localization::text("lance.cloud_form.azure_account_label"),
                Input::new(&self.azure_account_input),
            )),
            LanceRemoteProvider::Managed => {
                rows.push(Self::field(
                    crate::localization::text("lance.cloud_form.managed_region_label"),
                    Input::new(&self.region_input),
                ));
                rows.push(Self::field(
                    crate::localization::text("lance.cloud_form.managed_host_label"),
                    Input::new(&self.endpoint_input),
                ));
            }
            LanceRemoteProvider::Gcs => {}
        }
        if emulator {
            rows.push(Self::field(
                crate::localization::text("lance.cloud_form.endpoint_label"),
                Input::new(&self.endpoint_input),
            ));
            rows.push(
                Checkbox::new("lance-cloud-allow-http")
                    .checked(self.draft.allow_http)
                    .label(crate::localization::text(
                        "lance.cloud_form.allow_http_label",
                    ))
                    .tab_stop(true)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if this.draft.allow_http != *checked {
                            this.draft.allow_http = *checked;
                            this.changed(cx);
                        }
                    }))
                    .into_any_element(),
            );
        }
        rows
    }

    pub(super) fn render_sign_in_fields(
        &self,
        provider: LanceRemoteProvider,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let sign_in = self.draft.effective_sign_in(provider);
        let mut rows = Vec::new();
        match sign_in {
            LanceSignIn::AwsProfile => rows.push(Self::field(
                crate::localization::text("lance.cloud_form.aws_profile_label"),
                Input::new(&self.aws_profile_input),
            )),
            LanceSignIn::AwsAccessKey => rows.push(Self::field(
                crate::localization::text("lance.cloud_form.access_key_id_label"),
                Input::new(&self.access_key_id_input),
            )),
            LanceSignIn::GcsServiceAccountFile => rows.push(Self::field(
                crate::localization::text("lance.cloud_form.key_file_label"),
                self.file_row(
                    "lance-cloud-browse-key",
                    &self.key_file_input,
                    Field::KeyFile,
                    cx,
                ),
            )),
            _ => {}
        }
        if sign_in.uses_secret() {
            rows.push(Self::field(
                sign_in.secret_label(),
                Input::new(&self.secret_input).mask_toggle(),
            ));
            let stored = self.draft.secret.has_stored_for(sign_in)
                && self.draft.secret.entered.trim().is_empty();
            if let Some(status) = self.secret_status(stored) {
                rows.push(Self::note(status));
            }
        }
        if sign_in == LanceSignIn::AwsAccessKey {
            rows.push(Self::field(
                crate::localization::text("lance.cloud_form.session_token_label"),
                Input::new(&self.session_token_input).mask_toggle(),
            ));
            if self.draft.session_token.has_stored_for(sign_in)
                && self.draft.session_token.entered.trim().is_empty()
            {
                rows.push(Self::note(crate::localization::text(
                    "lance.cloud_form.session_token_saved_note",
                )));
            }
        }
        if matches!(sign_in, LanceSignIn::Ambient | LanceSignIn::AzureCli) {
            rows.push(Self::note(crate::localization::text(
                "lance.cloud_form.ambient_note",
            )));
        }
        if provider.is_managed() {
            rows.push(Self::field(
                crate::localization::text("lance.cloud_form.ca_file_label"),
                self.file_row(
                    "lance-cloud-browse-ca",
                    &self.ca_file_input,
                    Field::CaFile,
                    cx,
                ),
            ));
        }
        rows
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn render_test(
        &self,
        provider: LanceRemoteProvider,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let s = Theme::scaled;
        let line = |text: String| {
            div()
                .text_size(px(Theme::font_size()))
                .whitespace_normal()
                .child(text)
        };
        let body = match &self.test {
            TestState::Idle => return None,
            TestState::Running | TestState::Cancelling => {
                let cancelling = matches!(self.test, TestState::Cancelling);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(line(crate::localization::text(if cancelling {
                        "lance.cloud_form.test.cancelling"
                    } else {
                        "lance.cloud_form.test.running"
                    })))
                    .child(
                        Button::new("lance-cloud-cancel-test")
                            .small()
                            .label(crate::localization::text(
                                "lance.cloud_form.test.cancel_button",
                            ))
                            .disabled(cancelling)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_test(cx))),
                    )
                    .into_any_element()
            }
            TestState::Cancelled => {
                line(crate::localization::text("lance.cloud_form.test.cancelled"))
                    .into_any_element()
            }
            TestState::Failed {
                kind,
                detail,
                raw_open,
            } => {
                let headline = kind.headline();
                let explanation = failure_explanation(detail);
                let failed = div()
                    .flex()
                    .flex_col()
                    .gap(px(s(2.0)))
                    .child(line(headline).text_color(Theme::error()));
                match explanation {
                    // A storage error body is XML: say what it means and keep
                    // the raw text one click away.
                    Some(explanation) => failed
                        .child(line(explanation))
                        .child(
                            div().flex().child(
                                Button::new("lance-cloud-raw-details")
                                    .ghost()
                                    .xsmall()
                                    .icon(crate::icons::disclosure_chevron(*raw_open))
                                    .label(crate::localization::text(
                                        "lance.cloud_form.test.raw_details_toggle",
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let TestState::Failed { raw_open, .. } = &mut this.test {
                                            *raw_open = !*raw_open;
                                            cx.notify();
                                        }
                                    })),
                            ),
                        )
                        .when(*raw_open, |failed| {
                            failed.child(line(detail.clone()).text_color(Theme::text_dim()))
                        })
                        .into_any_element(),
                    None => failed
                        .child(line(detail.clone()).text_color(Theme::text_dim()))
                        .into_any_element(),
                }
            }
            TestState::Passed(summary) => {
                let mut lines = vec![
                    line(crate::localization::text("lance.cloud_form.test.passed"))
                        .text_color(Theme::success()),
                    line(crate::localization::format(
                        "lance.cloud_form.test.signed_in_with",
                        &[("method", summary.sign_in.label(provider))],
                    )),
                    line(match &summary.identity {
                        Some(identity) => crate::localization::format(
                            "lance.cloud_form.test.identity",
                            &[("identity", identity.as_str())],
                        ),
                        None => crate::localization::text("lance.cloud_form.test.identity_unknown"),
                    }),
                ];
                if let Some(region) = &summary.region {
                    lines.push(line(crate::localization::format(
                        "lance.cloud_form.test.region",
                        &[("region", region.as_str())],
                    )));
                }
                if let Some(endpoint) = &summary.endpoint {
                    lines.push(line(crate::localization::format(
                        "lance.cloud_form.test.endpoint",
                        &[("endpoint", endpoint.as_str())],
                    )));
                }
                lines.push(line(match &summary.sdk_lancedb {
                    Some(lancedb) => crate::localization::format(
                        "lance.cloud_form.test.sdk_with_lancedb",
                        &[
                            ("lance", summary.sdk_lance.as_str()),
                            ("lancedb", lancedb.as_str()),
                        ],
                    ),
                    None => crate::localization::format(
                        "lance.cloud_form.test.sdk",
                        &[("lance", summary.sdk_lance.as_str())],
                    ),
                }));
                if provider.is_managed() {
                    lines.push(line(match &summary.server_versions {
                        Some((lance, lancedb)) => crate::localization::format(
                            "lance.cloud_form.test.server_versions",
                            &[("lance", lance.as_str()), ("lancedb", lancedb.as_str())],
                        ),
                        None => crate::localization::text(
                            "lance.cloud_form.test.server_versions_unknown",
                        ),
                    }));
                }
                if summary.preview {
                    lines.push(
                        line(crate::localization::text(
                            "lance.cloud_form.test.preview_note",
                        ))
                        .text_color(Theme::warning()),
                    );
                }
                for (state, names) in summary.capability_lines() {
                    lines.push(line(capability_state_line(state, &names)));
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(2.0)))
                    .children(lines)
                    .into_any_element()
            }
        };
        Some(
            div()
                .id("lance-cloud-test-result")
                .p(px(s(8.0)))
                .rounded(px(s(4.0)))
                .border_1()
                .border_color(Theme::border())
                .child(body)
                .into_any_element(),
        )
    }
}

impl Render for LanceCloudForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(provider) = self.provider else {
            return div().into_any_element();
        };
        if self.select_stale {
            self.sync_select(window, cx);
        }
        if std::mem::take(&mut self.clear_secret_fields) {
            for input in [&self.secret_input, &self.session_token_input] {
                input.update(cx, |state, cx| state.set_value("", window, cx));
            }
        }
        let s = Theme::scaled;
        let mut heading = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(provider_heading(provider)),
            );
        if provider.is_managed() {
            heading = heading.child(
                div()
                    .px(px(s(6.0)))
                    .rounded(px(s(4.0)))
                    .border_1()
                    .border_color(Theme::warning())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::warning())
                    .child(crate::localization::text(
                        "lance.cloud_form.managed_preview_label",
                    )),
            );
        }
        let mut column = div()
            .id("lance-cloud-form")
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(heading);
        if self.draft.needs_reentry() {
            column = column.child(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::warning())
                    .whitespace_normal()
                    .child(crate::localization::text(
                        "lance.cloud_form.duplicate_notice",
                    )),
            );
        }
        column = column
            .children(self.render_provider_fields(provider, cx))
            .child(Self::field(
                crate::localization::text("lance.cloud_form.sign_in_label"),
                Select::new(&self.sign_in_select),
            ))
            .children(self.render_sign_in_fields(provider, cx))
            .child(Self::note(crate::localization::text(
                if provider.is_managed() {
                    "lance.cloud_form.tls_note_managed"
                } else {
                    "lance.cloud_form.tls_note_object_store"
                },
            )))
            // Cloud connections are read-only in this release: the toggle
            // is shown, checked and locked so the mode is never implicit.
            .child(
                Checkbox::new("lance-cloud-read-only")
                    .checked(true)
                    .disabled(true)
                    .label(crate::localization::text(
                        "lance.cloud_form.read_only_label",
                    )),
            )
            .child(Self::note(crate::localization::text(
                "lance.cloud_form.read_only_note",
            )));
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(test) = self.render_test(provider, cx) {
            column = column.child(test);
        }
        column.into_any_element()
    }
}
