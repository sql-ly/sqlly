//! Where the log is sent, and the Production rules.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{Context, Div, Entity, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use sqlly_services::audit_trail::forward::{self, KeyringSecrets, Status, Target, WebhookFormat};
use sqlly_services::audit_trail::rules::{Origin, Rules, Scope, UNMASK_SECONDS};
use sqlly_services::audit_trail::{AuditAction, Trail};
use sqlly_services::tool_read::ReadError;
use uuid::Uuid;

use super::{AuditTrail, Load, off_thread};
use crate::localization::{deferred, deferred_text, format, input_placeholder, text};
use crate::theme::Theme;
use crate::workbench::kit;

pub(super) struct Settings {
    /// The action the shown list was read with.
    pub(super) read_action: Option<AuditAction>,
    address: Entity<InputState>,
    token: Entity<InputState>,
    ca_file: Entity<InputState>,
    splunk: bool,
    /// The target whose removal waits for a second click.
    removing: Option<Uuid>,
    rules: Rules,
    /// The saved rules that `rules` was made from.
    loaded: Rules,
    /// Where the rules in force come from; read again with the log.
    pub(super) origin: Origin,
    row_limit: Entity<InputState>,
    seconds: Entity<InputState>,
    reason: Entity<InputState>,
}

impl Settings {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuditTrail>) -> Self {
        let input = |key: Option<&'static str>,
                     value: String,
                     window: &mut Window,
                     cx: &mut Context<AuditTrail>| {
            cx.new(|cx| {
                let mut state = InputState::new(window, cx).default_value(value);
                if let Some(key) = key {
                    state = state.placeholder(input_placeholder(window, cx, key));
                }
                state
            })
        };
        let (rules, origin) = Rules::load_with_origin(&Trail::default_location());
        let rows = rules.row_limit.map(|n| n.to_string()).unwrap_or_default();
        let seconds = rules.unmask_seconds.to_string();
        let none = String::new;
        Self {
            read_action: None,
            address: input(
                Some("workbench.audit_trail.address_placeholder"),
                none(),
                window,
                cx,
            ),
            token: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(input_placeholder(
                        window,
                        cx,
                        "workbench.audit_trail.token_placeholder",
                    ))
            }),
            ca_file: input(
                Some("workbench.audit_trail.ca_file_placeholder"),
                none(),
                window,
                cx,
            ),
            splunk: false,
            removing: None,
            loaded: rules.clone(),
            rules,
            origin,
            row_limit: input(
                Some("workbench.audit_trail.no_limit_placeholder"),
                rows,
                window,
                cx,
            ),
            seconds: input(None, seconds, window, cx),
            reason: input(
                Some("workbench.audit_trail.rules_reason_placeholder"),
                none(),
                window,
                cx,
            ),
        }
    }
}

pub(super) fn heading(title: String) -> Div {
    div()
        .pt(px(Theme::scaled(8.0)))
        .text_size(px(Theme::font_size_ratio(1.05)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(title)
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn section(title: String, summary: String) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(8.0)))
        .child(heading(title))
        .child(div().text_color(Theme::text_dim()).child(summary))
}

/// The rules as typed. `Err` names what cannot be used.
fn typed_rules(rules: &Rules, rows: &str, seconds: &str) -> Result<Rules, String> {
    let bad = || text("workbench.audit_trail.number_needed");
    let rows = rows.trim();
    Ok(Rules {
        row_limit: match rows {
            "" => None,
            rows => Some(
                rows.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(bad)?,
            ),
        },
        unmask_seconds: seconds
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| UNMASK_SECONDS.contains(n))
            .ok_or_else(bad)?,
        ..rules.clone()
    })
}

/// Save `rules`, unless the saved ones are no longer those the page was filled
/// from: this writes all of them, and would undo the other change unseen.
/// `elsewhere` says so.
fn save_over(
    trail: &Trail,
    loaded: &Rules,
    rules: Rules,
    reason: &str,
    elsewhere: String,
) -> Result<Rules, String> {
    if Rules::load_from(trail) != *loaded {
        return Err(elsewhere);
    }
    rules.save_to(trail, reason).map_err(|e| e.to_string())
}

