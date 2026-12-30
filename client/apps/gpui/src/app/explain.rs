use super::*;

fn split_clickhouse_param_envelope(sql: &str) -> (&str, &str) {
    const PREFIX: &str = "/* sqlly:ch_params ";
    if let Some(rest) = sql.strip_prefix(PREFIX)
        && let Some(end) = rest.find("*/")
    {
        let header_end = PREFIX.len() + end + 2;
        let tail = &sql[header_end..];
        let ws = tail.len() - tail.trim_start_matches(' ').len();
        return (&sql[..header_end + ws], &sql[header_end + ws..]);
    }
    ("", sql)
}

pub(super) use sqlly_services::plan_capture::collect_plan_documents;

/// A popup-menu entry that captures a plan. When `unavailable` carries the
/// plan capability's reason the entry is disabled and the reason is printed
/// under the label (gpui-component menu items have no tooltip), so the menu
/// explains itself instead of silently doing nothing.
pub(super) fn gated_plan_menu_item(
    label: impl Into<SharedString>,
    unavailable: Option<String>,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> PopupMenuItem {
    let label = label.into();
    let Some(reason) = unavailable else {
        return PopupMenuItem::new(label).on_click(on_click);
    };
    PopupMenuItem::element(move |_window, _cx| {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(label.clone())
            .child(
                div()
                    .max_w(px(Theme::scaled(280.0)))
                    .whitespace_normal()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(reason.clone()),
            )
    })
    .disabled(true)
}

struct PlanCaptureRequest {
    profile: sqlly_core::ConnectionProfile,
    results: Entity<crate::results::ResultsView>,
    kind: crate::execution_plan_view::PlanKind,
    plan_dialect: sqlly_services::plans::PlanDialect,
    opts: sqlly_services::plans::ExplainOptions,
    plan_sql: String,
    sql: String,
    result_label: String,
}

impl AppView {
    pub(super) fn handle_execution_plan_viewer(
        &mut self,
        _action: &ExecutionPlanViewer,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.explain_active_query(cx);
    }

    pub(super) fn handle_estimated_plan_viewer(
        &mut self,
        _action: &EstimatedPlanViewer,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.explain_estimated_query(cx);
    }

    /// Why the Explain affordance is unavailable right now, or `None` when it
    /// can run. Drives the toolbar button's disabled tooltip and the status
    /// message shown when the shortcut fires without a usable connection.
    pub(super) fn execution_plan_unavailable_reason(
        &self,
        kind: crate::execution_plan_view::PlanKind,
    ) -> Option<String> {
        let Some(profile) = self.active_profile.as_ref() else {
            return Some(crate::localization::text("shell.plans.connect_database"));
        };
        crate::capabilities::plan_unavailable_reason(profile.database_type, kind)
    }

    /// Push the active engine's plan-capture gate into every tab's results
    /// view, so the plan pane's Re-capture button and empty state reflect the
    /// connection. Called each frame; exits in O(tabs) with zero allocations
    /// when the engine, tab set, and UI language have not changed.
    pub(super) fn sync_plan_capture_gate(&mut self, cx: &mut Context<Self>) {
        use std::hash::{Hash as _, Hasher as _};
        let engine = self.active_profile.as_ref().map(|p| p.database_type);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.tabs.len().hash(&mut hasher);
        for tab in &self.tabs {
            tab.results.entity_id().hash(&mut hasher);
        }
        let tabs_sig = hasher.finish();
        let chrome_rev = crate::localization::chrome_revision();
        let sync_key = (engine, tabs_sig, chrome_rev);
        if self.last_plan_gate_sync == Some(sync_key) {
            return;
        }
        self.last_plan_gate_sync = Some(sync_key);
        let gate = crate::capabilities::PlanCaptureGate::for_engine(engine);
        for tab in &self.tabs {
            if tab.results.read(cx).plan_capture_gate() != &gate {
                let gate = gate.clone();
                tab.results
                    .update(cx, |results, cx| results.set_plan_capture_gate(gate, cx));
            }
        }
    }

    /// Status-bar fallback for the (capability-guarded, so unexpected) case
    /// where an engine reports plans available but has no plan dialect —
    /// never leave a plan shortcut silently doing nothing.
    fn report_missing_plan_dialect(
        &mut self,
        db: sqlly_lang::sqlmodel::DatabaseType,
        cx: &mut Context<Self>,
    ) {
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(
                "shell.plans.unsupported_engine",
                &[("engine", db.display_name())],
            ),
        );
        cx.notify();
    }

    /// Capture the active editor's ACTUAL execution plan (the statement
    /// runs). ⌘L and the Explain button land here.
    pub(super) fn explain_active_query(&mut self, cx: &mut Context<Self>) {
        self.explain_query_kind(crate::execution_plan_view::PlanKind::Actual, cx);
    }

    /// Capture the ESTIMATED plan — the optimizer is asked, the statement
    /// never executes. SQL Server captures via batch-isolated SHOWPLAN_XML;
    /// PostgreSQL via EXPLAIN without ANALYZE; MySQL/SQLite plan captures
    /// never execute regardless.
    pub(super) fn explain_estimated_query(&mut self, cx: &mut Context<Self>) {
        self.explain_query_kind(crate::execution_plan_view::PlanKind::Estimated, cx);
    }

    /// Capture the active editor's execution plan into the results-area plan
    /// pane, as `kind` (estimated vs actual).
    pub(super) fn explain_query_kind(
        &mut self,
        kind: crate::execution_plan_view::PlanKind,
        cx: &mut Context<Self>,
    ) {
        use crate::execution_plan_view::PlanKind;
        use sqlly_services::plans::PlanDialect;

        if self.keeps_plan_from_other_connection(self.active_tab, cx) {
            return;
        }

        let Some(profile) = self.active_profile.clone() else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.plans.connect_server"),
            );
            cx.notify();
            return;
        };
        if let Some(reason) = self.execution_plan_unavailable_reason(kind) {
            self.set_status(StatusLevel::Info, reason);
            cx.notify();
            return;
        }
        let Some(tab) = self.tabs.get(self.active_tab) else {
            self.set_status(
                StatusLevel::Error,
                crate::localization::text("shell.plans.no_active_tab"),
            );
            cx.notify();
            return;
        };
        if tab.editor.read(cx).text().trim().is_empty() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.plans.no_sql"),
            );
            cx.notify();
            return;
        }
        let results = tab.results.clone();
        // A capture is already running for this tab — launching another would
        // race the same pane. The in-flight capture wins.
        if results.read(cx).is_capturing_execution_plan(cx) {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.plans.capture_in_progress"),
            );
            cx.notify();
            return;
        }
        let Some(plan_dialect) = sqlly_services::plan_dialect(profile.database_type) else {
            self.report_missing_plan_dialect(profile.database_type, cx);
            return;
        };
        let Some(raw_sql) = self.buffer_sql_with_params(self.active_tab, profile.database_type, cx)
        else {
            return;
        };
        let (param_envelope, sql_body) = split_clickhouse_param_envelope(&raw_sql);
        if self.refuse_several_statements(&profile, plan_dialect, sql_body, cx) {
            return;
        }
        let sql = sql_body.to_string();
        let opts = self.effective_explain_options(&profile, kind);
        // Without `ANALYZE` the server only estimates, so the pane says so.
        let kind = match plan_dialect {
            PlanDialect::Postgres | PlanDialect::MySql | PlanDialect::MariaDb
                if !opts.executes_statement(plan_dialect, true) =>
            {
                PlanKind::Estimated
            }
            _ => kind,
        };
        let explain_body = sqlly_services::plans::explain_sql_with_options(
            plan_dialect,
            &opts,
            kind == PlanKind::Actual,
            &sql,
        );
        let plan_sql = if param_envelope.is_empty() {
            explain_body
        } else {
            format!("{param_envelope}{explain_body}")
        };
        self.capture_plan_sql(
            PlanCaptureRequest {
                profile,
                results,
                kind,
                plan_dialect,
                opts,
                plan_sql,
                sql,
                result_label: match kind {
                    PlanKind::Actual => crate::localization::text("shell.plans.actual_label"),
                    PlanKind::Estimated => crate::localization::text("shell.plans.estimated_label"),
                },
            },
            cx,
        );
    }

    /// `EXPLAIN` covers the first statement and the server runs the others, so
    /// more than one is refused. SQL Server plans the whole batch.
    fn refuse_several_statements(
        &mut self,
        profile: &sqlly_core::ConnectionProfile,
        plan_dialect: sqlly_services::plans::PlanDialect,
        sql: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let refused = !matches!(plan_dialect, sqlly_services::plans::PlanDialect::SqlServer)
            && !sqlly_intel::query::safety::is_single_statement_for(profile.database_type, sql);
        if refused {
            self.set_status(
                StatusLevel::Error,
                crate::localization::text("shell.plans.explain_single_statement_only"),
            );
            cx.notify();
        }
        refused
    }

    pub(crate) fn explain_with_preset(
        &mut self,
        preset: sqlly_services::plans::ExplainPreset,
        cx: &mut Context<Self>,
    ) {
        use crate::execution_plan_view::PlanKind;
        match preset {
            sqlly_services::plans::ExplainPreset::Actual => self.explain_active_query(cx),
            sqlly_services::plans::ExplainPreset::Estimated => self.explain_estimated_query(cx),
            sqlly_services::plans::ExplainPreset::Profile => {
                if self.keeps_plan_from_other_connection(self.active_tab, cx) {
                    return;
                }
                let Some(profile) = self.active_profile.clone() else {
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.plans.profile_connect_server"),
                    );
                    cx.notify();
                    return;
                };
                if let Some(reason) = self.execution_plan_unavailable_reason(PlanKind::Actual) {
                    self.set_status(StatusLevel::Info, reason);
                    cx.notify();
                    return;
                }
                let Some(tab) = self.tabs.get(self.active_tab) else {
                    self.set_status(
                        StatusLevel::Error,
                        crate::localization::text("shell.plans.profile_no_active_tab"),
                    );
                    cx.notify();
                    return;
                };
                let results = tab.results.clone();
                if tab.editor.read(cx).text().trim().is_empty() {
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.plans.profile_no_sql"),
                    );
                    cx.notify();
                    return;
                }
                let Some(raw_sql) =
                    self.buffer_sql_with_params(self.active_tab, profile.database_type, cx)
                else {
                    return;
                };
                let (param_envelope, sql_body) = split_clickhouse_param_envelope(&raw_sql);
                let sql = sql_body.to_string();
                if let Some(reason) = crate::explain_options_popover::profile_block_reason(&sql) {
                    self.set_status(
                        StatusLevel::Error,
                        crate::localization::format(
                            "shell.plans.profile_select_only",
                            &[("reason", &reason)],
                        ),
                    );
                    cx.notify();
                    return;
                }
                let Some(plan_dialect) = sqlly_services::plan_dialect(profile.database_type) else {
                    self.report_missing_plan_dialect(profile.database_type, cx);
                    return;
                };
                if self.refuse_several_statements(&profile, plan_dialect, &sql, cx) {
                    return;
                }
                let version = self
                    .pending
                    .server_versions
                    .get(&profile.id.0.to_string())
                    .copied()
                    .flatten();
                let opts =
                    sqlly_services::plans::ExplainOptions::profile_defaults(version, plan_dialect);
                if results.read(cx).is_capturing_execution_plan(cx) {
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.plans.profile_capture_in_progress"),
                    );
                    cx.notify();
                    return;
                }
                let explain_body = sqlly_services::plans::explain_sql_with_options(
                    plan_dialect,
                    &opts,
                    true,
                    &sql,
                );
                let plan_sql = if param_envelope.is_empty() {
                    explain_body
                } else {
                    format!("{param_envelope}{explain_body}")
                };
                self.capture_plan_sql(
                    PlanCaptureRequest {
                        profile,
                        results,
                        kind: PlanKind::Actual,
                        plan_dialect,
                        opts,
                        plan_sql,
                        sql,
                        result_label: crate::localization::text("shell.plans.profile_label"),
                    },
                    cx,
                );
            }
        }
    }

    fn capture_plan_sql(&mut self, request: PlanCaptureRequest, cx: &mut Context<Self>) {
        use super::execute::{NotSent, RunGateDecision};
        use crate::execution_plan_view::PlanKind;
        let PlanCaptureRequest {
            mut profile,
            results,
            kind,
            plan_dialect,
            opts,
            plan_sql,
            sql,
            result_label,
        } = request;
        let kind_is_actual = kind == PlanKind::Actual;
        let runs = opts.executes_statement(plan_dialect, kind_is_actual);
        let executes = runs
            && !sqlly_intel::query::safety::classify_select_only_for(profile.database_type, &sql)
                .select_only;
        // The plan is captured on a connection of its own.
        if executes
            && let Some(reason) =
                self.outside_transaction_reason(Some(&results), "shell.transactions.plan_outside")
        {
            self.set_status(StatusLevel::Error, reason);
            cx.notify();
            return;
        }
        if runs {
            // Its own connection, so what holds for a run holds here too.
            let tab = self.tabs.iter().position(|tab| tab.results == results);
            match self.profile_to_send(tab, profile, &sql, cx) {
                Ok(checked) => profile = checked,
                Err(refused) => {
                    let reason = match refused {
                        NotSent::Gate(RunGateDecision::BlockTenant { message }) => message,
                        NotSent::Gate(RunGateDecision::BlockedPendingReview) => {
                            crate::localization::text("shell.execute.review_pending")
                        }
                        NotSent::OnlyReads => {
                            crate::localization::text("shell.execute.actual_plan_only_reads")
                        }
                        NotSent::Gate(_) => {
                            crate::localization::text("shell.execute.actual_plan_runs_statement")
                        }
                    };
                    self.set_status(StatusLevel::Error, reason);
                    cx.notify();
                    return;
                }
            }
            // A connection that only reads takes a query, but not the `SET`
            // that SQLly adds around it to get the plan.
            let passes = |sql: &str| {
                sqlly_intel::query::safety::apply_connection_policy_for(&profile, sql).is_ok()
            };
            if passes(&sql) && !passes(&plan_sql) {
                profile.block_all_but_select = false;
            }
        }
        results.update(cx, |results, cx| {
            results.set_plan_connection(&profile);
            results.begin_execution_plan_capture(kind, cx);
        });
        self.show_results();
        let capturing = crate::localization::format(
            if executes {
                "shell.plans.capturing_executes"
            } else {
                "shell.plans.capturing"
            },
            &[("plan", &result_label)],
        );
        self.set_status(StatusLevel::Busy, capturing);
        cx.notify();

        let services = self.services_for_profile(&profile);
        // The catalog IntelliSense already holds for this connection lets the
        // findings check real column types and keys. It is read from memory
        // only: a capture never runs catalog queries of its own.
        let catalog = self
            .datamodel_cache
            .get(&Self::datamodel_key(&profile))
            .map(|cached| cached.snapshot.clone());
        // The runtime task returns failures unworded; the UI thread words
        // them (translation state is per thread).
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<Vec<String>, PlanCaptureFailure>>();

        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let result = match services
                        .queries
                        .execute_full_values(&profile, None, &plan_sql, 64)
                        .await
                    {
                        Ok(handle) => {
                            let (docs, server_error) =
                                collect_plan_documents(handle, plan_dialect).await;
                            if !docs.is_empty() {
                                Ok(docs)
                            } else if let Some(message) = server_error {
                                Err(PlanCaptureFailure::Server(message))
                            } else {
                                Err(PlanCaptureFailure::NoneReturned)
                            }
                        }
                        Err(e) => Err(PlanCaptureFailure::Capture(e.message())),
                    };
                    let _ = tx.send(result);
                })
                .await
                .ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            if let Ok(result) = rx.await {
                let mut cx = async_cx.clone();
                weak_self
                    .update(&mut cx, |this, cx| match result {
                        Ok(docs) => {
                            let mut plans = Vec::new();
                            let mut parse_error = None;
                            for (index, doc) in docs.iter().enumerate() {
                                match sqlly_services::plans::parse_captured_plan(plan_dialect, doc)
                                {
                                    Ok(mut parsed) => plans.append(&mut parsed),
                                    Err(e) => {
                                        parse_error = Some(if docs.len() > 1 {
                                            crate::localization::format(
                                                "shell.plans.document_parse_error",
                                                &[
                                                    ("index", &(index + 1).to_string()),
                                                    ("total", &docs.len().to_string()),
                                                    ("error", &e.to_string()),
                                                ],
                                            )
                                        } else {
                                            e.to_string()
                                        });
                                        break;
                                    }
                                }
                            }
                            if let Some(error) = parse_error {
                                this.set_status(
                                    StatusLevel::Error,
                                    crate::localization::text("shell.plans.parse_failed_status"),
                                );
                                results.update(cx, |results, cx| {
                                    results.fail_execution_plan(
                                        kind,
                                        crate::localization::format(
                                            "shell.plans.parse_failed_viewer",
                                            &[("error", &error)],
                                        ),
                                        cx,
                                    );
                                });
                            } else {
                                let statement_count = plans.len();
                                let schema = catalog.as_deref().and_then(|snapshot| {
                                    crate::execution_plan_view::schema::schema_for_plans(
                                        snapshot,
                                        plan_dialect,
                                        &plans,
                                        Some(sql.as_str()),
                                    )
                                });
                                results.update(cx, |results, cx| {
                                    results.set_execution_plan_with_schema(
                                        kind,
                                        sql.clone(),
                                        plans,
                                        schema,
                                        cx,
                                    );
                                });
                                this.report_plan_summary(
                                    &results,
                                    PlanSummarySource::Capture {
                                        plan: result_label.clone(),
                                    },
                                    statement_count,
                                    cx,
                                );
                            }
                        }
                        Err(failure) => {
                            let e = failure.text();
                            this.set_status(StatusLevel::Error, e.clone());
                            results.update(cx, |results, cx| {
                                results.fail_execution_plan(kind, e, cx);
                            });
                        }
                    })
                    .ok();
            }
        })
        .detach();
    }

    pub(crate) fn explain_popover_snapshot(
        &self,
    ) -> crate::explain_options_popover::ExplainPopoverSnapshot {
        use crate::explain_options_popover::{ExplainPopoverSnapshot, version_line};
        let Some(profile) = self.active_profile.as_ref() else {
            return ExplainPopoverSnapshot {
                connected: false,
                dialect: None,
                version: None,
                version_text: crate::localization::text("shell.plans.connect_options").into(),
                options: sqlly_services::plans::ExplainOptions::actual_defaults(),
                actual_unavailable: None,
                estimated_unavailable: None,
            };
        };
        use crate::capabilities::plan_unavailable_reason;
        use crate::execution_plan_view::PlanKind;
        let db = profile.database_type;
        let dialect = sqlly_services::plan_dialect(db);
        let cached = self.pending.server_versions.get(&profile.id.0.to_string());
        let estimated_unavailable = plan_unavailable_reason(db, PlanKind::Estimated);
        ExplainPopoverSnapshot {
            connected: true,
            dialect,
            version: cached.copied().flatten(),
            // No plan dialect: the popover shows why plans are disabled here
            // instead of options that could never apply.
            version_text: dialect.map(|d| version_line(d, cached)).unwrap_or_else(|| {
                estimated_unavailable
                    .clone()
                    .unwrap_or_else(|| crate::localization::text("shell.plans.version_unknown"))
                    .into()
            }),
            options: self.effective_explain_options(profile, PlanKind::Actual),
            actual_unavailable: plan_unavailable_reason(db, PlanKind::Actual),
            estimated_unavailable,
        }
    }

    pub(crate) fn effective_explain_options(
        &self,
        profile: &sqlly_core::ConnectionProfile,
        kind: crate::execution_plan_view::PlanKind,
    ) -> sqlly_services::plans::ExplainOptions {
        let id = profile.id.0.to_string();
        let kind_is_actual = kind == crate::execution_plan_view::PlanKind::Actual;
        let opts = self.saved_explain_options(&id).for_kind(kind_is_actual);
        match sqlly_services::plan_dialect(profile.database_type) {
            Some(dialect) => {
                let version = self.pending.server_versions.get(&id).copied().flatten();
                opts.clamped(dialect, version)
            }
            None => opts,
        }
    }

    /// What is chosen for actual plans on a connection. It is saved as chosen;
    /// [`Self::effective_explain_options`] fits it to the server and the kind.
    fn saved_explain_options(&self, id: &str) -> sqlly_services::plans::ExplainOptions {
        let saved = self.pending.explain_prefs.options_for(id);
        saved.unwrap_or_else(sqlly_services::plans::ExplainOptions::actual_defaults)
    }

    pub(crate) fn set_explain_flag(&mut self, key: &str, value: bool, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        let id = profile.id.0.to_string();
        let mut opts = self.saved_explain_options(&id);
        match key {
            "analyze" => {
                opts.pg.analyze = value;
                opts.mysql.analyze = value;
            }
            "verbose" => opts.pg.verbose = value,
            "costs" => opts.pg.costs = value,
            "buffers" => opts.pg.buffers = value,
            "timing" => opts.pg.timing = value,
            "summary" => opts.pg.summary = value,
            "settings" => opts.pg.settings = value,
            "wal" => opts.pg.wal = value,
            "generic_plan" => opts.pg.generic_plan = value,
            "memory" => opts.pg.memory = value,
            "ch_indexes" => opts.clickhouse.indexes = value,
            "ch_actions" => opts.clickhouse.actions = value,
            "ch_projections" => opts.clickhouse.projections = value,
            _ => {}
        }
        self.pending.explain_prefs.set_options(&id, opts);
        self.pending.explain_prefs.save();
        cx.notify();
    }

    pub(crate) fn set_clickhouse_explain_mode(
        &mut self,
        mode: sqlly_services::plans::ClickHouseExplainMode,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        let id = profile.id.0.to_string();
        let mut opts = self.saved_explain_options(&id);
        opts.clickhouse.mode = mode;
        opts.clickhouse.estimate = mode == sqlly_services::plans::ClickHouseExplainMode::Estimate;
        self.pending.explain_prefs.set_options(&id, opts);
        self.pending.explain_prefs.save();
        cx.notify();
    }

    pub(crate) fn reset_explain_options(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.as_ref() else {
            return;
        };
        let id = profile.id.0.to_string();
        self.pending.explain_prefs.set_options(
            &id,
            sqlly_services::plans::ExplainOptions::actual_defaults(),
        );
        self.pending.explain_prefs.save();
        cx.notify();
    }

    pub(crate) fn ensure_server_version(
        &mut self,
        profile: &sqlly_core::ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let id = profile.id.0.to_string();
        if self.pending.server_versions.contains_key(&id) {
            return;
        }
        let Some(dialect) = sqlly_services::plan_dialect(profile.database_type) else {
            self.pending.server_versions.insert(id, None);
            return;
        };
        let probe_sql = version_probe_sql(dialect);
        let services = self.services_for_profile(profile);
        let profile = profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let cell = match services.queries.execute(&profile, probe_sql, 1).await {
                        Ok(handle) => collect_first_cell(handle).await,
                        Err(_) => None,
                    };
                    let _ = tx.send(cell);
                })
                .await
                .ok();
        })
        .detach();
        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            if let Ok(cell) = rx.await {
                let mut cx = async_cx.clone();
                weak_self
                    .update(&mut cx, |this, cx| {
                        this.pending.server_versions.insert(
                            id,
                            cell.as_deref()
                                .and_then(sqlly_services::plans::ServerVersion::parse),
                        );
                        cx.notify();
                    })
                    .ok();
            }
        })
        .detach();
    }

    pub(super) fn handle_explain_profile(
        &mut self,
        _action: &ExplainProfile,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.explain_with_preset(sqlly_services::plans::ExplainPreset::Profile, cx);
    }

    pub(super) fn handle_open_plan_file(
        &mut self,
        _action: &OpenPlanFile,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_plan_file(cx);
    }

    pub(super) fn handle_paste_plan(
        &mut self,
        _action: &PastePlan,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste_plan(cx);
    }

    pub(super) fn open_plan_file(&mut self, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        {
            self.set_status(
                StatusLevel::Info,
                crate::browser_preview::unavailable(&crate::localization::text(
                    "shell.plans.open_file_unavailable",
                ))
                .to_string(),
            );
            cx.notify();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some(crate::localization::text("shell.plans.open_file_prompt").into()),
            });
            let weak_self = cx.weak_entity();
            let async_cx = cx.to_async();
            cx.spawn(async move |_this, _cx| {
                let Ok(Ok(Some(paths))) = rx.await else {
                    return;
                };
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                let label = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| crate::localization::text("shell.plans.file_fallback"));
                // Bytes, not text: SSMS saves .sqlplan files as UTF-16.
                let result = std::fs::read(&path)
                    .map(|bytes| sqlly_services::plans::decode_plan_bytes(&bytes))
                    .map_err(|error| {
                        crate::localization::format(
                            "shell.plans.file_read_failed",
                            &[
                                ("path", &path.display().to_string()),
                                ("error", &error.to_string()),
                            ],
                        )
                    });
                let mut cx = async_cx.clone();
                weak_self
                    .update(&mut cx, |this, cx| match result {
                        Ok(doc) => this.import_plan_document(doc, label, cx),
                        Err(e) => {
                            this.set_status(StatusLevel::Error, e);
                            cx.notify();
                        }
                    })
                    .ok();
            })
            .detach();
        }
    }

    pub(super) fn paste_plan(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.plans.clipboard_empty"),
            );
            cx.notify();
            return;
        };
        if text.trim().is_empty() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.plans.clipboard_empty"),
            );
            cx.notify();
            return;
        }
        self.import_plan_document(
            text,
            crate::localization::text("shell.plans.clipboard_source"),
            cx,
        );
    }

    pub(super) fn import_plan_document(
        &mut self,
        doc: String,
        source_label: String,
        cx: &mut Context<Self>,
    ) {
        use sqlly_services::plans::PlanError;
        // The shared reader cleans terminal wrappers (psql's `+`
        // continuations, mysql table borders), works out the format and
        // parses; the same reader backs the online plan viewer.
        let imported = sqlly_services::plans::import_plan_document(&doc);
        if self.tabs.is_empty() {
            self.new_tab(cx, None);
        }
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let results = tab.results.clone();
        match imported {
            Ok(imported) => {
                self.show_results();
                let statement_count = imported.plans.len();
                let format = imported.format.label();
                let kind = imported_plan_kind(&imported.plans);
                results.update(cx, |results, cx| {
                    results.set_imported_execution_plan(
                        kind,
                        crate::localization::format(
                            "shell.plans.imported_context",
                            &[("source", &source_label)],
                        ),
                        imported.plans,
                        cx,
                    );
                });
                self.report_plan_summary(
                    &results,
                    PlanSummarySource::Import {
                        dialect: format.to_string(),
                    },
                    statement_count,
                    cx,
                );
                cx.notify();
            }
            Err(error) => {
                self.set_status(
                    StatusLevel::Error,
                    crate::localization::format(
                        "shell.plans.import_failed",
                        &[("error", &error.to_string())],
                    ),
                );
                // The pane says what the document looks like, where reading
                // stopped and how to capture a plan that can be read.
                if let PlanError::Import(import) = error {
                    self.show_results();
                    results.update(cx, |results, cx| {
                        results.fail_execution_plan_import(*import, cx);
                    });
                }
                cx.notify();
            }
        }
    }
}

