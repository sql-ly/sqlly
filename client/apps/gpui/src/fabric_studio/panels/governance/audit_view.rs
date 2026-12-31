//! SQL audit: whether auditing is on for an item, and its records for a
//! time range. Records are kept in memory only and never logged.

use sqlly_fabric::governance::audit::{
    AuditQuery, AuditQueryError, MAX_RANGE_DAYS, action_name, parse_records,
};

use super::*;

/// Records one read shows.
const AUDIT_ROWS: usize = 1000;

fn record_rows(records: &[AuditRecord], needle: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = vec![
        t("fabric_studio.governance.col_time"),
        t("fabric_studio.access.col_principal"),
        t("fabric_studio.governance.col_action"),
        t("fabric_studio.governance.col_allowed"),
        t("fabric_studio.governance.col_statement"),
        t("fabric_studio.governance.col_object"),
        t("fabric_studio.governance.col_database"),
        t("fabric_studio.governance.col_duration"),
        t("fabric_studio.governance.col_rows_returned"),
        t("fabric_studio.governance.col_rows_affected"),
        t("fabric_studio.governance.col_application"),
        t("fabric_studio.governance.col_client_ip"),
    ];
    let text = |v: &Option<String>| v.clone().unwrap_or_default();
    let rows = records
        .iter()
        .map(|r| {
            let statement = text(&r.statement);
            vec![
                r.time.clone(),
                text(&r.principal),
                action_name(&r.action).unwrap_or(&r.action).to_string(),
                match r.allowed {
                    Some(true) => t("fabric_studio.governance.allowed_yes"),
                    Some(false) => t("fabric_studio.governance.allowed_no"),
                    None => String::new(),
                },
                if r.sequence > 1 {
                    tf(
                        "fabric_studio.governance.statement_part",
                        &[
                            ("part", r.sequence.to_string().as_str()),
                            ("statement", statement.as_str()),
                        ],
                    )
                } else {
                    statement
                },
                text(&r.object),
                text(&r.database),
                text(&r.duration_ms),
                text(&r.rows_returned),
                text(&r.rows_affected),
                text(&r.application),
                text(&r.client_ip),
            ]
        })
        .filter(|row| {
            needle.is_empty() || row.iter().any(|cell| cell.to_lowercase().contains(needle))
        })
        .collect();
    (headers, rows)
}

fn query_problem(e: &AuditQueryError) -> String {
    match e {
        AuditQueryError::BadId(_) => t("fabric_studio.governance.audit_bad_id"),
        AuditQueryError::FilterTooLong => t("fabric_studio.governance.audit_filter_long"),
        AuditQueryError::EmptyRange | AuditQueryError::RangeTooLong | AuditQueryError::BadLimit => {
            t("fabric_studio.governance.audit_bad_range")
        }
    }
}

impl FabricStudioView {
    /// The query for `audited_id` as the filters stand.
    fn audit_query(&self, workspace_id: &str, audited_id: &str, cx: &App) -> AuditQuery {
        let panel = &self.panels.governance;
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let to = Utc::now();
        AuditQuery {
            workspace_id: workspace_id.to_string(),
            item_id: audited_id.to_string(),
            from: to
                - match panel.audit_range {
                    AuditRange::Hour => chrono::Duration::hours(1),
                    AuditRange::Day => chrono::Duration::days(1),
                    AuditRange::Week => chrono::Duration::days(7),
                    AuditRange::Month => chrono::Duration::days(MAX_RANGE_DAYS),
                },
            to,
            principal: text(&panel.audit_principal),
            object: text(&panel.audit_object),
            statement: text(&panel.audit_statement),
            denied_only: panel.audit_denied,
            limit: AUDIT_ROWS,
        }
    }

    /// The item whose folder holds the logs: a lakehouse's or mirrored
    /// database's belongs to its SQL analytics endpoint.
    fn audited_id(&self, item: &Item) -> Option<String> {
        match item.item_type {
            ItemType::Lakehouse | ItemType::MirroredDatabase => {
                match self.endpoint_state(&item.key) {
                    Some(Load::Ready(EndpointLookup::Sql(e))) => e.endpoint_id,
                    _ => None,
                }
            }
            _ => Some(item.key.item_id.clone()),
        }
    }

