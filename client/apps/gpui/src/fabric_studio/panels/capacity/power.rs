//! Pausing and resuming a capacity, with what it costs shown first.

use sqlly_fabric::capacity::arm::{ArmCapacity, PowerAction, plan};
use sqlly_fabric::capacity::cost::{self, Committed, PauseEstimate};
use sqlly_fabric::capacity::facts;
use sqlly_fabric::devops::may_have_been_applied;
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::plane::Plane;
use sqlly_fabric::write_plan::{Confirmation, ConfirmedWrite};

use super::*;
use crate::dialog::{Dialog, bullet_item, window_layer};

// The browser build has no Azure sign-in and never gets past `Failed`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum Step {
    /// Finding the capacity in Azure.
    Finding,
    Ready(ArmCapacity),
    /// Nothing was changed.
    Failed(Failure),
    /// A trial or another capacity that is no Azure resource.
    NotInAzure,
    Sending,
    /// The change was accepted; the state read last.
    Done(ArmCapacity),
    /// The change was sent and refused.
    Refused(Failure),
}

pub(super) struct PowerDialog {
    /// Answers for an earlier dialog are dropped.
    serial: u64,
    action: PowerAction,
    capacity: Capacity,
    step: Step,
    wrong_name: bool,
}

/// Whether the change may have gone through although it ended in an error.
fn power_unclear(failure: &Failure) -> bool {
    matches!(failure, Failure::Api(e) if may_have_been_applied(e))
}

fn power_error_text(failure: &Failure) -> String {
    tf(
        if power_unclear(failure) {
            "fabric_studio.capacity.power_unclear"
        } else {
            "fabric_studio.capacity.power_refused"
        },
        &[("error", failure_line(failure).as_str())],
    )
}

fn power_done_text(action: PowerAction, now: &ArmCapacity) -> String {
    let settled = match action {
        PowerAction::Pause => now.is_paused(),
        PowerAction::Resume => now.is_active(),
    };
    tf(
        if settled {
            "fabric_studio.capacity.power_done"
        } else {
            "fabric_studio.capacity.power_accepted"
        },
        &[("name", now.name.as_str()), ("state", now.state.as_str())],
    )
}

impl FabricStudioView {
    pub(super) fn open_power_dialog(
        &mut self,
        action: PowerAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.panels.capacity;
        // A change on its way keeps its dialog, so its answer is seen.
        if matches!(&state.power, Some(d) if matches!(d.step, Step::Sending)) {
            return;
        }
        let Some(capacity) = state.capacity().cloned() else {
            return;
        };
        state.next_power += 1;
        let serial = state.next_power;
        let sample_step = (self.state.mode == Mode::Sample).then(|| {
            let ix = usize::from(action == PowerAction::Resume);
            sample::arm_capacities().into_iter().nth(ix)
        });
        state.power = Some(PowerDialog {
            serial,
            action,
            capacity: capacity.clone(),
            step: match sample_step.flatten() {
                Some(found) => Step::Ready(found),
                None => Step::Finding,
            },
            wrong_name: false,
        });
        state
            .fields
            .confirm_name
            .update(cx, |input, cx| input.set_value("", window, cx));
        if self.is_live() {
            self.find_in_azure(serial, capacity.id, cx);
        }
        cx.notify();
    }

    fn set_power_step(&mut self, serial: u64, step: Step, cx: &mut Context<Self>) {
        if let Some(d) = &mut self.panels.capacity.power
            && d.serial == serial
        {
            d.step = step;
            cx.notify();
        }
    }