/// Which status-bar sentence a plan summary uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanSummarySource {
    /// A capture; `plan` names the kind ("Estimated plan").
    Capture { plan: String },
    /// A pasted or opened document; `dialect` names its format.
    Import { dialect: String },
}

/// The status-bar summary of a plan whose background analysis has not
/// landed yet, and the results view it belongs to.
#[derive(Debug, Clone)]
pub(crate) struct PendingPlanSummary {
    results: gpui::EntityId,
    source: PlanSummarySource,
    statement_count: usize,
}

/// The status-bar line after a plan was installed and analysed.
pub(crate) fn plan_summary_status(
    source: &PlanSummarySource,
    statement_count: usize,
    finding_count: usize,
) -> String {
    let one_statement = statement_count == 1;
    let one_finding = finding_count == 1;
    let statements = statement_count.to_string();
    let findings = finding_count.to_string();
    match source {
        PlanSummarySource::Capture { plan } => crate::localization::format(
            match (one_statement, one_finding) {
                (true, true) => "shell.plans.summary_singular",
                (true, false) => "shell.plans.summary_statement_singular",
                (false, true) => "shell.plans.summary_finding_singular",
                (false, false) => "shell.plans.summary_plural",
            },
            &[
                ("plan", plan.as_str()),
                ("statement_count", &statements),
                ("finding_count", &findings),
            ],
        ),
        PlanSummarySource::Import { dialect } => crate::localization::format(
            match (one_statement, one_finding) {
                (true, true) => "shell.plans.import_summary_singular",
                (true, false) => "shell.plans.import_summary_statement_singular",
                (false, true) => "shell.plans.import_summary_finding_singular",
                (false, false) => "shell.plans.import_summary_plural",
            },
            &[
                ("dialect", dialect.as_str()),
                ("statement_count", &statements),
                ("finding_count", &findings),
            ],
        ),
    }
}