    pub(super) fn read_audit(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self
            .state
            .selected
            .as_ref()
            .and_then(|key| self.state.item(key))
            .cloned()
        else {
            return;
        };
        if self.panels.governance.audit.records.is_loading() {
            return;
        }
        self.panels.governance.forget(true);
        self.panels.governance.rev += 1;
        self.panels.governance.audit_item = Some(item.key.clone());
        self.panels.governance.audit = AuditData::default();
        if sqlly_fabric::endpoint::endpoint_kind(&item.item_type)
            != Some(sqlly_fabric::endpoint::EndpointKind::Sql)
        {
            self.panels.governance.audit.problem = Some(t("fabric_studio.governance.audit_no_sql"));
            return;
        }
        if self.state.is_sample() {
            let id = self
                .audited_id(&item)
                .unwrap_or_else(|| item.key.item_id.clone());
            let query = self.audit_query(&item.key.workspace_id, &id, cx);
            let audit = &mut self.panels.governance.audit;
            match query.sql() {
                Ok(sql) => audit.sql = Some(sql),
                Err(e) => {
                    audit.problem = Some(query_problem(&e));
                    return;
                }
            }
            let has = |filter: &str, value: &Option<String>| {
                let filter = filter.trim().to_lowercase();
                filter.is_empty()
                    || value
                        .as_ref()
                        .is_some_and(|v| v.to_lowercase().contains(&filter))
            };
            let mut records = demo::sample_audit(query.to);
            records.retain(|r| {
                has(&query.principal, &r.principal)
                    && has(&query.object, &r.object)
                    && has(&query.statement, &r.statement)
                    && (!query.denied_only || r.allowed == Some(false))
            });
            audit.settings = Load::Ready(demo::sample_audit_settings());
            audit.records = Load::Ready((records, true));
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.read_live_audit(item, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_live_audit(&mut self, item: Item, cx: &mut Context<Self>) {
        self.panels.governance.audit.records = Load::Loading;
        let key = item.key.clone();
        self.resolve_endpoint_connection(key.clone(), cx, move |this, conn, cx| {
            if this.panels.governance.audit_item.as_ref() != Some(&key) {
                return;
            }
            this.panels.governance.rev += 1;
            let fail = |this: &mut Self, why: String| {
                this.panels.governance.audit.records = Load::NotLoaded;
                this.panels.governance.audit.problem = Some(why);
            };
            let conn = match conn {
                Ok(conn) => conn,
                Err(why) => return fail(this, endpoint::unavailable_text(&why)),
            };
            let Some(id) = this.audited_id(&item) else {
                return fail(this, t("fabric_studio.governance.audit_no_endpoint_id"));
            };
            let query = this.audit_query(&key.workspace_id, &id, cx);
            let sql = match query.sql() {
                Ok(sql) => sql,
                Err(e) => return fail(this, query_problem(&e)),
            };
            this.panels.governance.audit.sql = Some(sql.clone());
            let limit = query.limit;
            this.ask_sql(Asked::Audit { limit }, &conn, sql, limit + 1, cx);
            this.load_audit_settings(item, id, cx);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn load_audit_settings(&mut self, item: Item, id: String, cx: &mut Context<Self>) {
        self.panels.governance.audit.settings = Load::Loading;
        let key = item.key.clone();
        self.with_token(
            Op::Panel(Section::Governance),
            cx,
            async move |live, _progress| {
                live.client()
                    .audit_settings(&item.key.workspace_id, &id, &item.item_type)
                    .await
            },
            move |this, result, _cx| {
                if this.panels.governance.audit_item.as_ref() != Some(&key) {
                    return;
                }
                this.panels.governance.audit.settings = match result {
                    Ok(Ok(settings)) => Load::Ready(settings),
                    Ok(Err(e)) => Load::Failed(Failure::Api(e.error)),
                    Err(f) => Load::Failed(f),
                };
            },
        );
    }

    pub(super) fn apply_audit(&mut self, limit: usize, reply: Result<RowSet, String>) {
        let audit = &mut self.panels.governance.audit;
        match reply.and_then(|rows| parse_records(&rows, limit)) {
            Ok(records) => audit.records = Load::Ready(records),
            Err(e) => {
                audit.records = Load::NotLoaded;
                audit.problem = Some(e);
            }
        }
    }

    /// Opens the audit query in a SQL tab, connected to the item when live.
    fn open_audit_sql(&mut self, sql: String, cx: &mut Context<Self>) {
        let Some(key) = self.panels.governance.audit_item.clone() else {
            return;
        };
        if self.state.is_sample() {
            cx.emit(FabricStudioEvent::OpenSqlInNewTab(sql));
            return;
        }
        self.resolve_endpoint_connection(key, cx, move |_this, conn, cx| {
            cx.emit(match conn {
                Ok(conn) => FabricStudioEvent::OpenEndpointSql {
                    conn,
                    sql: Some(sql),
                },
                Err(_) => FabricStudioEvent::OpenSqlInNewTab(sql),
            });
        });
    }

    fn audit_controls(&self, cx: &mut Context<Self>) -> Div {
        let panel = &self.panels.governance;
        let range = cx.entity();
        let denied = cx.entity();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .py(s(8.0))
            .child(segmented_control(
                "fabric-governance-audit-range",
                [
                    (AuditRange::Hour, t("fabric_studio.governance.range_hour")),
                    (AuditRange::Day, t("fabric_studio.governance.range_day")),
                    (AuditRange::Week, t("fabric_studio.governance.range_week")),
                    (AuditRange::Month, t("fabric_studio.governance.range_month")),
                ],
                panel.audit_range,
                move |v, _w, app| {
                    range.update(app, |this, cx| {
                        this.panels.governance.audit_range = v;
                        cx.notify();
                    })
                },
            ))
            .children(
                [
                    &panel.audit_principal,
                    &panel.audit_object,
                    &panel.audit_statement,
                ]
                .map(|input| {
                    div()
                        .w(s(180.0))
                        .child(Input::new(input).small().cleanable(true))
                }),
            )
            .child(
                Checkbox::new("fabric-governance-audit-denied")
                    .checked(panel.audit_denied)
                    .label(t("fabric_studio.governance.denied_only"))
                    .on_click(move |checked: &bool, _w, app| {
                        denied.update(app, |this, cx| {
                            this.panels.governance.audit_denied = *checked;
                            cx.notify();
                        })
                    }),
            )
    }

    pub(super) fn render_audit(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.governance;
        let mut col = div().flex().flex_col().child(self.audit_controls(cx));
        if panel.audit_item.is_none() || panel.audit_item != self.state.selected {
            return col
                .child(self.governance_empty(
                    false,
                    "fabric_studio.governance.audit_empty_title",
                    "fabric_studio.governance.audit_empty_body",
                ))
                .into_any_element();
        }
        let audit = &panel.audit;
        match &audit.settings {
            Load::Ready(set) => {
                let retention = match set.retention_days {
                    Some(0) => t("fabric_studio.governance.retention_forever"),
                    Some(days) => tf(
                        "fabric_studio.governance.retention_days",
                        &[("days", days.to_string().as_str())],
                    ),
                    None => t("fabric_studio.access.value_not_reported"),
                };
                col = col.child(if set.enabled {
                    note(
                        false,
                        tf(
                            "fabric_studio.governance.audit_on",
                            &[
                                ("retention", retention.as_str()),
                                ("events", set.groups.join(", ").as_str()),
                            ],
                        ),
                    )
                } else {
                    note(true, t("fabric_studio.governance.audit_off"))
                });
                if let Some(predicate) = &set.predicate {
                    col = col.child(note(
                        true,
                        tf(
                            "fabric_studio.governance.audit_predicate",
                            &[("filter", predicate.as_str())],
                        ),
                    ));
                }
            }
            Load::Failed(f) => {
                col = col.child(note(
                    true,
                    tf(
                        "fabric_studio.governance.audit_settings_unread",
                        &[("reason", failure_line(f).as_str())],
                    ),
                ));
            }
            _ => {}
        }
        if let Some(problem) = &audit.problem {
            col = col
                .child(note(
                    true,
                    tf(
                        "fabric_studio.governance.audit_failed",
                        &[("reason", problem.as_str())],
                    ),
                ))
                .child(note(false, t("fabric_studio.governance.audit_permission")));
        }
        if let Some(sql) = audit.sql.clone() {
            col = col.child(
                div().px(s(16.0)).py(s(6.0)).flex().child(
                    Button::new("fabric-governance-audit-sql")
                        .small()
                        .outline()
                        .label(t("fabric_studio.governance.open_audit_sql"))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.open_audit_sql(sql.clone(), cx)),
                        ),
                ),
            );
        }
        match &audit.records {
            Load::Ready((records, whole)) => {
                col = col.child(note(false, t("fabric_studio.governance.audit_caveat")));
                if !whole {
                    col = col.child(note(
                        true,
                        tf(
                            "fabric_studio.governance.audit_cut",
                            &[("count", records.len().to_string().as_str())],
                        ),
                    ));
                }
                let sig = self.governance_sig();
                let needle = sig.2.clone();
                col = col.child(self.governance_filter()).child(grid(
                    &panel.records,
                    sig,
                    cx,
                    || record_rows(records, &needle),
                ));
            }
            Load::Loading => {
                col = col.child(note(false, t("fabric_studio.governance.audit_reading")));
            }
            _ => {}
        }
        col.into_any_element()
    }
}
