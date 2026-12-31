//! Tenant settings, and what a refused request says about its cause.

use sqlly_fabric::governance::error_map::{Cause, Confidence as Basis, diagnose};
use sqlly_fabric::governance::tenant::SwitchState;

use super::*;

fn state_word(state: &SwitchState) -> String {
    match state {
        SwitchState::Off => t("fabric_studio.governance.switch_off"),
        SwitchState::Everyone => t("fabric_studio.governance.switch_everyone"),
        SwitchState::Groups { only, except } => {
            let mut parts = Vec::new();
            if !only.is_empty() {
                parts.push(tf(
                    "fabric_studio.governance.switch_only",
                    &[("groups", only.join(", ").as_str())],
                ));
            }
            if !except.is_empty() {
                parts.push(tf(
                    "fabric_studio.governance.switch_except",
                    &[("groups", except.join(", ").as_str())],
                ));
            }
            parts.join("; ")
        }
    }
}

fn cause_word(cause: Cause) -> String {
    t(match cause {
        Cause::TenantSwitchOff => "fabric_studio.governance.cause_switch_off",
        Cause::ServicePrincipalsBlocked => "fabric_studio.governance.cause_service_principal",
        Cause::FeatureUnavailable => "fabric_studio.governance.cause_unavailable",
        Cause::MissingPermission => "fabric_studio.governance.cause_permission",
        Cause::NotAnAdministrator => "fabric_studio.governance.cause_not_admin",
        Cause::MissingScope => "fabric_studio.governance.cause_scope",
        Cause::SignInExpired => "fabric_studio.governance.cause_sign_in",
        Cause::IdentityNotSupported => "fabric_studio.governance.cause_identity",
        Cause::NotFoundOrHidden => "fabric_studio.governance.cause_not_found",
        Cause::TooManyRequests => "fabric_studio.governance.cause_throttled",
        Cause::CapacityExhausted => "fabric_studio.governance.cause_capacity",
        Cause::Unknown => "fabric_studio.governance.cause_unknown",
    })
}

fn switch_rows(switches: &[TenantSwitch], needle: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = vec![
        t("fabric_studio.governance.col_setting"),
        t("fabric_studio.governance.col_state"),
        t("fabric_studio.governance.col_setting_group"),
        t("fabric_studio.governance.col_overridable"),
    ];
    let rows = switches
        .iter()
        .filter(|s| needle.is_empty() || s.matches(needle))
        .map(|s| {
            vec![
                s.title.clone(),
                state_word(&s.state),
                s.group.clone().unwrap_or_default(),
                if s.overridable {
                    t("fabric_studio.governance.overridable")
                } else {
                    String::new()
                },
            ]
        })
        .collect();
    (headers, rows)
}

impl FabricStudioView {
    pub(super) fn load_switches(&mut self, cx: &mut Context<Self>) {
        let panel = &mut self.panels.governance;
        if panel.switches.is_loading() {
            return;
        }
        panel.rev += 1;
        panel.switch_error = None;
        if self.state.is_sample() {
            self.panels.governance.switches = Load::Ready(Pages {
                items: demo::sample_switches(),
                complete: true,
            });
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.governance.switches = Load::Loading;
            self.with_token(
                Op::Panel(Section::Governance),
                cx,
                async move |live, _progress| live.client().list_tenant_switches().await,
                |this, result, _cx| {
                    let panel = &mut this.panels.governance;
                    panel.rev += 1;
                    panel.switches = match result {
                        Ok(Ok(pages)) => Load::Ready(pages),
                        Ok(Err(e)) => {
                            panel.switch_error = Some(*e.service);
                            Load::Failed(Failure::Api(e.error))
                        }
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.governance;
        let mut col = div()
            .flex()
            .flex_col()
            .child(heading(t("fabric_studio.governance.explain_title")))
            .child(note(false, t("fabric_studio.governance.explain_note")))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .px(s(16.0))
                    .py(s(6.0))
                    .child(
                        div()
                            .flex_1()
                            .max_w(s(640.0))
                            .child(Input::new(&panel.error_input).small().cleanable(true)),
                    )
                    .child(
                        Button::new("fabric-governance-explain")
                            .small()
                            .outline()
                            .label(t("fabric_studio.governance.explain_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this
                                    .panels
                                    .governance
                                    .error_input
                                    .read(cx)
                                    .value()
                                    .to_string();
                                this.explain_error(ServiceError::parse(&text), cx)
                            })),
                    ),
            );
        col = match &panel.explained {
            None => col,
            Some(None) => col.child(note(true, t("fabric_studio.governance.explain_no_code"))),
            Some(Some(error)) => self.render_diagnosis(col, error),
        };

        col = col.child(heading(t("fabric_studio.governance.view_settings")));
        match &panel.switches {
            Load::Ready(pages) => {
                if !pages.complete {
                    col = col.child(note(
                        true,
                        tf(
                            "fabric_studio.governance.gap_cut_short",
                            &[(
                                "source",
                                t("fabric_studio.governance.view_settings").as_str(),
                            )],
                        ),
                    ));
                }
                let sig = self.governance_sig();
                let needle = sig.2.clone();
                col.child(self.governance_filter())
                    .child(grid(&panel.settings, sig, cx, || {
                        switch_rows(&pages.items, &needle)
                    }))
            }
            Load::Failed(f) => {
                col = col.child(note(true, failure_line(f)));
                match &panel.switch_error {
                    Some(error) => self.render_diagnosis(col, error),
                    None => col,
                }
            }
            other => col.child(self.governance_empty(
                other.is_loading(),
                "fabric_studio.governance.settings_empty_title",
                "fabric_studio.governance.settings_empty_body",
            )),
        }
        .into_any_element()
    }

    fn render_diagnosis(&self, mut col: Div, error: &ServiceError) -> Div {
        let switches = self.panels.governance.switches.ready();
        let found = diagnose(error, switches.map(|p| p.items.as_slice()));
        col = col.child(note(true, cause_word(found.cause))).child(note(
            false,
            t(match found.confidence {
                Basis::Documented => "fabric_studio.governance.basis_documented",
                Basis::NamedByCode => "fabric_studio.governance.basis_code_name",
                Basis::Possible => "fabric_studio.governance.basis_possible",
            }),
        ));
        if let Some(code) = &error.code {
            col = col.child(note(
                false,
                tf(
                    "fabric_studio.governance.error_code_line",
                    &[("code", code.as_str())],
                ),
            ));
        }
        if found.settings.is_empty() {
            return col;
        }
        col = col.child(note(false, t("fabric_studio.governance.settings_to_check")));
        for check in &found.settings {
            // Setting titles are Microsoft's, as the admin portal shows them.
            let state = check.state.as_ref().map_or_else(
                || t("fabric_studio.governance.setting_not_read"),
                state_word,
            );
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(s(8.0))
                    .pl(s(40.0))
                    .pr(s(16.0))
                    .py(s(2.0))
                    .child(div().text_color(Theme::text()).child(check.title))
                    .child(div().text_color(Theme::text_dim()).child(state)),
            );
        }
        col
    }
}
