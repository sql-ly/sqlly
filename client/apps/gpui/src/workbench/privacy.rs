//! Privacy: the offline switch, when AI requests are shown first, every
//! feature that can contact a host, and what was sent this session.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, ClipboardItem, Context, Div, Entity, Task, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::radio::Radio;
use gpui_component::switch::Switch;
use sqlly_ai::outbound::{
    self, AiPreview, Feature, LogEntry, ModelRequest, OfflineRule, Policy, Status,
};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::ai_privacy::{
    describe, is_logged, offered_features, offline_limits, offline_text, preview_limits,
    preview_text, readable,
};
use sqlly_services::tool_read::ToolTable;

use super::{WorkbenchContext, kit};
use crate::localization;
use crate::preferences::{AiSummaryPreferences, MapPreferences, MapTileChoice};
use crate::theme::Theme;

/// Model requests listed; the log keeps more.
const REQUESTS_SHOWN: usize = 50;
const REFRESH: Duration = Duration::from_secs(2);

pub fn build(_: WorkbenchContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(PrivacyView::new).into()
}

/// What the page last drew, to redraw only on a change.
#[derive(Clone, PartialEq)]
struct Seen {
    status: Status,
    latest: Option<LogEntry>,
    requests: usize,
    latest_request: Option<SystemTime>,
    paused: Vec<(Feature, String)>,
}

impl Seen {
    fn now() -> Self {
        let requests = outbound::model_requests();
        Self {
            status: outbound::status(),
            latest: outbound::log().into_iter().next(),
            requests: requests.len(),
            latest_request: requests.first().map(|request| request.at),
            paused: outbound::paused(),
        }
    }
}

struct PrivacyView {
    seen: Seen,
    /// Read once: it lives in the system keychain.
    signed_in: bool,
    /// Why the last change could not be saved.
    save_error: Option<String>,
    features: Option<Entity<SqllyDataTable>>,
    log: Option<Entity<SqllyDataTable>>,
    requests: Vec<ModelRequest>,
    open_request: Option<(SystemTime, Entity<TextareaState>)>,
    _refresh: Task<()>,
}

impl PrivacyView {
    fn new(cx: &mut Context<Self>) -> Self {
        let refresh = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                let alive = this.update(cx, |this: &mut Self, cx| {
                    if Seen::now() != this.seen {
                        this.reload(cx);
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        let mut view = Self {
            seen: Seen::now(),
            signed_in: crate::store::session::load().is_some(),
            save_error: None,
            features: None,
            log: None,
            requests: Vec::new(),
            open_request: None,
            _refresh: refresh,
        };
        view.reload(cx);
        view
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.seen = Seen::now();
        self.features = kit::grid(&feature_table(self.signed_in), cx);
        let log = outbound::log();
        self.log = if log.is_empty() {
            None
        } else {
            kit::grid(&log_table(&log), cx)
        };
        self.requests = outbound::model_requests();
        self.requests.truncate(REQUESTS_SHOWN);
        cx.notify();
    }

    fn save(&mut self, change: impl FnOnce(&mut Policy), cx: &mut Context<Self>) {
        self.save_error = outbound::change_policy(change).err();
        self.reload(cx);
    }

    fn offline_section(&self, cx: &mut Context<Self>) -> Div {
        let status = &self.seen.status;
        let mut section = section(localization::text("workbench.privacy.offline_title")).child(
            Switch::new("privacy-offline")
                .label(localization::text("workbench.privacy.offline_switch"))
                .checked(status.policy.offline)
                .disabled(status.forced_by_environment)
                .on_click(cx.listener(|this, offline: &bool, _, cx| {
                    this.save(|policy| policy.offline = *offline, cx);
                })),
        );
        section = section
            .child(dim(localization::text("workbench.privacy.offline_note")))
            .child(dim(localization::message(offline_limits())));
        if status.forced_by_environment {
            section = section.child(dim(localization::text("workbench.privacy.offline_forced")));
        }
        if let Some(problem) = &status.problem {
            section = section.child(warning(localization::format(
                "workbench.privacy.settings_unreadable",
                &[("error", problem.as_str())],
            )));
        }
        if let Some(error) = &self.save_error {
            section = section.child(warning(localization::format(
                "workbench.privacy.save_failed",
                &[("error", error.as_str())],
            )));
        }
        section
    }

    fn preview_section(&self, cx: &mut Context<Self>) -> Div {
        let chosen = self.seen.status.policy.ai_preview;
        let mut section = section(localization::text("workbench.privacy.preview_title"))
            .child(dim(localization::text("workbench.privacy.preview_note")))
            .child(dim(localization::message(preview_limits())));
        for mode in AiPreview::ALL {
            section = section.child(
                Radio::new(mode.id())
                    .label(localization::message(preview_text(mode)))
                    .checked(mode == chosen)
                    .on_click(cx.listener(move |this, _: &bool, _, cx| {
                        this.save(|policy| policy.ai_preview = mode, cx);
                    })),
            );
        }
        section = section.child(
            div().flex().child(
                Button::new("privacy-ask-again")
                    .small()
                    .label(localization::text("workbench.privacy.ask_again"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        outbound::ask_again();
                        this.reload(cx);
                    })),
            ),
        );
        for (row, (feature, host)) in self.seen.paused.iter().enumerate() {
            let (feature, host) = (*feature, host.clone());
            let name = localization::message(describe(feature).name);
            section = section.child(
                row_of()
                    .child(localization::format(
                        "workbench.privacy.paused",
                        &[("feature", name.as_str()), ("host", host.as_str())],
                    ))
                    .child(
                        Button::new(("privacy-allow", row))
                            .small()
                            .label(localization::text("workbench.privacy.allow_session"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                outbound::allow_for_session(feature, &host);
                                this.reload(cx);
                            })),
                    ),
            );
        }
        section
    }

    fn log_section(&self, cx: &mut Context<Self>) -> Div {
        let section = section(localization::text("workbench.privacy.log_title"))
            .child(dim(localization::text("workbench.privacy.log_note")));
        let Some(log) = &self.log else {
            return section.child(localization::text("workbench.privacy.log_empty"));
        };
        section.child(grid_box(log.clone())).child(
            div().flex().child(
                Button::new("privacy-clear-log")
                    .small()
                    .label(localization::text("workbench.privacy.clear"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        outbound::clear_log();
                        outbound::clear_model_requests();
                        this.open_request = None;
                        this.reload(cx);
                    })),
            ),
        )
    }

