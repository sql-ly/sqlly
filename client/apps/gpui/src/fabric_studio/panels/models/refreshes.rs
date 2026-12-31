//! Refresh history of a model, starting and cancelling a refresh, and the
//! refresh totals of a capacity.

#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::devops::may_have_been_applied;
use sqlly_fabric::models::refreshes::{
    ModelRefresh, RefreshError, RefreshRequest, RefreshSchedule, RefreshState, Refreshable,
    SHARED_DAILY_LIMIT, counted_last_day, refreshes_to_csv, refreshes_to_markdown,
};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::models::refreshes::{StartError, cancel_plan, refresh_plan};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::plane::Plane;
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::write_plan::Confirmation;

use super::*;
use crate::dialog::{Dialog, window_layer};

pub(super) struct HistoryView {
    pub history: Vec<ModelRefresh>,
    /// `None` when the schedule could not be read; the history still shows.
    pub schedule: Option<RefreshSchedule>,
    pub read_at: DateTime<Utc>,
}

pub(super) struct CapacityView {
    pub rows: Vec<Refreshable>,
    pub complete: bool,
    pub read_at: DateTime<Utc>,
}

/// What the open dialog asks about.
#[derive(Clone)]
pub(super) enum Pending {
    Start {
        key: ResourceKey,
        limit: RefreshLimit,
        used: usize,
    },
    Cancel {
        key: ResourceKey,
        request_id: String,
    },
}

/// What came of the last start or cancel.
pub(super) enum Outcome {
    Started,
    /// No clear answer: it may be running.
    Unclear(String),
    NotStarted(String),
    Cancelled,
    NotCancelled(String),
    /// No clear answer: it may be cancelled.
    CancelUnclear(String),
}