impl AppView {
    /// Say in the status bar what a newly installed plan holds. A large plan
    /// is still being analysed when this runs, so the line says so and the
    /// counts are written by [`Self::finish_plan_summary`] when the analysis
    /// lands.
    fn report_plan_summary(
        &mut self,
        results: &Entity<crate::results::ResultsView>,
        source: PlanSummarySource,
        statement_count: usize,
        cx: &mut Context<Self>,
    ) {
        if results.read(cx).is_analysing_execution_plan(cx) {
            self.set_status(
                StatusLevel::Busy,
                crate::localization::text("shell.plans.analysing_status"),
            );
            self.pending.plan_summary = Some(PendingPlanSummary {
                results: results.entity_id(),
                source,
                statement_count,
            });
            return;
        }
        self.pending.plan_summary = None;
        let finding_count = results
            .read(cx)
            .execution_plan_finding_count(cx)
            .unwrap_or(0);
        self.set_status(
            StatusLevel::Success,
            plan_summary_status(&source, statement_count, finding_count),
        );
    }

    /// A results view's plan pane finished analysing: write the summary that
    /// [`Self::report_plan_summary`] held back, with the real finding count.
    pub(super) fn finish_plan_summary(
        &mut self,
        results: &Entity<crate::results::ResultsView>,
        failed: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self
            .pending
            .plan_summary
            .take_if(|pending| pending.results == results.entity_id())
        else {
            return;
        };
        if failed {
            self.set_status(
                StatusLevel::Error,
                crate::localization::text("shell.plans.analysis_failed_status"),
            );
        } else {
            let finding_count = results
                .read(cx)
                .execution_plan_finding_count(cx)
                .unwrap_or(0);
            self.set_status(
                StatusLevel::Success,
                plan_summary_status(&pending.source, pending.statement_count, finding_count),
            );
        }
        cx.notify();
    }
}