    fn requests_section(&self, cx: &mut Context<Self>) -> Div {
        let mut section = section(localization::text("workbench.privacy.requests_title"))
            .child(dim(localization::text("workbench.privacy.requests_note")));
        if self.requests.is_empty() {
            return section.child(localization::text("workbench.privacy.requests_empty"));
        }
        for (row, request) in self.requests.iter().enumerate() {
            let open = self
                .open_request
                .as_ref()
                .filter(|(at, _)| *at == request.at)
                .map(|(_, body)| body.clone());
            section = section.child(self.request_row(row, request, open.is_some(), cx));
            if let Some(body) = open {
                section = section.child(
                    div().h(px(Theme::scaled(260.0))).child(
                        Textarea::new(&body)
                            .h_full()
                            .readonly(true)
                            .font_family(Theme::editor_font_family()),
                    ),
                );
            }
        }
        if self.seen.requests > REQUESTS_SHOWN {
            section = section.child(dim(localization::format(
                "workbench.privacy.requests_more",
                &[(
                    "count",
                    localization::count(self.seen.requests - REQUESTS_SHOWN),
                )],
            )));
        }
        section
    }

    fn request_row(
        &self,
        row: usize,
        request: &ModelRequest,
        open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = localization::message(describe(request.feature).name);
        let key = match (request.sent, request.elsewhere) {
            (true, true) => "workbench.privacy.request_sent",
            (true, false) => "workbench.privacy.request_local",
            (false, _) => "workbench.privacy.request_stopped",
        };
        let size = localization::count(request.body.len());
        let text = localization::format(
            key,
            &[
                ("time", clock(request.at).as_str()),
                ("feature", name.as_str()),
                ("host", request.host.as_str()),
                ("model", request.model.as_str()),
                ("bytes", size.as_str()),
            ],
        );
        let (at, shown, exact) = (
            request.at,
            Arc::clone(&request.body),
            Arc::clone(&request.body),
        );
        row_of()
            .child(div().flex_1().min_w_0().child(text))
            .child(
                Button::new(("privacy-body", row))
                    .small()
                    .label(localization::text(if open {
                        "workbench.privacy.hide_text"
                    } else {
                        "workbench.privacy.show_text"
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_request = if open {
                            None
                        } else {
                            let text = readable(&shown);
                            let body =
                                cx.new(|cx| TextareaState::new(window, cx).default_value(text));
                            Some((at, body))
                        };
                        cx.notify();
                    })),
            )
            .child(
                Button::new(("privacy-copy", row))
                    .small()
                    .label(localization::text("workbench.privacy.copy_exact"))
                    .on_click(move |_, _, cx: &mut App| {
                        cx.write_to_clipboard(ClipboardItem::new_string(exact.to_string()));
                    }),
            )
            .into_any_element()
    }
}