impl AuditTrail {
    fn add_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let address = value(&self.settings.address);
        let ca_file = Some(value(&self.settings.ca_file)).filter(|f| !f.is_empty());
        let token = Some(value(&self.settings.token));
        let how = if self.settings.splunk {
            WebhookFormat::SplunkHec
        } else {
            WebhookFormat::JsonLines
        };
        let parsed = forward::parse_address(&address, ca_file.map(PathBuf::from), how, token);
        let (kind, secret) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                self.notice = Some(Err(error.to_string()));
                cx.notify();
                return;
            }
        };
        for input in [
            &self.settings.address,
            &self.settings.token,
            &self.settings.ca_file,
        ] {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
        let trail = self.trail.clone();
        self.work(cx, move || {
            forward::add_target(&trail, &KeyringSecrets, kind, secret.as_ref())
                .map(|target| {
                    vec![deferred(
                        "workbench.audit_trail.target_added",
                        &[("target", target.label())],
                    )]
                })
                .map_err(|e| e.to_string())
        });
    }

    fn remove_target(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.settings.removing != Some(id) {
            self.settings.removing = Some(id);
            cx.notify();
            return;
        }
        self.settings.removing = None;
        let trail = self.trail.clone();
        self.work(cx, move || {
            forward::remove_target(&trail, &KeyringSecrets, id)
                .map(|()| vec![deferred_text("workbench.audit_trail.target_removed")])
                .map_err(|e| e.to_string())
        });
    }

    fn send_now(&mut self, cx: &mut Context<Self>) {
        let trail = self.trail.clone();
        self.notice = None;
        let work = move |_| async move {
            let failed = |e: forward::ForwardError| ReadError::Failed(e.to_string());
            let secrets: Arc<dyn forward::SecretStore> = Arc::new(KeyringSecrets);
            let mut sent = 0;
            let mut first_error = None;
            for target in forward::load_targets(&trail).map_err(|e| failed(e.into()))? {
                // One that is down does not keep the log from the others.
                match forward::push(&trail, &target, Arc::clone(&secrets)).await {
                    Ok(count) => sent += count,
                    Err(error) => first_error = first_error.or(Some(error)),
                }
            }
            if let Some(error) = first_error {
                return Err(failed(error));
            }
            Ok::<_, ReadError>(vec![deferred(
                "workbench.audit_trail.sent_now",
                &[("count", sent)],
            )])
        };
        self.working = Some(kit::run_task(cx, work, |this, result, cx| {
            this.working = None;
            // Read again also after a failure: the target's line says why.
            let failed = result.is_err();
            this.finish(result, cx);
            if failed {
                this.read(cx);
            }
        }));
        cx.notify();
    }

    fn save_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let reason = value(&self.settings.reason);
        let rules = typed_rules(
            &self.settings.rules,
            &value(&self.settings.row_limit),
            &value(&self.settings.seconds),
        );
        let rules = match rules {
            Ok(_) if reason.is_empty() => Err(text("workbench.audit_trail.rules_reason_needed")),
            rules => rules,
        };
        let rules = match rules {
            Ok(rules) => rules,
            Err(why) => {
                self.notice = Some(Err(why));
                cx.notify();
                return;
            }
        };
        self.settings
            .reason
            .update(cx, |state, cx| state.set_value("", window, cx));
        let (trail, loaded) = (self.trail.clone(), self.settings.loaded.clone());
        let elsewhere = text("workbench.audit_trail.rules_changed_elsewhere");
        self.notice = None;
        let work = move || save_over(&trail, &loaded, rules, &reason, elsewhere);
        self.working = Some(off_thread(cx, work, |this, saved, cx| {
            this.working = None;
            if let Ok(saved) = &saved {
                this.settings.rules = saved.clone();
                this.settings.loaded = saved.clone();
            }
            let said = vec![deferred_text("workbench.audit_trail.rules_saved")];
            this.finish(saved.map(|_| said), cx);
        }));
        cx.notify();
    }

    fn render_target(
        &self,
        newest: u64,
        target: &Target,
        status: &Status,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = target.id;
        let waiting = newest.saturating_sub(status.sent_up_to());
        let confirm = self.settings.removing == Some(id);
        let state = if waiting == 0 {
            text("workbench.audit_trail.nothing_waiting")
        } else {
            format("workbench.audit_trail.waiting", &[("count", waiting)])
        };
        div()
            .flex()
            .flex_col()
            .child(
                row()
                    .child(target.label())
                    .child(div().text_color(Theme::text_dim()).child(state))
                    .child(
                        Button::new(gpui::SharedString::from(format!("audit-remove-{id}")))
                            .label(if confirm {
                                text("workbench.audit_trail.remove_confirm")
                            } else {
                                text("workbench.audit_trail.remove")
                            })
                            .disabled(self.working.is_some())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_target(id, cx);
                            })),
                    ),
            )
            .children(status.last_error.as_ref().map(|error| {
                div().text_color(Theme::error()).child(format(
                    "workbench.audit_trail.last_attempt_failed",
                    &[("error", error)],
                ))
            }))
    }

    pub(super) fn render_targets(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let busy = self.working.is_some();
        let mut targets = Vec::new();
        if let Load::Ready(log) = &self.log {
            for (target, status) in &log.delivery.targets {
                targets.push(self.render_target(log.delivery.newest, target, status, cx));
            }
        }
        let any = !targets.is_empty();
        section(
            text("workbench.audit_trail.forward_title"),
            text("workbench.audit_trail.forward_summary"),
        )
        .children(targets)
        .child(
            row()
                .child(
                    div()
                        .w(px(s(320.0)))
                        .child(Input::new(&self.settings.address)),
                )
                .child(
                    div()
                        .w(px(s(200.0)))
                        .child(Input::new(&self.settings.token)),
                )
                .child(
                    div()
                        .w(px(s(240.0)))
                        .child(Input::new(&self.settings.ca_file)),
                )
                .child(
                    Checkbox::new("audit-splunk")
                        .checked(self.settings.splunk)
                        .label(text("workbench.audit_trail.splunk"))
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.settings.splunk = *checked;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("audit-add-target")
                        .label(text("workbench.audit_trail.add_target"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.add_target(window, cx))),
                )
                .when(any, |d| {
                    d.child(
                        Button::new("audit-send-now")
                            .label(text("workbench.audit_trail.send_now"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.send_now(cx))),
                    )
                }),
        )
    }

    pub(super) fn render_rules(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let rules = &self.settings.rules;
        let number = |label: String, input: &Entity<InputState>| {
            row()
                .child(div().w(px(s(300.0))).child(label))
                .child(div().w(px(s(120.0))).child(Input::new(input)))
        };
        section(
            text("workbench.audit_trail.rules_title"),
            text("workbench.audit_trail.rules_summary"),
        )
        .children(origin_note(self.settings.origin))
        .child(
            div()
                .text_color(Theme::text_dim())
                .child(text("workbench.audit_trail.not_covered")),
        )
        .child(number(
            text("workbench.audit_trail.row_limit"),
            &self.settings.row_limit,
        ))
        .child(number(
            text("workbench.audit_trail.unmask_seconds"),
            &self.settings.seconds,
        ))
        .child(
            Checkbox::new("audit-block-export")
                .checked(rules.block_table_export)
                .label(text("workbench.audit_trail.block_table_export"))
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.settings.rules.block_table_export = *checked;
                    cx.notify();
                })),
        )
        .child(
            Checkbox::new("audit-reason-everywhere")
                .checked(rules.unmask_reason == Scope::Everywhere)
                .label(text("workbench.audit_trail.reason_everywhere"))
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.settings.rules.unmask_reason = scope(*checked);
                    cx.notify();
                })),
        )
        .child(
            Checkbox::new("audit-record-everywhere")
                .checked(rules.record_statements == Scope::Everywhere)
                .label(text("workbench.audit_trail.record_everywhere"))
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.settings.rules.record_statements = scope(*checked);
                    cx.notify();
                })),
        )
        .child(
            row()
                .child(
                    div()
                        .w(px(s(420.0)))
                        .child(Input::new(&self.settings.reason)),
                )
                .child(
                    Button::new("audit-save-rules")
                        .label(text("workbench.audit_trail.save_rules"))
                        .disabled(self.working.is_some())
                        .on_click(cx.listener(|this, _, window, cx| this.save_rules(window, cx))),
                ),
        )
    }
}