/// An imported document counts as an actual plan when any statement in it
/// carries runtime figures.
fn imported_plan_kind(
    plans: &[sqlly_services::plans::ExecutionPlan],
) -> crate::execution_plan_view::PlanKind {
    if plans.iter().any(|plan| plan.has_actuals) {
        crate::execution_plan_view::PlanKind::Actual
    } else {
        crate::execution_plan_view::PlanKind::Estimated
    }
}

fn version_probe_sql(dialect: sqlly_services::plans::PlanDialect) -> &'static str {
    match dialect {
        sqlly_services::plans::PlanDialect::Postgres => "SELECT current_setting('server_version')",
        sqlly_services::plans::PlanDialect::MySql | sqlly_services::plans::PlanDialect::MariaDb => {
            "SELECT VERSION()"
        }
        sqlly_services::plans::PlanDialect::SqlServer => {
            "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128))"
        }
        sqlly_services::plans::PlanDialect::Sqlite => "SELECT sqlite_version()",
        sqlly_services::plans::PlanDialect::DuckDb
        | sqlly_services::plans::PlanDialect::ClickHouse => "SELECT version()",
        sqlly_services::plans::PlanDialect::Oracle => {
            "SELECT version FROM product_component_version WHERE product LIKE 'Oracle%' FETCH FIRST 1 ROWS ONLY"
        }
        sqlly_services::plans::PlanDialect::Snowflake => "SELECT CURRENT_VERSION()",
        sqlly_services::plans::PlanDialect::BigQuery => "SELECT 'BigQuery'",
        sqlly_services::plans::PlanDialect::Databricks => "SELECT current_version().dbr_version",
        sqlly_services::plans::PlanDialect::Redshift => "SELECT version()",
    }
}