impl Outcome {
    fn text(&self) -> (Severity, String) {
        let because = |key: &str, reason: &String| tf(key, &[("reason", reason)]);
        match self {
            Self::Started => (Severity::Info, t("fabric_studio.models.started")),
            Self::Cancelled => (Severity::Info, t("fabric_studio.models.cancel_sent")),
            Self::Unclear(e) => (
                Severity::Warning,
                because("fabric_studio.models.start_unclear", e),
            ),
            Self::NotStarted(e) => (
                Severity::Error,
                because("fabric_studio.models.start_refused", e),
            ),
            Self::CancelUnclear(e) => (
                Severity::Warning,
                because("fabric_studio.models.cancel_unclear", e),
            ),
            Self::NotCancelled(e) => (
                Severity::Error,
                because("fabric_studio.models.cancel_failed", e),
            ),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn of_start<T>(result: &Result<Result<T, StartError>, Failure>) -> Self {
        match result {
            Ok(Ok(_)) => Self::Started,
            Ok(Err(StartError::MaybeStarted(e))) => Self::Unclear(api_error_line(e)),
            Ok(Err(StartError::Refused(e))) => Self::NotStarted(api_error_line(e)),
            // No token, so nothing was sent.
            Err(f) => Self::NotStarted(failure_line(f)),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn of_cancel<T>(result: &Result<Result<T, ApiError>, Failure>) -> Self {
        match result {
            Ok(Ok(_)) => Self::Cancelled,
            Ok(Err(e)) if may_have_been_applied(e) => Self::CancelUnclear(api_error_line(e)),
            Ok(Err(e)) => Self::NotCancelled(api_error_line(e)),
            Err(f) => Self::NotCancelled(failure_line(f)),
        }
    }
}

fn state_text(state: &RefreshState) -> String {
    t(match state {
        RefreshState::Queued => "fabric_studio.models.state_queued",
        RefreshState::InProgress => "fabric_studio.models.state_running",
        RefreshState::Completed => "fabric_studio.models.state_completed",
        RefreshState::Failed => "fabric_studio.models.state_failed",
        RefreshState::TimedOut => "fabric_studio.models.state_timed_out",
        RefreshState::Cancelled => "fabric_studio.models.state_cancelled",
        RefreshState::Disabled => "fabric_studio.models.state_disabled",
        RefreshState::Unknown(raw) => return raw.clone(),
    })
}

/// How the refresh was started; a word this app does not know is shown as
/// the service sent it.
fn kind_text(kind: &str) -> String {
    t(match kind {
        "Scheduled" => "fabric_studio.models.kind_scheduled",
        "OnDemand" => "fabric_studio.models.kind_on_demand",
        "ViaApi" | "ViaEnhancedApi" => "fabric_studio.models.kind_api",
        _ => return kind.to_string(),
    })
}

fn history_grid_set(view: &HistoryView) -> crate::tool_dialog::ToolQuerySet {
    let columns = vec![
        text_column("fabric_studio.models.col_status"),
        text_column("fabric_studio.models.col_kind"),
        text_column("fabric_studio.models.col_start"),
        text_column("fabric_studio.models.col_end"),
        number_column("fabric_studio.models.col_seconds"),
        number_column("fabric_studio.models.col_attempts"),
        text_column("fabric_studio.models.col_error"),
        text_column("fabric_studio.models.col_request"),
    ];
    let rows = view
        .history
        .iter()
        .map(|r| {
            let seconds = r.duration_secs(view.read_at);
            vec![
                CellValue::String(state_text(&r.state)),
                CellValue::String(kind_text(&r.kind)),
                time_cell(r.start),
                time_cell(r.end),
                seconds.map_or(CellValue::Null, CellValue::I64),
                number_cell(Some(r.attempts.len() as u64)),
                text_cell(r.failure().map(RefreshError::text)),
                text_cell(r.request_id.clone()),
            ]
        })
        .collect();
    crate::tool_dialog::ToolQuerySet { columns, rows }
}

fn capacity_grid_set(view: &CapacityView) -> crate::tool_dialog::ToolQuerySet {
    let columns = vec![
        text_column("fabric_studio.models.col_workspace"),
        text_column("fabric_studio.models.col_model"),
        number_column("fabric_studio.models.col_refreshes"),
        number_column("fabric_studio.models.col_failures"),
        number_column("fabric_studio.models.col_average_seconds"),
        number_column("fabric_studio.models.col_median_seconds"),
        text_column("fabric_studio.models.col_last_status"),
        text_column("fabric_studio.models.col_start"),
    ];
    let seconds = |v: Option<f64>| number_cell(v.map(|v| v.round().max(0.0) as u64));
    let rows = view
        .rows
        .iter()
        .map(|r| {
            vec![
                text_cell(r.workspace_name.clone()),
                CellValue::String(r.name.clone()),
                number_cell(r.refresh_count),
                number_cell(r.refresh_failures),
                seconds(r.average_secs),
                seconds(r.median_secs),
                text_cell(r.last.as_ref().map(|l| state_text(&l.state))),
                time_cell(r.last.as_ref().and_then(|l| l.start)),
            ]
        })
        .collect();
    crate::tool_dialog::ToolQuerySet { columns, rows }
}

fn schedule_text(schedule: Option<&RefreshSchedule>) -> String {
    match schedule {
        None => t("fabric_studio.models.schedule_unknown"),
        Some(s) if !s.enabled => t("fabric_studio.models.schedule_off"),
        Some(s) => tf(
            "fabric_studio.models.schedule_on",
            &[
                ("times", s.times.join(", ")),
                ("days", s.days.join(", ")),
                ("zone", s.time_zone.clone().unwrap_or_else(|| "UTC".into())),
            ],
        ),
    }
}

fn limit_text(limit: RefreshLimit, used: usize) -> String {
    let key = match limit {
        RefreshLimit::Shared => "fabric_studio.models.limit_shared",
        RefreshLimit::Dedicated => return t("fabric_studio.models.limit_dedicated"),
        RefreshLimit::Unknown => "fabric_studio.models.limit_unknown",
    };
    tf(key, &[("used", used), ("limit", SHARED_DAILY_LIMIT)])
}

impl FabricStudioView {
    pub(super) fn load_model_refreshes(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        if matches!(self.panels.models.refreshes.get(&key), Some(Load::Loading)) {
            return;
        }
        self.load_model_capacities(cx);
        if self.state.is_sample() {
            let read_at = Utc::now();
            let view = HistoryView {
                history: sample_models::sample_refresh_history(&key, read_at),
                schedule: Some(sample_models::sample_refresh_schedule()),
                read_at,
            };
            self.panels.models.refreshes.insert(key, Load::Ready(view));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels
                .models
                .refreshes
                .insert(key.clone(), Load::Loading);
            let asked = key.clone();
            self.with_token_for_scope(
                Plane::PowerBi.scope(),
                Op::Panel(Section::Models),
                cx,
                async move |live, _progress| {
                    let client = live.client_for(Plane::PowerBi);
                    let history = client.model_refresh_history(&asked).await?;
                    let schedule = client.model_refresh_schedule(&asked).await.ok();
                    Ok::<_, ApiError>((history, schedule))
                },
                move |this, result, _cx| {
                    let load = match result {
                        Ok(Ok((history, schedule))) => Load::Ready(HistoryView {
                            history,
                            schedule,
                            read_at: Utc::now(),
                        }),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.panels.models.refreshes.insert(key, load);
                },
            );
            cx.notify();
        }
    }

    pub(super) fn load_model_capacity_refreshes(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self
            .state
            .selected
            .as_ref()
            .and_then(|key| self.model_capacity_id(key))
        else {
            return;
        };
        if matches!(
            self.panels.models.capacity_refreshes.get(&id),
            Some(Load::Loading)
        ) {
            return;
        }
        if self.state.is_sample() {
            let read_at = Utc::now();
            let view = CapacityView {
                rows: sample_models::sample_refreshables(read_at),
                complete: true,
                read_at,
            };
            self.panels
                .models
                .capacity_refreshes
                .insert(id, Load::Ready(view));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels
                .models
                .capacity_refreshes
                .insert(id.clone(), Load::Loading);
            let asked = id.clone();
            self.with_token_for_scope(
                Plane::PowerBi.scope(),
                Op::Panel(Section::Models),
                cx,
                async move |live, _progress| {
                    let client = live.client_for(Plane::PowerBi);
                    client.capacity_refreshables(&asked).await
                },
                move |this, result, _cx| {
                    let load = match result {
                        Ok(Ok(listing)) => Load::Ready(CapacityView {
                            rows: listing.items,
                            complete: listing.complete,
                            read_at: Utc::now(),
                        }),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.panels.models.capacity_refreshes.insert(id, load);
                },
            );
            cx.notify();
        }
    }

    fn ask_model_refresh(&mut self, pending: Pending, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.models.pending = Some(pending);
        self.panels.models.dialog_frame = DialogFrame::new_auto(Theme::scaled(DIALOG_WIDTH));
        window.focus(&self.panels.models.dialog_focus, cx);
        cx.notify();
    }

    fn close_model_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.models.pending = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// The user confirmed the open dialog: sends that one change, once.
    fn confirm_model_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.panels.models.pending.take();
        window.focus(&self.focus_handle, cx);
        cx.notify();
        if self.panels.models.sending || !matches!(self.state.mode, Mode::Live { .. }) {
            return;
        }
        match pending {
            Some(Pending::Start { key, limit, .. }) => {
                self.send_model_refresh(key, RefreshRequest::for_limit(limit), cx);
            }
            Some(Pending::Cancel { key, request_id }) => {
                self.send_model_cancel(key, request_id, cx)
            }
            None => {}
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn send_model_refresh(&mut self, _: ResourceKey, _: RefreshRequest, _: &mut Context<Self>) {}

    #[cfg(target_arch = "wasm32")]
    fn send_model_cancel(&mut self, _: ResourceKey, _: String, _: &mut Context<Self>) {}

    #[cfg(not(target_arch = "wasm32"))]
    fn send_model_refresh(
        &mut self,
        key: ResourceKey,
        request: RefreshRequest,
        cx: &mut Context<Self>,
    ) {
        let plan = refresh_plan(&key, &self.item_name(&key), &request);
        let Ok(write) = plan.confirm(&Confirmation::Accepted) else {
            return;
        };
        self.panels.models.sending = true;
        self.panels.models.outcome = None;
        let change = self.sent_change(Some(&key.workspace_id), self.item_name(&key));
        self.send_change(
            Plane::PowerBi.scope(),
            Op::Panel(Section::Models),
            change,
            cx,
            async move |live, _progress| {
                live.client_for(Plane::PowerBi)
                    .start_model_refresh(write)
                    .await
            },
            |result| Outcome::of_start(result).text(),
            move |this, result, cx| {
                this.panels.models.sending = false;
                let outcome = Outcome::of_start(&result);
                let read_again = matches!(outcome, Outcome::Started | Outcome::Unclear(_));
                this.panels.models.outcome = Some((key.clone(), outcome));
                if read_again {
                    this.load_model_refreshes(key, cx);
                }
            },
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn send_model_cancel(&mut self, key: ResourceKey, request_id: String, cx: &mut Context<Self>) {
        let plan = cancel_plan(&key, &self.item_name(&key), &request_id);
        let Ok(write) = plan.confirm(&Confirmation::Accepted) else {
            return;
        };
        self.panels.models.sending = true;
        self.panels.models.outcome = None;
        let change = self.sent_change(Some(&key.workspace_id), self.item_name(&key));
        self.send_change(
            Plane::PowerBi.scope(),
            Op::Panel(Section::Models),
            change,
            cx,
            async move |live, _progress| {
                live.client_for(Plane::PowerBi).send_write_once(write).await
            },
            |result| Outcome::of_cancel(result).text(),
            move |this, result, cx| {
                this.panels.models.sending = false;
                let outcome = Outcome::of_cancel(&result);
                this.panels.models.outcome = Some((key.clone(), outcome));
                this.load_model_refreshes(key, cx);
            },
        );
    }

    fn copy_model_refreshes(&mut self, key: &ResourceKey, markdown: bool, cx: &mut Context<Self>) {
        let Some(view) = self.panels.models.refreshes.get(key).and_then(Load::ready) else {
            return;
        };
        let name = self.item_name(key);
        let text = if markdown {
            refreshes_to_markdown(&name, &view.history, view.read_at)
        } else {
            refreshes_to_csv(&name, &view.history, view.read_at)
        };
        self.copy(text, "fabric_studio.notices.copied", cx);
    }

    fn render_model_refresh_outcome(&self, key: &ResourceKey) -> Option<Div> {
        let (_, outcome) = self
            .panels
            .models
            .outcome
            .as_ref()
            .filter(|(of, _)| of == key)?;
        Some(match outcome.text() {
            (Severity::Info, text) => dim_line(text),
            (_, text) => warning_line(text),
        })
    }

    /// Why a refresh cannot be started right now.
    fn model_refresh_blocker(&self, history: &[ModelRefresh]) -> Option<String> {
        let models = &self.panels.models;
        if self.state.is_sample() {
            Some(t("fabric_studio.models.blocked_sample"))
        } else if models.sending {
            Some(t("fabric_studio.models.blocked_sending"))
        } else if history.iter().any(|r| r.state.is_running()) {
            Some(t("fabric_studio.models.blocked_running"))
        } else if models.capacities.is_loading() {
            Some(t("fabric_studio.models.blocked_capacity"))
        } else {
            None
        }
    }

    pub(super) fn render_model_refreshes(
        &self,
        model: &Item,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = model.key.clone();
        let load = self.panels.models.refreshes.get(&key);
        let view = match load {
            Some(Load::Ready(view)) => view,
            Some(Load::Loading) => {
                return self.render_center_state(
                    AppIcon::Loading,
                    t("fabric_studio.models.loading_refreshes"),
                    String::new(),
                    None,
                );
            }
            Some(Load::Failed(f)) => {
                let failure = self.render_failure(f, RetryTarget::Panel(Section::Models), cx);
                // A start whose answer got lost must stay visible even when
                // the history cannot be read.
                return match self.render_model_refresh_outcome(&key) {
                    Some(line) => tab_page(tab_top().child(line), failure),
                    None => failure,
                };
            }
            Some(Load::NotLoaded) | None => {
                let load_key = key.clone();
                return self.render_center_state(
                    ICON,
                    t("fabric_studio.models.refreshes_title"),
                    t("fabric_studio.models.refreshes_body"),
                    Some(primary_button(
                        Button::new("fabric-models-load")
                            .small()
                            .label(t("fabric_studio.models.load_refreshes"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_model_refreshes(load_key.clone(), cx);
                            })),
                        false,
                    )),
                );
            }
        };
        let limit = self.model_refresh_limit(&key);
        let used = counted_last_day(&view.history, view.read_at);
        let blocker = self.model_refresh_blocker(&view.history);
        let copy = |id: &'static str, label: &str, markdown: bool, cx: &mut Context<Self>| {
            let key = key.clone();
            Button::new(id)
                .small()
                .outline()
                .label(t(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.copy_model_refreshes(&key, markdown, cx);
                }))
        };
        let start = {
            let key = key.clone();
            Button::new("fabric-models-refresh")
                .small()
                .label(t("fabric_studio.models.refresh_now"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let key = key.clone();
                    this.ask_model_refresh(Pending::Start { key, limit, used }, window, cx);
                }))
        };
        let again = {
            let key = key.clone();
            Button::new("fabric-models-reload")
                .small()
                .outline()
                .label(t("fabric_studio.models.reload"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.load_model_refreshes(key.clone(), cx);
                }))
        };
        let cancel = view
            .history
            .iter()
            .find(|r| r.can_cancel())
            .and_then(|r| r.request_id.clone())
            .filter(|_| !self.state.is_sample())
            .map(|request_id| {
                let key = key.clone();
                Button::new("fabric-models-cancel")
                    .small()
                    .outline()
                    .disabled(self.panels.models.sending)
                    .label(t("fabric_studio.models.cancel_refresh"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let pending = Pending::Cancel {
                            key: key.clone(),
                            request_id: request_id.clone(),
                        };
                        this.ask_model_refresh(pending, window, cx);
                    }))
            });
        let newest_failure = view
            .history
            .iter()
            .find(|r| !r.state.is_running())
            .filter(|r| r.state.is_failure());
        let top = tab_top()
            .child(
                button_row()
                    .child(primary_button(start, blocker.is_some()))
                    .children(blocker.map(disabled_reason))
                    .children(cancel)
                    .child(again)
                    .child(div().flex_1())
                    .child(copy(
                        "fabric-models-copy-csv",
                        "fabric_studio.health.copy_csv",
                        false,
                        cx,
                    ))
                    .child(copy(
                        "fabric-models-copy-md",
                        "fabric_studio.health.copy_markdown",
                        true,
                        cx,
                    )),
            )
            .children(self.render_model_refresh_outcome(&key))
            .child(dim_line(limit_text(limit, used)))
            .child(dim_line(schedule_text(view.schedule.as_ref())))
            .child(dim_line(tf(
                "fabric_studio.models.history_scope",
                &[
                    ("count", view.history.len().to_string()),
                    ("time", utc(view.read_at)),
                ],
            )))
            .children(newest_failure.map(render_failed_attempts));
        if view.history.is_empty() {
            return tab_page(
                top,
                self.render_pane_empty(t("fabric_studio.models.no_refreshes"), String::new()),
            );
        }
        let signature = (
            self.generation,
            key.item_id.clone(),
            view.read_at,
            crate::localization::chrome_revision(),
        );
        let grid = self.panels.models.history_grid.get_or_build(signature, || {
            crate::tool_dialog::build_result_grid(&history_grid_set(view), cx)
        });
        tab_page(top, div().size_full().children(grid).into_any_element())
    }

    pub(super) fn render_model_capacity_refreshes(
        &self,
        model: &Item,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(id) = self.model_capacity_id(&model.key) else {
            return self.render_center_state(
                ICON,
                t("fabric_studio.models.no_capacity_title"),
                t("fabric_studio.models.no_capacity_body"),
                None,
            );
        };
        let button = |label: &str, cx: &mut Context<Self>| {
            Button::new("fabric-models-capacity-load")
                .small()
                .label(t(label))
                .on_click(cx.listener(|this, _, _, cx| this.load_model_capacity_refreshes(cx)))
        };
        let view = match self.panels.models.capacity_refreshes.get(&id) {
            Some(Load::Ready(view)) => view,
            Some(Load::Loading) => {
                return self.render_center_state(
                    AppIcon::Loading,
                    t("fabric_studio.models.loading_refreshes"),
                    String::new(),
                    None,
                );
            }
            Some(Load::Failed(f)) => {
                return self.render_failure(f, RetryTarget::Panel(Section::Models), cx);
            }
            Some(Load::NotLoaded) | None => {
                let load = button("fabric_studio.models.load_refreshes", cx);
                return self.render_center_state(
                    ICON,
                    t("fabric_studio.models.capacity_title"),
                    t("fabric_studio.models.capacity_body"),
                    Some(primary_button(load, false)),
                );
            }
        };
        let scope = tf(
            "fabric_studio.models.capacity_scope",
            &[
                ("count", view.rows.len().to_string()),
                ("time", utc(view.read_at)),
            ],
        );
        let top = tab_top()
            .child(
                button_row()
                    .child(button("fabric_studio.models.reload", cx).outline())
                    .child(dim_line(scope)),
            )
            .when(!view.complete, |d| {
                d.child(warning_line(t("fabric_studio.models.capacity_partial")))
            });
        let signature = (
            self.generation,
            id,
            view.read_at,
            crate::localization::chrome_revision(),
        );
        let grid = self
            .panels
            .models
            .capacity_grid
            .get_or_build(signature, || {
                crate::tool_dialog::build_result_grid(&capacity_grid_set(view), cx)
            });
        tab_page(top, div().size_full().children(grid).into_any_element())
    }

    pub(super) fn render_model_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pending = self.panels.models.pending.clone()?;
        let (Pending::Start { key, .. } | Pending::Cancel { key, .. }) = &pending;
        let workspace = self
            .state
            .inventory
            .ready()
            .and_then(|inv| inv.workspace(&key.workspace_id))
            .map(|ws| ws.display_name.clone())
            .unwrap_or_else(|| key.workspace_id.clone());
        let target = tf(
            "fabric_studio.models.dialog_target",
            &[("model", self.item_name(key)), ("workspace", workspace)],
        );
        let (title, confirm, lines) = match &pending {
            Pending::Start { limit, used, .. } => {
                let mut lines = vec![
                    dim_line(t("fabric_studio.models.dialog_start_effect")),
                    dim_line(limit_text(*limit, *used)),
                ];
                if *limit != RefreshLimit::Dedicated {
                    lines.push(dim_line(t("fabric_studio.models.dialog_no_cancel")));
                }
                if *limit == RefreshLimit::Shared && *used >= SHARED_DAILY_LIMIT {
                    lines.push(warning_line(t("fabric_studio.models.dialog_over_limit")));
                }
                (
                    "fabric_studio.models.dialog_start_title",
                    "fabric_studio.models.refresh_now",
                    lines,
                )
            }
            Pending::Cancel { .. } => (
                "fabric_studio.models.dialog_cancel_title",
                "fabric_studio.models.cancel_refresh",
                vec![dim_line(t("fabric_studio.models.dialog_cancel_effect"))],
            ),
        };
        let focus = self.panels.models.dialog_focus.clone();
        let dialog = Dialog::new("fabric-models-dialog", |this: &mut Self| {
            &mut this.panels.models.dialog_frame
        })
        .title(t(title))
        .confirm(t(confirm), t("fabric_studio.models.dialog_keep"))
        .track_focus(&focus)
        .on_confirm(|this, window, cx| this.confirm_model_dialog(window, cx))
        .on_reject(|this, window, cx| this.close_model_dialog(window, cx))
        .on_close(|this, window, cx| this.close_model_dialog(window, cx))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(s(8.0))
                .child(
                    div()
                        .whitespace_normal()
                        .font_weight(FontWeight::MEDIUM)
                        .child(target),
                )
                .children(lines),
        )
        .build(self, window, cx);
        Some(window_layer(dialog, window))
    }
}

/// The attempts of the newest finished refresh when it failed. An attempt
/// without an end time says so.
fn render_failed_attempts(refresh: &ModelRefresh) -> Div {
    let lines = refresh.attempts.iter().map(|a| {
        let end = a
            .end
            .map_or_else(|| t("fabric_studio.models.attempt_open"), utc);
        let line = tf(
            "fabric_studio.models.attempt_line",
            &[
                ("number", a.number.map_or("?".into(), |n| n.to_string())),
                ("kind", a.kind.clone().unwrap_or_else(|| "?".into())),
                ("start", a.start.map_or("?".into(), utc)),
                ("end", end),
            ],
        );
        let error = a.error.as_ref().map(RefreshError::text);
        dim_line(match error {
            Some(error) => format!("{line}  {error}"),
            None => line,
        })
    });
    let error = refresh
        .failure()
        .map(RefreshError::text)
        .unwrap_or_else(|| t("fabric_studio.models.no_reason"));
    div()
        .flex()
        .flex_col()
        .gap(s(2.0))
        .child(warning_line(tf(
            "fabric_studio.models.last_failed",
            &[("reason", error)],
        )))
        .children(lines)
}