/// What to know about the rules in force before changing them.
fn origin_note(origin: Origin) -> Option<Div> {
    let (color, note) = match origin {
        Origin::Saved => return None,
        Origin::Unsaved => (
            Theme::text_dim(),
            text("workbench.audit_trail.rules_unsaved"),
        ),
        Origin::Incomplete => (
            Theme::warning(),
            text("workbench.audit_trail.rules_incomplete"),
        ),
        Origin::Unreadable => (
            Theme::error(),
            text("workbench.audit_trail.rules_unreadable"),
        ),
    };
    Some(div().text_color(color).child(note))
}

fn scope(everywhere: bool) -> Scope {
    if everywhere {
        Scope::Everywhere
    } else {
        Scope::Production
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_limit_means_none_and_a_bad_one_is_refused() {
        let rules = Rules::default();
        assert_eq!(typed_rules(&rules, " ", "60").unwrap().row_limit, None);
        assert_eq!(
            typed_rules(&rules, "500", "60").unwrap().row_limit,
            Some(500)
        );
        for (rows, seconds) in [
            ("0", "60"),
            ("-1", "60"),
            ("ten", "60"),
            ("5", ""),
            ("5", "3600"),
        ] {
            assert!(typed_rules(&rules, rows, seconds).is_err());
        }
    }

    #[test]
    fn rules_changed_in_another_window_are_not_undone() {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        let opened = Rules::load_from(&trail);
        let save = |rules| save_over(&trail, &opened, rules, "test", "elsewhere".into());
        let first = Rules {
            block_table_export: true,
            ..opened.clone()
        };
        assert_eq!(save(first.clone()).unwrap(), first);
        let second = Rules {
            unmask_seconds: 30,
            ..opened.clone()
        };
        assert_eq!(save(second), Err("elsewhere".into()));
        assert_eq!(Rules::load_from(&trail), first);
    }
}