async fn collect_first_cell(handle: sqlly_services::QueryHandle) -> Option<String> {
    use sqlly_core::CellValue;
    let mut events = handle.events;
    while let Some(event) = events.recv().await {
        match event {
            sqlly_services::QueryEvent::Rows { rows, .. } => {
                if let Some(cell) = rows.first().and_then(|row| row.first()) {
                    return Some(match cell {
                        CellValue::String(s) => s.clone(),
                        CellValue::I64(n) => n.to_string(),
                        CellValue::F64(n) => n.to_string(),
                        CellValue::Bool(b) => b.to_string(),
                        CellValue::Null => String::new(),
                        CellValue::Bytes(_) => String::new(),
                    });
                }
            }
            sqlly_services::QueryEvent::Error { .. }
            | sqlly_services::QueryEvent::Completed { .. }
            | sqlly_services::QueryEvent::Cancelled => break,
            _ => {}
        }
    }
    None
}

/// Why a plan capture produced no documents, worded on the UI thread by
/// [`PlanCaptureFailure::text`] because the capture runs on the runtime.
enum PlanCaptureFailure {
    /// Server error text, shown as the server sent it.
    Server(String),
    NoneReturned,
    Capture(sqlly_core::DisplayMessage),
}

impl PlanCaptureFailure {
    fn text(&self) -> String {
        match self {
            Self::Server(message) => message.clone(),
            Self::NoneReturned => crate::localization::text("shell.plans.server_returned_none"),
            Self::Capture(error) => crate::localization::format(
                "shell.plans.capture_failed",
                &[("error", crate::localization::message(error))],
            ),
        }
    }
}