    /// Asks Fabric for the capacity's Azure id, then Azure for its state.
    /// Names are not used to match: two capacities can share one.
    #[cfg(not(target_arch = "wasm32"))]
    fn find_in_azure(&mut self, serial: u64, capacity_id: String, cx: &mut Context<Self>) {
        self.with_token(
            Op::Plain,
            cx,
            async move |live, _progress| {
                let client = live.client();
                client.get_capacity_azure_id(&capacity_id).await
            },
            move |this, result, cx| {
                let id = match result {
                    Ok(Ok(Some(id))) => id,
                    Ok(Ok(None)) => return this.set_power_step(serial, Step::NotInAzure, cx),
                    Ok(Err(e)) => {
                        return this.set_power_step(serial, Step::Failed(Failure::Api(e)), cx);
                    }
                    Err(f) => return this.set_power_step(serial, Step::Failed(f), cx),
                };
                this.with_token_for_scope(
                    Plane::Arm.scope(),
                    Op::Plain,
                    cx,
                    async move |live, _progress| {
                        let client = live.client_for(Plane::Arm);
                        client.get_arm_capacity(&id).await
                    },
                    move |this, result, cx| {
                        let step = match result {
                            Ok(Ok(found)) => Step::Ready(found),
                            Ok(Err(e)) => Step::Failed(Failure::Api(e)),
                            Err(f) => Step::Failed(f),
                        };
                        this.set_power_step(serial, step, cx);
                    },
                );
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn find_in_azure(&mut self, serial: u64, _capacity_id: String, cx: &mut Context<Self>) {
        self.set_power_step(serial, Step::Failed(Failure::NotAvailableLive), cx);
    }

    fn confirm_power(&mut self, cx: &mut Context<Self>) {
        let typed_name = self
            .panels
            .capacity
            .fields
            .confirm_name
            .read(cx)
            .value()
            .to_string();
        if !self.is_live() {
            return;
        }
        let Some(d) = &mut self.panels.capacity.power else {
            return;
        };
        let Step::Ready(found) = &d.step else {
            return;
        };
        let found = found.clone();
        let (serial, action) = (d.serial, d.action);
        let how = match action {
            PowerAction::Pause => Confirmation::TypedTarget(typed_name),
            PowerAction::Resume => Confirmation::Accepted,
        };
        let confirmed = match plan(&found, action) {
            Ok(plan) => plan.confirm(&how),
            Err(e) => {
                d.step = Step::Failed(Failure::Api(e));
                cx.notify();
                return;
            }
        };
        match confirmed {
            Ok(write) => {
                d.step = Step::Sending;
                self.send_power(serial, found, action, write, cx);
            }
            Err(_) => d.wrong_name = true,
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn send_power(
        &mut self,
        serial: u64,
        found: ArmCapacity,
        action: PowerAction,
        write: ConfirmedWrite,
        cx: &mut Context<Self>,
    ) {
        let change = self.sent_change(None, found.name.clone());
        self.send_change(
            Plane::Arm.scope(),
            Op::Plain,
            change,
            cx,
            async move |live, _progress| {
                let client = live.client_for(Plane::Arm);
                client.change_power(&found, action, write).await
            },
            move |result| {
                let failure = match result {
                    Ok(Ok(now)) => return (Severity::Info, power_done_text(action, now)),
                    Ok(Err(e)) => Failure::Api(e.clone()),
                    Err(f) => f.clone(),
                };
                let tone = if power_unclear(&failure) {
                    Severity::Warning
                } else {
                    Severity::Error
                };
                (tone, power_error_text(&failure))
            },
            move |this, result, cx| {
                let step = match result {
                    Ok(Ok(now)) => Step::Done(now),
                    Ok(Err(e)) => Step::Refused(Failure::Api(e)),
                    Err(f) => Step::Refused(f),
                };
                let changed = matches!(step, Step::Done(_));
                this.set_power_step(serial, step, cx);
                if changed {
                    this.reload_capacity(cx);
                }
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn send_power(
        &mut self,
        serial: u64,
        _found: ArmCapacity,
        _action: PowerAction,
        _write: ConfirmedWrite,
        cx: &mut Context<Self>,
    ) {
        self.set_power_step(serial, Step::Refused(Failure::NotAvailableLive), cx);
    }

    /// The pause priced for the size Azure reports. Committed usage comes
    /// from the events, when they are recent enough to be true.
    fn pause_estimate(
        &self,
        capacity: &Capacity,
        found: &ArmCapacity,
        cx: &App,
    ) -> Option<(PauseEstimate, CuPrice, f64)> {
        let fields = &self.panels.capacity.fields;
        let price = self.cu_price(capacity, cx)?;
        let units = sku::f_sku_units(&found.sku)?;
        let hours = typed(&fields.pause_hours, cx)?;
        let reserved = typed(&fields.reserved_units, cx).unwrap_or(0.0) as u32;
        let committed = self
            .capacity_health()
            .filter(|h| h.latest.capacity_id.eq_ignore_ascii_case(&capacity.id))
            .filter(|h| !h.is_stale(Utc::now()))
            .map(|h| Committed::from_window(&h.latest));
        let estimate = cost::pause(&price, units, reserved, hours, committed);
        Some((estimate, price, hours))
    }

    fn pause_lines(&self, capacity: &Capacity, found: &ArmCapacity, cx: &App) -> Vec<Div> {
        let Some((e, price, hours)) = self.pause_estimate(capacity, found, cx) else {
            return vec![note(t("fabric_studio.capacity.needs_price")).px(px(0.0))];
        };
        let money = |a: f64| format_amount(a, &price.currency);
        let mut out = vec![line(tf(
            "fabric_studio.capacity.pause_avoided",
            &[
                ("amount", money(e.avoided).as_str()),
                ("hours", format!("{hours}").as_str()),
            ],
        ))];
        match (e.charged, e.net()) {
            (Some((low, high)), Some((worst, best))) => {
                out.push(warning(tf(
                    "fabric_studio.capacity.pause_charge",
                    &[("low", money(low).as_str()), ("high", money(high).as_str())],
                )));
                out.push(if best <= 0.0 {
                    warning(tf(
                        "fabric_studio.capacity.pause_costs_more",
                        &[("amount", money(-best).as_str())],
                    ))
                } else {
                    line(tf(
                        "fabric_studio.capacity.pause_net",
                        &[
                            ("low", money(worst).as_str()),
                            ("high", money(best).as_str()),
                        ],
                    ))
                });
                if let Some(h) = e.break_even_hours {
                    out.push(line(tf(
                        "fabric_studio.capacity.pause_break_even",
                        &[("hours", format!("{h:.1}").as_str())],
                    )));
                }
            }
            _ => out.push(warning(t("fabric_studio.capacity.pause_charge_unknown"))),
        }
        out.push(note(self.price_basis(&price)));
        out.into_iter().map(|d| d.px(px(0.0))).collect()
    }

    pub(super) fn render_power_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let live = self.is_live();
        let state = &self.panels.capacity;
        let d = state.power.as_ref()?;
        let pause = d.action == PowerAction::Pause;
        let ready = matches!(d.step, Step::Ready(_));
        let mut body: Vec<Div> = Vec::new();
        match &d.step {
            Step::Finding => body.push(note(t("fabric_studio.capacity.power_finding"))),
            Step::Failed(f) => body.push(warning(tf(
                "fabric_studio.capacity.power_not_found",
                &[("error", failure_line(f).as_str())],
            ))),
            Step::NotInAzure => {
                body.push(warning(t("fabric_studio.capacity.power_not_in_azure")));
            }
            Step::Sending => body.push(line(t("fabric_studio.capacity.power_sending"))),
            Step::Refused(f) => body.push(warning(power_error_text(f))),
            Step::Done(now) => body.push(line(power_done_text(d.action, now))),
            Step::Ready(found) => {
                body.push(line(tf(
                    "fabric_studio.capacity.power_target",
                    &[
                        ("name", found.name.as_str()),
                        ("sku", found.sku.as_str()),
                        ("region", found.location.as_str()),
                    ],
                )));
                if pause {
                    for key in [
                        "fabric_studio.capacity.pause_stops",
                        "fabric_studio.capacity.pause_bills",
                        "fabric_studio.capacity.pause_storage",
                    ] {
                        body.push(bullet_item(t(key)).text_color(Theme::text()));
                    }
                    body.push(
                        row()
                            .px(px(0.0))
                            .child(Self::capacity_field(
                                "fabric_studio.capacity.pause_hours",
                                &state.fields.pause_hours,
                                140.0,
                            ))
                            .child(Self::capacity_field(
                                "fabric_studio.capacity.reserved_units",
                                &state.fields.reserved_units,
                                180.0,
                            )),
                    );
                    body.extend(self.pause_lines(&d.capacity, found, cx));
                    if live {
                        body.push(note(tf(
                            "fabric_studio.capacity.type_name",
                            &[("name", found.name.as_str())],
                        )));
                        body.push(
                            div()
                                .w(s(280.0))
                                .child(Input::new(&state.fields.confirm_name).small()),
                        );
                    }
                } else {
                    body.push(line(t("fabric_studio.capacity.resume_bills")));
                }
                if d.wrong_name {
                    body.push(warning(t("fabric_studio.capacity.wrong_name")));
                }
                if !live {
                    body.push(note(t("fabric_studio.capacity.sample_read_only")));
                }
            }
        }
        let title = tf(
            if pause {
                "fabric_studio.capacity.pause_title"
            } else {
                "fabric_studio.capacity.resume_title"
            },
            &[("name", d.capacity.display_name.as_str())],
        );
        let mut dialog = Dialog::new("fabric-capacity-power-dialog", |this: &mut Self| {
            &mut this.panels.capacity.power_frame
        })
        .title(title)
        .on_close(|this, _w, cx| {
            // Azure's answer to a sent change must be seen.
            let power = &mut this.panels.capacity.power;
            if !matches!(power, Some(d) if matches!(d.step, Step::Sending)) {
                *power = None;
            }
            cx.notify();
        })
        .children_body(body.into_iter().map(|b| b.py(s(3.0))))
        .leading_button(source_button(
            "fabric-capacity-pause-source",
            facts::PAUSE_URL,
        ));
        if ready && live {
            dialog = dialog
                .confirm(
                    t(if pause {
                        "fabric_studio.capacity.pause"
                    } else {
                        "fabric_studio.capacity.resume"
                    }),
                    t("fabric_studio.capacity.cancel"),
                )
                .on_confirm(|this, _w, cx| this.confirm_power(cx))
                .on_reject(|this, _w, cx| {
                    this.panels.capacity.power = None;
                    cx.notify();
                });
            if pause {
                dialog = dialog.danger();
            }
        }
        let built = dialog.build(self, window, cx);
        Some(window_layer(built, window))
    }
}