impl Render for PrivacyView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut page = kit::page(
            "workbench-privacy",
            localization::text("workbench.privacy.tab_title"),
            localization::text("workbench.privacy.summary"),
        )
        .child(self.offline_section(cx))
        .child(self.preview_section(cx));
        let features = section(localization::text("workbench.privacy.features_title"))
            .child(dim(localization::text("workbench.privacy.features_note")))
            .children(self.features.clone().map(grid_box));
        page = page.child(features);
        page.child(self.log_section(cx))
            .child(self.requests_section(cx))
    }
}

fn section(title: String) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(6.0)))
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
}

fn dim(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

fn warning(text: String) -> Div {
    div().text_color(Theme::warning()).child(text)
}

fn row_of() -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn grid_box(grid: Entity<SqllyDataTable>) -> Div {
    div().h(px(Theme::scaled(320.0))).w_full().child(grid)
}

fn clock(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(at)
        .format("%H:%M:%S")
        .to_string()
}

fn table(columns: &[&str], rows: Vec<Vec<String>>) -> ToolTable {
    ToolTable {
        columns: columns
            .iter()
            .map(|key| ResultColumn {
                name: localization::text(key),
                data_type: "varchar".to_string(),
                nullable: true,
            })
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(CellValue::String).collect())
            .collect(),
        truncated: false,
    }
}

fn feature_table(signed_in: bool) -> ToolTable {
    let rows = offered_features()
        .map(|feature| {
            let info = describe(feature);
            let (state, host) = state_of(feature, signed_in);
            vec![
                localization::message(info.name),
                localization::text(state.key()),
                host.or(info.hosts.map(str::to_string))
                    .unwrap_or_else(|| localization::text("workbench.privacy.host_yours")),
                localization::message(info.sends),
                localization::message(offline_text(feature)),
                localization::text(if is_logged(feature) {
                    "workbench.privacy.yes"
                } else {
                    "workbench.privacy.no"
                }),
            ]
        })
        .collect();
    table(
        &[
            "workbench.privacy.column_feature",
            "workbench.privacy.column_state",
            "workbench.privacy.column_host",
            "workbench.privacy.column_sends",
            "workbench.privacy.column_offline",
            "workbench.privacy.column_logged",
        ],
        rows,
    )
}

fn log_table(log: &[LogEntry]) -> ToolTable {
    let rows = log
        .iter()
        .map(|entry| {
            vec![
                clock(entry.last),
                localization::message(describe(entry.feature).name),
                entry.target.clone(),
                localization::text(if entry.sent {
                    "workbench.privacy.sent"
                } else {
                    "workbench.privacy.stopped"
                }),
                localization::count(entry.times as usize),
            ]
        })
        .collect();
    table(
        &[
            "workbench.privacy.column_time",
            "workbench.privacy.column_feature",
            "workbench.privacy.column_host",
            "workbench.privacy.column_result",
            "workbench.privacy.column_times",
        ],
        rows,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Runs on its own while the app is in use.
    On,
    /// Only after the user starts it.
    WhenUsed,
    Off,
    /// This edition of the app does not contain it.
    NotInBuild,
    StoppedOffline,
}

impl State {
    fn key(self) -> &'static str {
        match self {
            Self::On => "workbench.privacy.state_on",
            Self::WhenUsed => "workbench.privacy.state_when_used",
            Self::Off => "workbench.privacy.state_off",
            Self::NotInBuild => "workbench.privacy.state_not_in_build",
            Self::StoppedOffline => "workbench.privacy.state_stopped",
        }
    }

    fn on_if(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }
}

/// Whether a feature is on now, and the host from the user's settings.
fn state_of(feature: Feature, signed_in: bool) -> (State, Option<String>) {
    let (state, host) = configured_state(feature, signed_in);
    let local = host.as_deref().is_some_and(outbound::is_this_computer);
    let stopped = match feature.offline_rule() {
        // macOS itself goes on asking the App Store for purchases.
        _ if feature == Feature::AppStore => false,
        OfflineRule::LocalOnly => !local,
        OfflineRule::Stopped => true,
        OfflineRule::Connection | OfflineRule::NotCovered => false,
    };
    let runs = matches!(state, State::On | State::WhenUsed);
    if runs && stopped && outbound::offline() {
        return (State::StoppedOffline, host);
    }
    (state, host)
}