#[cfg(test)]
mod import_tests {
    use super::imported_plan_kind;
    use crate::execution_plan_view::PlanKind;
    use sqlly_services::plans::{PlanEngine, PlanError, import_plan_document};

    fn engine(doc: &str) -> Option<PlanEngine> {
        import_plan_document(doc)
            .ok()
            .map(|plan| plan.format.engine())
    }

    #[test]
    fn imports_name_the_engine_they_came_from() {
        assert_eq!(
            engine(
                "[{\"Plan\": {\"Node Type\": \"Seq Scan\", \"Relation Name\": \"t\", \
                 \"Total Cost\": 1.0, \"Plan Rows\": 1}}]"
            ),
            Some(PlanEngine::Postgres)
        );
        assert_eq!(
            engine(
                "-> Nested loop inner join  (cost=1.0 rows=1)\n    -> Table scan on t  (cost=1.0 rows=1)"
            ),
            Some(PlanEngine::MySql)
        );
        assert_eq!(engine("2|0|0|SCAN TABLE t"), Some(PlanEngine::Sqlite));
    }

    #[test]
    fn unreadable_documents_explain_themselves() {
        for doc in ["hello world", "{}", "[{}]"] {
            match import_plan_document(doc) {
                Err(PlanError::Import(error)) => {
                    assert!(!error.detail.is_empty(), "{doc}: no detail")
                }
                other => panic!("{doc}: expected an import error, got {other:?}"),
            }
        }
    }

