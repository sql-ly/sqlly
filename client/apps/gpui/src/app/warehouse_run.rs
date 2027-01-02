//! The run-time side of cloud warehouses: the question before a stopped
//! Databricks warehouse is woken, and the BigQuery estimate beside Run. The
//! rules live in [`crate::warehouse_start`] and [`crate::bigquery_estimate`].

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;

use super::execute::{BufferSqlInput, ExecuteOrigin, ParamRegion};
use super::*;
use crate::bigquery_estimate::{self, DryRunEstimator, EstimateState};
use crate::warehouse_start::{self, StartChecks, StartReason, WarehouseStateProbe};

type HeldRun = Box<dyn FnOnce(&mut AppView, bool, &mut Context<AppView>)>;

fn held_run(
    profile: ConnectionProfile,
    then: impl FnOnce(&mut AppView, ConnectionProfile, &mut Context<AppView>) + 'static,
) -> HeldRun {
    Box::new(move |app, allow_start, cx| {
        #[cfg(not(target_arch = "wasm32"))]
        let profile = if allow_start {
            sqlly_engines::databricks::allow_warehouse_start(&profile)
        } else {
            profile
        };
        #[cfg(target_arch = "wasm32")]
        let _ = allow_start;
        then(app, profile, cx);
    })
}

/// A run held until the user answers. `run` holds exactly what was asked to
/// run, so editing the tab meanwhile changes nothing.
pub(crate) struct PendingWarehouseStart {
    tab_id: String,
    connection: String,
    reason: StartReason,
    run: HeldRun,
}

/// One row in the interactive local cloud profile discovery modal. Native
/// only: profile discovery reads local CLI config files, which the browser
/// build can't reach, so the modal never opens there.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct CloudDiscoveryRow {
    pub(crate) profile: sqlly_core::cloud_profile_discovery::DiscoveredCloudProfile,
    pub(crate) selected: bool,
    pub(crate) already_exists: bool,
}

/// Interactive review state for locally discovered cloud warehouse profiles.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct CloudProfileDiscoveryModal {
    pub(crate) rows: Vec<CloudDiscoveryRow>,
}

#[derive(Default)]
pub(crate) struct WarehouseRuns {
    /// Both are `None` until the engine layer supplies them: then no estimate
    /// is shown, and every Databricks run asks first.
    estimator: Option<Arc<dyn DryRunEstimator>>,
    probe: Option<Arc<dyn WarehouseStateProbe>>,
    checks: StartChecks,
    questions: Vec<PendingWarehouseStart>,
    estimate: EstimateState,
    estimate_task: Option<Task<()>>,
    /// Connections that signed in during this session. Their profiles carry no
    /// token, so this is what says an estimate would not need a sign-in.
    signed_in: std::collections::HashSet<uuid::Uuid>,
    /// Tab that currently holds a BigQuery dry-run inline error diagnostic, so
    /// switching connections or getting a clean dry-run clears it reliably.
    dry_run_diag_tab: Option<String>,
    /// Cached live roles and warehouses for interactive toolbar switchers.
    pub(crate) toolbar_cache: crate::app::warehouse_controls::WarehouseToolbarCache,
    /// Open state for the Discover Local Cloud Profiles review modal.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) discovery_modal: Option<CloudProfileDiscoveryModal>,
}