fn configured_state(feature: Feature, signed_in: bool) -> (State, Option<String>) {
    let ollama = || host_of(&crate::query_ai_summary::local_runtime_base_url());
    let sqlly_app = |state| match crate::distribution::is_standalone() {
        true => State::NotInBuild,
        false => state,
    };
    match feature {
        Feature::AiChat => {
            let config = crate::cloud_ai::load_ai_profiles();
            let active = config
                .active_profile_id
                .as_ref()
                .and_then(|id| config.profiles.iter().find(|profile| &profile.id == id));
            let host = match active {
                Some(profile) => host_of(&profile.base_url).or_else(|| Some(profile.name.clone())),
                None => ollama(),
            };
            (State::WhenUsed, host)
        }
        Feature::AiAutocomplete => {
            use crate::fim_completion::{FimBackend, FimPreferences};
            let fim = FimPreferences::load();
            let host = match fim.backend {
                FimBackend::LocalOllama => host_of(&fim.effective_ollama_base_url()),
                FimBackend::CloudProfile => crate::cloud_ai::load_ai_profiles()
                    .profiles
                    .into_iter()
                    .find(|profile| Some(&profile.id) == fim.cloud_profile_id.as_ref())
                    .map(|profile| host_of(&profile.base_url).unwrap_or(profile.name)),
            };
            (State::on_if(fim.enabled), host)
        }
        Feature::AiSummary => (State::on_if(AiSummaryPreferences::load().enabled), ollama()),
        Feature::AiReview => (State::WhenUsed, ollama()),
        Feature::AiDecision => {
            let config = crate::decision_ai::load_decision_ai_config();
            (State::on_if(config.enabled), host_of(&config.base_url))
        }
        Feature::AgentCli => {
            if crate::distribution::can_launch_user_programs() {
                (State::WhenUsed, None)
            } else {
                (State::NotInBuild, None)
            }
        }
        Feature::McpServers => {
            let servers = crate::mcp_settings::load_servers();
            let any = servers.iter().any(|server| server.enabled);
            (if any { State::WhenUsed } else { State::Off }, None)
        }
        Feature::MapTiles => {
            let state = match MapPreferences::load().tiles {
                MapTileChoice::Allowed => State::WhenUsed,
                MapTileChoice::Ask | MapTileChoice::Declined => State::Off,
            };
            (state, None)
        }
        Feature::Updates => {
            let state = if crate::distribution::checks_for_updates() {
                State::On
            } else {
                State::NotInBuild
            };
            (state, None)
        }
        Feature::Account => {
            // Signed in, the license is checked again now and then.
            let state = if signed_in {
                State::On
            } else {
                State::WhenUsed
            };
            (sqlly_app(state), None)
        }
        Feature::AppStore => {
            let state = if crate::distribution::is_app_store() {
                State::On
            } else {
                State::NotInBuild
            };
            (state, None)
        }
        Feature::Feedback => (sqlly_app(State::WhenUsed), None),
        Feature::ICloudSync => {
            let state = if crate::icloud_sync::is_offered() {
                State::on_if(crate::icloud_sync::is_enabled())
            } else {
                State::NotInBuild
            };
            (state, None)
        }
        Feature::AiEmbeddings
        | Feature::AiSetup
        | Feature::ModelDownload
        | Feature::MediaFetch
        | Feature::ComponentDownload
        | Feature::DuckDbExtensions
        | Feature::CloudDiscovery
        | Feature::PublicIp
        | Feature::Webhooks
        | Feature::AuditCopies
        | Feature::TeamLibrary
        | Feature::CloudStorage
        | Feature::Fabric
        | Feature::CloudSignIn
        | Feature::SecretManager
        | Feature::RelayConnection
        | Feature::TeamServer
        | Feature::ReportServer
        | Feature::DatabaseConnection => (State::WhenUsed, None),
    }
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim())
        .ok()?
        .host_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_lists_every_feature_with_no_blank_cell() {
        let table = feature_table(false);
        assert_eq!(table.rows.len(), offered_features().count());
        for row in &table.rows {
            assert_eq!(row.len(), table.columns.len());
            for cell in row {
                assert!(
                    matches!(cell, CellValue::String(text) if !text.trim().is_empty()),
                    "{row:?}"
                );
            }
        }
    }

    #[test]
    fn hosts_come_without_path_or_credentials() {
        assert_eq!(
            host_of("https://user:pw@api.example.com/v1?key=x").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(host_of("not a url"), None);
    }
}