    /// The status line is written from the count the pane has once the
    /// analysis landed; both capture and import word it from one function.
    #[test]
    fn plan_summaries_word_the_counts_for_captures_and_imports() {
        use super::{PlanSummarySource, plan_summary_status};
        let import = PlanSummarySource::Import {
            dialect: "PostgreSQL EXPLAIN text".into(),
        };
        assert_eq!(
            plan_summary_status(&import, 1, 0),
            "Imported plan (PostgreSQL EXPLAIN text): 1 statement, 0 findings"
        );
        let capture = PlanSummarySource::Capture {
            plan: "Actual plan".into(),
        };
        assert_eq!(
            plan_summary_status(&capture, 3, 1),
            "Actual plan: 3 statements, 1 finding"
        );
    }

    #[test]
    fn an_analyzed_plan_imports_as_actual() {
        let estimated = import_plan_document("Seq Scan on t  (cost=0.00..35.50 rows=2550 width=4)")
            .expect("estimated plan");
        assert_eq!(imported_plan_kind(&estimated.plans), PlanKind::Estimated);
        let actual = import_plan_document(
            "Seq Scan on t  (cost=0.00..35.50 rows=2550 width=4) (actual time=0.010..0.200 rows=2550 loops=1)\nPlanning Time: 0.050 ms\nExecution Time: 0.300 ms",
        )
        .expect("actual plan");
        assert_eq!(imported_plan_kind(&actual.plans), PlanKind::Actual);
    }
}