impl AppView {
    /// Sign a warehouse connection in, then run `then`. Called from
    /// [`Self::with_entra_sql_token`], the choke point of every connect and run.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn with_warehouse_sign_in(
        &mut self,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, ConnectionProfile, &mut Context<Self>) + 'static,
    ) {
        self.set_status(
            StatusLevel::Busy,
            crate::localization::format("warehouse.sign_in.status", &[("name", &profile.name)]),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = crate::warehouse_sign_in::ensure(profile).await;
            let _ = this.update(cx, |app, cx| match outcome {
                Ok(profile) => {
                    app.warehouse_runs.signed_in.insert(profile.id.0);
                    if let Some(token) = profile.runtime_cloud_iam_token.clone() {
                        app.sidebar.update(cx, |s, cx| {
                            s.set_runtime_cloud_iam_token(profile.id.0, token, cx);
                        });
                    }
                    then(app, profile, cx);
                }
                Err(message) => {
                    app.warehouse_runs.estimate.retarget(None);
                    app.set_status(StatusLevel::Error, crate::localization::message(message));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Supply the BigQuery dry run. Call once, when the workbench is built.
    pub(crate) fn set_dry_run_estimator(&mut self, estimator: Arc<dyn DryRunEstimator>) {
        self.warehouse_runs.estimator = Some(estimator);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Supply the Databricks state read. Call once, when the workbench is
    /// built.
    pub(crate) fn set_warehouse_state_probe(&mut self, probe: Arc<dyn WarehouseStateProbe>) {
        self.warehouse_runs.probe = Some(probe);
    }

    /// Turn off a tab's timed refresh when its engine bills per run. Returns
    /// whether it was refused.
    pub(super) fn refuse_warehouse_auto_refresh(
        &mut self,
        tab_idx: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(reason) = self
            .active_profile
            .as_ref()
            .and_then(|p| crate::capabilities::auto_refresh(p.database_type).reason())
        else {
            return false;
        };
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.auto_refresh_secs = None;
            let results = tab.results.clone();
            results.update(cx, |view, cx| view.set_auto_refresh_secs(None, cx));
        }
        self.set_status(StatusLevel::Info, reason);
        cx.notify();
        true
    }

    /// Call `then` once running on `profile` cannot wake a warehouse behind
    /// the user's back: at once for every other connection, after a state
    /// read or the user's answer for Databricks.
    pub(super) fn with_running_warehouse(
        &mut self,
        profile: ConnectionProfile,
        tab_id: String,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, ConnectionProfile, &mut Context<Self>) + 'static,
    ) {
        if let Some(tab_idx) = self.tab_index_by_id(&tab_id)
            && let Some(tab) = self.tabs.get(tab_idx)
        {
            let cents_per_tib = match &profile.warehouse {
                Some(sqlly_core::warehouse::WarehouseSettings::BigQuery(bq))
                    if profile.database_type == sqlly_core::DatabaseType::BigQuery =>
                {
                    bq.cents_per_tib
                }
                _ => None,
            };
            let results = tab.results.clone();
            results.update(cx, |view, _| view.set_bigquery_cents_per_tib(cents_per_tib));
        }
        if !warehouse_start::needs_check(&profile) {
            then(self, profile, cx);
            return;
        }
        // The run passed its change review; only this question is left.
        if self
            .pending
            .mutation_review
            .as_ref()
            .is_some_and(|review| review.tab_id == tab_id)
        {
            self.pending.mutation_review = None;
        }
        let connection = profile.name.clone();
        let token = self.warehouse_runs.checks.begin(&tab_id);
        let Some(probe) = self.warehouse_runs.probe.clone() else {
            let run = held_run(profile, then);
            self.resolve_warehouse_state(tab_id, token, connection, Err(None), run, cx);
            return;
        };
        self.set_status(
            StatusLevel::Busy,
            crate::localization::text("warehouse.start.checking"),
        );
        cx.notify();
        let answer = crate::tokio_handle().spawn(probe.state(profile.clone()));
        let run = held_run(profile, then);
        let timeout = cx
            .background_executor()
            .timer(warehouse_start::STATE_TIMEOUT);
        cx.spawn(async move |this, cx| {
            let state = match futures::future::select(Box::pin(answer), Box::pin(timeout)).await {
                futures::future::Either::Left((Ok(answer), _)) => answer.map_err(Some),
                _ => Err(None),
            };
            let _ = this.update(cx, |app, cx| {
                app.resolve_warehouse_state(tab_id, token, connection, state, run, cx);
            });
        })
        .detach();
    }

    fn resolve_warehouse_state(
        &mut self,
        tab_id: String,
        token: u64,
        connection: String,
        state: Result<String, Option<sqlly_core::DisplayMessage>>,
        run: HeldRun,
        cx: &mut Context<Self>,
    ) {
        if !self.warehouse_runs.checks.finish(&tab_id, token)
            || self.tab_index_by_id(&tab_id).is_none()
        {
            return;
        }
        let Some(reason) = warehouse_start::reason_to_ask(state) else {
            run(self, false, cx);
            return;
        };
        self.warehouse_runs
            .questions
            .retain(|question| question.tab_id != tab_id);
        self.warehouse_runs.questions.push(PendingWarehouseStart {
            tab_id,
            connection,
            reason,
            run,
        });
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("warehouse.start.waiting"),
        );
        cx.notify();
    }

    fn answer_warehouse_start(&mut self, start: bool, cx: &mut Context<Self>) {
        if self.warehouse_runs.questions.is_empty() {
            return;
        }
        let question = self.warehouse_runs.questions.remove(0);
        if start {
            (question.run)(self, true, cx);
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            self.reject_mcp_pending_write_if_tab(&question.tab_id, "warehouse start declined");
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("warehouse.start.not_run"),
            );
        }
        cx.notify();
    }

    pub(super) fn render_warehouse_start_question(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let question = self.warehouse_runs.questions.first()?;
        let lead = crate::localization::format(
            "warehouse.start.connection",
            &[("connection_name", question.connection.as_str())],
        );
        let reason = question.reason.text();
        let line = |text: String| {
            div()
                .text_size(px(Theme::font_size_ratio(0.87)))
                .text_color(Theme::text())
                .whitespace_normal()
                .child(text)
        };
        Some(
            Dialog::new("warehouse-start", |this: &mut Self| {
                this.dialog_frames.get("warehouse-start", || {
                    DialogFrame::new_auto(Theme::scaled(480.0))
                })
            })
            .title(crate::localization::text("warehouse.start.title"))
            .use_default_close(false)
            .dismiss_on_scrim_click(true)
            .on_close(|this, _window, cx| this.answer_warehouse_start(false, cx))
            .child(line(lead))
            .child(line(reason))
            .child(line(crate::localization::text("warehouse.start.billing")))
            .button(
                Button::new("warehouse-start-cancel")
                    .label(crate::localization::text("warehouse.start.cancel"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.answer_warehouse_start(false, cx);
                    })),
            )
            .button(
                Button::new("warehouse-start-run")
                    .label(crate::localization::text("warehouse.start.start_and_run"))
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.answer_warehouse_start(true, cx);
                    })),
            )
            .build(self, window, cx)
            .into_any_element(),
        )
    }

    /// Scan local cloud warehouse CLI/tool configs and open the reviewable
    /// Discover Local Cloud Profiles modal.
    pub(super) fn open_cloud_profile_discovery_modal(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if crate::connection::connections_are_proxied() {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("connections.management.proxy_save_read_only"),
                );
                cx.notify();
                return;
            }
            let discovery = sqlly_core::cloud_profile_discovery::discover_local_cloud_profiles();
            let store = crate::connection::ConnectionStore::global();
            let existing: std::collections::HashSet<String> = store
                .list()
                .iter()
                .map(|p| {
                    sqlly_core::dedupe_key(
                        p.database_type,
                        &p.server,
                        p.port,
                        p.database.as_deref(),
                    )
                })
                .collect();
            let rows = discovery
                .profiles
                .into_iter()
                .map(|profile| {
                    let parsed = &profile.connection.parsed;
                    let port = parsed.port.unwrap_or_else(|| {
                        if parsed.engine == sqlly_core::DatabaseType::Redshift {
                            5439
                        } else {
                            443
                        }
                    });
                    let key = sqlly_core::dedupe_key(
                        parsed.engine,
                        &parsed.server,
                        port,
                        parsed.database.as_deref(),
                    );
                    let already_exists = existing.contains(&key);
                    CloudDiscoveryRow {
                        profile,
                        selected: !already_exists,
                        already_exists,
                    }
                })
                .collect();
            self.warehouse_runs.discovery_modal = Some(CloudProfileDiscoveryModal { rows });
            cx.notify();
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.set_status(
                StatusLevel::Info,
                crate::browser_preview::unavailable(&crate::localization::text(
                    "warehouse.discovery.unavailable_feature",
                )),
            );
            cx.notify();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn import_selected_cloud_profiles(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.warehouse_runs.discovery_modal.take() else {
            return;
        };
        let connections: Vec<sqlly_core::ImportedConnection> = modal
            .rows
            .into_iter()
            .filter(|row| row.selected)
            .map(|row| row.profile.connection)
            .collect();
        if connections.is_empty() {
            cx.notify();
            return;
        }
        let preview = sqlly_core::ToolImportPreview {
            connections,
            ..Default::default()
        };
        let store = crate::connection::ConnectionStore::global();
        let existing: std::collections::HashSet<String> = store
            .list()
            .iter()
            .map(|p| {
                sqlly_core::dedupe_key(p.database_type, &p.server, p.port, p.database.as_deref())
            })
            .collect();
        let (mut bundle, skipped) = sqlly_core::preview_to_bundle(&preview, &existing);
        let projects = store.projects();
        sqlly_core::tool_import::keep_existing_projects(
            &mut bundle,
            projects.iter().map(|project| project.name.as_str()),
        );
        let imported = store.import_bundle(&bundle);
        let skipped_count = skipped.len();
        if imported > 0 {
            self.sidebar.update(cx, |s, cx| s.refresh_connections(cx));
            if let Some(cm) = self.overlays.connection_management.clone() {
                cm.update(cx, |view, cx| view.refresh_tree(cx));
            }
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(
                if imported == 1 {
                    "warehouse.discovery.imported_singular"
                } else {
                    "warehouse.discovery.imported_plural"
                },
                &[
                    ("imported", &imported.to_string()),
                    ("skipped", &skipped_count.to_string()),
                ],
            ),
        );
        cx.notify();
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn render_cloud_profile_discovery_modal(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn render_cloud_profile_discovery_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let modal = self.warehouse_runs.discovery_modal.as_ref()?;
        let s = Theme::scaled;
        let selected_count = modal.rows.iter().filter(|r| r.selected).count();
        let total_count = modal.rows.len();

        let body: gpui::AnyElement = if modal.rows.is_empty() {
            div()
                .py(px(s(16.0)))
                .text_size(px(Theme::font_size_ratio(0.9)))
                .text_color(Theme::text_dim())
                .whitespace_normal()
                .child(crate::localization::text("warehouse.discovery.empty"))
                .into_any_element()
        } else {
            let row_elements: Vec<gpui::AnyElement> =
                modal
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let name = row.profile.connection.name.clone();
                        let engine = row.profile.connection.parsed.engine.display_name();
                        let source = row.profile.source.label();
                        let path = row
                            .profile
                            .source_path
                            .as_ref()
                            .map(|p| display_with_home_tilde(p));
                        let notes =
                            (!row.profile.notes.is_empty()).then(|| row.profile.notes.join(" · "));
                        let checked = row.selected;
                        let already_exists = row.already_exists;

                        let badge = |text: String| {
                            div()
                                .px(px(s(6.0)))
                                .py(px(s(1.0)))
                                .rounded(px(s(4.0)))
                                .bg(Theme::panel_bg())
                                .border_1()
                                .border_color(Theme::border())
                                .text_size(px(Theme::font_size_ratio(0.8)))
                                .text_color(Theme::text_dim())
                                .child(text)
                        };

                        div()
                            .px(px(s(8.0)))
                            .py(px(s(6.0)))
                            .rounded(px(s(6.0)))
                            .border_1()
                            .border_color(Theme::border())
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(s(8.0)))
                            .child(
                                // Nudged down so the box centres on the name/badge line.
                                div().pt(px(s(3.0))).child(
                                    Checkbox::new(SharedString::from(format!(
                                        "cloud-discovery-row-{index}"
                                    )))
                                    .checked(checked)
                                    .disabled(already_exists)
                                    .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                        if let Some(m) =
                                            this.warehouse_runs.discovery_modal.as_mut()
                                            && let Some(r) = m.rows.get_mut(index)
                                        {
                                            r.selected = *next;
                                            cx.notify();
                                        }
                                    })),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(s(3.0)))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(s(6.0)))
                                            .child(
                                                div()
                                                    .text_size(px(Theme::font_size()))
                                                    .text_color(Theme::text())
                                                    .child(name),
                                            )
                                            .child(badge(engine.to_string()))
                                            .child(badge(source.to_string()))
                                            .children(already_exists.then(|| {
                                                badge(crate::localization::text(
                                                    "warehouse.discovery.already_saved",
                                                ))
                                            })),
                                    )
                                    .children(path.map(|p| {
                                        div()
                                            .text_size(px(Theme::font_size_ratio(0.82)))
                                            .text_color(Theme::text_dim())
                                            .whitespace_normal()
                                            .child(p)
                                    }))
                                    .children(notes.map(|n| {
                                        div()
                                            .text_size(px(Theme::font_size_ratio(0.82)))
                                            .text_color(Theme::text_dim())
                                            .whitespace_normal()
                                            .child(n)
                                    })),
                            )
                            .into_any_element()
                    })
                    .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(s(8.0)))
                        .child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.85)))
                                .text_color(Theme::text_dim())
                                .child(crate::localization::format(
                                    "warehouse.discovery.selected_summary",
                                    &[
                                        ("selected", &selected_count.to_string()),
                                        ("total", &total_count.to_string()),
                                    ],
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(s(6.0)))
                                .child(
                                    Button::new("cloud-discovery-select-all")
                                        .outline()
                                        .xsmall()
                                        .label(crate::localization::text(
                                            "warehouse.discovery.select_all",
                                        ))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(m) =
                                                this.warehouse_runs.discovery_modal.as_mut()
                                            {
                                                for r in &mut m.rows {
                                                    if !r.already_exists {
                                                        r.selected = true;
                                                    }
                                                }
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("cloud-discovery-clear")
                                        .outline()
                                        .xsmall()
                                        .label(crate::localization::text(
                                            "warehouse.discovery.clear_selection",
                                        ))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(m) =
                                                this.warehouse_runs.discovery_modal.as_mut()
                                            {
                                                for r in &mut m.rows {
                                                    r.selected = false;
                                                }
                                                cx.notify();
                                            }
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("cloud-discovery-list")
                        .max_h(px(s(360.0)))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(s(6.0)))
                        .children(row_elements),
                )
                .into_any_element()
        };

        Some(
            Dialog::new("cloud-profile-discovery", |this: &mut Self| {
                this.dialog_frames.get("cloud-profile-discovery", || {
                    DialogFrame::new_auto(Theme::scaled(640.0))
                })
            })
            .title(crate::localization::text("warehouse.discovery.title"))
            .use_default_close(false)
            .dismiss_on_scrim_click(true)
            .on_close(|this, _window, cx| {
                this.warehouse_runs.discovery_modal = None;
                cx.notify();
            })
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.87)))
                    .text_color(Theme::text_dim())
                    .whitespace_normal()
                    .child(crate::localization::text("warehouse.discovery.subtitle")),
            )
            .child(body)
            .button(
                Button::new("cloud-discovery-cancel")
                    .label(crate::localization::text("warehouse.discovery.cancel"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.warehouse_runs.discovery_modal = None;
                        cx.notify();
                    })),
            )
            .button(
                Button::new("cloud-discovery-import")
                    .label(crate::localization::text(
                        "warehouse.discovery.import_selected",
                    ))
                    .primary()
                    .disabled(selected_count == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        #[cfg(not(target_arch = "wasm32"))]
                        this.import_selected_cloud_profiles(cx);
                        #[cfg(target_arch = "wasm32")]
                        {
                            this.warehouse_runs.discovery_modal = None;
                            cx.notify();
                        }
                    })),
            )
            .build(self, window, cx)
            .into_any_element(),
        )
    }

    /// The key of what Run would send now, or `None` when nothing may be
    /// estimated. Built from revisions, not text: this runs on every frame.
    fn estimate_target(&self, cx: &gpui::App) -> Option<u64> {
        self.warehouse_runs.estimator.as_ref()?;
        let profile = self.active_profile.as_ref()?;
        let signed_in = bigquery_estimate::can_estimate(profile)
            || (bigquery_estimate::is_bigquery(profile)
                && self.warehouse_runs.signed_in.contains(&profile.id.0));
        if !signed_in {
            return None;
        }
        let tab = self.tabs.get(self.active_tab)?;
        if tab.is_tool_tab() || tab.snapshot_only || tab.proc_mode.enabled {
            return None;
        }
        let editor = tab.editor.read(cx);
        let mut text = std::collections::hash_map::DefaultHasher::new();
        tab.id.hash(&mut text);
        editor.content_revision().hash(&mut text);
        editor.selection_range().hash(&mut text);
        if self.toolbar.run_current_statement {
            editor.cursor().hash(&mut text);
        }
        tab.query_params.values().hash(&mut text);
        Some(bigquery_estimate::estimate_key(profile, text.finish()))
    }

    /// The SQL Run would send, without Run's messages: a half-filled form or
    /// an empty buffer simply has no estimate.
    fn estimate_sql(
        &self,
        cx: &gpui::App,
    ) -> Option<(ConnectionProfile, String, String, usize, u64)> {
        let profile = self.active_profile.clone()?;
        let tab = self.tabs.get(self.active_tab)?;
        let editor = tab.editor.read(cx);
        let revision = editor.content_revision();
        let origin = ExecuteOrigin::UserRun;
        let (sql, start) = super::execute::resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &origin,
            proc_mode_active: false,
            selection_range: editor.selection_range(),
            buffer_text: editor.text(),
            cursor_offset: editor.cursor(),
            run_current_statement: self.toolbar.run_current_statement,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: editor.database_type().family(),
        });
        if sql.trim().is_empty() {
            return None;
        }
        let sql = super::execute::apply_query_param_substitution(
            &origin,
            false,
            &sql,
            editor.text(),
            ParamRegion {
                start,
                detect_placeholders: self.detect_query_placeholders(),
            },
            profile.database_type,
            &tab.query_params.values(),
        )
        .ok()?;
        Some((profile, sql, tab.id.clone(), start, revision))
    }

    fn clear_bigquery_dry_run_diagnostic(&mut self, cx: &mut Context<Self>) {
        let Some(tab_id) = self.warehouse_runs.dry_run_diag_tab.take() else {
            return;
        };
        if let Some(idx) = self.tab_index_by_id(&tab_id)
            && let Some(tab) = self.tabs.get(idx)
        {
            let editor = tab.editor.clone();
            editor.update(cx, |e, cx| e.clear_execution_error(cx));
        }
    }

    fn apply_bigquery_dry_run_diagnostic(
        &mut self,
        tab_id: &str,
        start_offset: usize,
        revision: u64,
        sql: &str,
        error: &bigquery_estimate::EstimateError,
        cx: &mut Context<Self>,
    ) {
        let Some((line_1based, col_1based)) = error.position else {
            self.clear_bigquery_dry_run_diagnostic(cx);
            return;
        };
        let Some((rel_start, rel_end)) =
            bigquery_estimate::dry_run_error_span(sql, line_1based, col_1based)
        else {
            self.clear_bigquery_dry_run_diagnostic(cx);
            return;
        };
        let Some(idx) = self.tab_index_by_id(tab_id) else {
            return;
        };
        let Some(tab) = self.tabs.get(idx) else {
            return;
        };
        let editor = tab.editor.clone();
        if editor.read(cx).content_revision() != revision {
            return;
        }
        let text = editor.read(cx).text().to_string();
        let clamped_start = start_offset.saturating_add(rel_start).min(text.len());
        let clamped_end = start_offset
            .saturating_add(rel_end)
            .min(text.len())
            .max(clamped_start);
        let line = text[..clamped_start].matches('\n').count();
        let message = crate::localization::message(error.message.clone());
        let diagnostic = crate::editor::ValidationDiagnostic {
            severity: crate::editor::DiagnosticSeverity::Error,
            source: crate::editor::DiagnosticSource::Execution,
            message: message.lines().next().unwrap_or(&message).to_string(),
            line,
            identifier: None,
            start_byte: clamped_start,
            end_byte: clamped_end,
            explainer: None,
            fix: None,
        };
        editor.update(cx, |e, cx| e.set_execution_error(diagnostic, cx));
        self.warehouse_runs.dry_run_diag_tab = Some(tab_id.to_string());
    }

    /// Start, restart or drop the estimate when what Run would send changed.
    /// Called from render, so every way of changing the text is covered.
    pub(super) fn sync_bigquery_estimate(&mut self, cx: &mut Context<Self>) {
        let target = self.estimate_target(cx);
        let generation = self.warehouse_runs.estimate.retarget(target);
        let Some(generation) = generation else {
            if target.is_none() {
                self.warehouse_runs.estimate_task = None;
                self.clear_bigquery_dry_run_diagnostic(cx);
            }
            return;
        };
        self.warehouse_runs.estimate_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(bigquery_estimate::DEBOUNCE)
                .await;
            let request = this.update(cx, |app, cx| {
                if !app.warehouse_runs.estimate.is_current(generation) {
                    return None;
                }
                let request = app
                    .estimate_sql(cx)
                    .zip(app.warehouse_runs.estimator.clone());
                if request.is_none() {
                    app.warehouse_runs.estimate.skip(generation);
                    app.clear_bigquery_dry_run_diagnostic(cx);
                    cx.notify();
                }
                request
            });
            let Ok(Some(((profile, sql, tab_id, start_offset, revision), estimator))) = request
            else {
                return;
            };
            let sql_for_diag = sql.clone();
            let answer = crate::tokio_handle()
                .spawn(estimator.estimate(profile, sql))
                .await;
            let _ = this.update(cx, |app, cx| {
                if !app.warehouse_runs.estimate.is_current(generation) {
                    return;
                }
                match answer {
                    Ok(answer) => {
                        match &answer {
                            Ok(_) => app.clear_bigquery_dry_run_diagnostic(cx),
                            Err(err) => app.apply_bigquery_dry_run_diagnostic(
                                &tab_id,
                                start_offset,
                                revision,
                                &sql_for_diag,
                                err,
                                cx,
                            ),
                        }
                        app.warehouse_runs.estimate.accept(generation, answer);
                    }
                    Err(_) => {
                        app.clear_bigquery_dry_run_diagnostic(cx);
                        app.warehouse_runs.estimate.skip(generation);
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(super) fn render_bigquery_estimate(&self) -> Option<gpui::AnyElement> {
        let view = self
            .warehouse_runs
            .estimate
            .view(self.active_profile.as_ref()?)?;
        Some(
            div()
                .id("bigquery-estimate")
                .flex_shrink_0()
                .px(px(Theme::scaled(6.0)))
                .text_size(px(Theme::font_size_ratio(0.87)))
                .text_color(if view.over_cap {
                    Theme::warning()
                } else {
                    Theme::text_dim()
                })
                .app_tooltip_text(view.detail)
                .child(view.label)
                .into_any_element(),
        )
    }
}

/// Shows a discovered config path with the home folder as `~`, so the list
/// reads `~/.dbt/profiles.yml` instead of a long absolute path.
fn display_with_home_tilde(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    if let Some(home) = home
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}
