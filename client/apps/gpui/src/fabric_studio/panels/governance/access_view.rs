//! Item access: everyone who reaches one item and through what, what may
//! hold its data back, and what could not be read.

use sqlly_fabric::access::{PrincipalType, WorkspaceRole};
use sqlly_fabric::governance::restrictions::{Basis, CheckKind, CheckState, EvidenceKind, Verdict};
use sqlly_fabric::governance::security::{Capability, Gap, LayerKind, PrincipalAccess, Reach};
use sqlly_fabric::governance::sql_grants::{
    GRANT_LIMIT, GRANTS_SQL, MEMBERS_SQL, parse_grants, parse_members,
};

use super::*;

/// Rows a restriction check asks for; the statements stop there themselves.
const PROBE_ROWS: usize = 501;

fn layer_word(kind: LayerKind) -> String {
    t(match kind {
        LayerKind::WorkspaceRoles => "fabric_studio.governance.layer_workspace_roles",
        LayerKind::ItemPermissions => "fabric_studio.governance.layer_item_permissions",
        LayerKind::SqlGrants => "fabric_studio.governance.layer_sql",
        LayerKind::OneLakeRoles => "fabric_studio.governance.layer_onelake",
    })
}

fn gap_text(gap: &Gap) -> String {
    let count = |key: &str, n: &usize| tf(key, &[("count", n.to_string().as_str())]);
    match gap {
        Gap::NotRead(LayerKind::ItemPermissions) => {
            t("fabric_studio.governance.gap_item_permissions_off")
        }
        Gap::NotRead(kind) => tf(
            "fabric_studio.governance.gap_not_read",
            &[("source", layer_word(*kind).as_str())],
        ),
        Gap::Failed(kind, f) => tf(
            "fabric_studio.governance.gap_failed",
            &[
                ("source", layer_word(*kind).as_str()),
                ("reason", failure_words(f).as_str()),
            ],
        ),
        Gap::CutShort(kind) => tf(
            "fabric_studio.governance.gap_cut_short",
            &[("source", layer_word(*kind).as_str())],
        ),
        Gap::GroupMembers(n) => count("fabric_studio.governance.gap_groups", n),
        Gap::SqlVisibility => t("fabric_studio.governance.gap_sql_visibility"),
        Gap::SqlMatchedByName(n) => count("fabric_studio.governance.gap_sql_by_name", n),
        Gap::AccessModeUnknown => t("fabric_studio.governance.gap_access_mode"),
        Gap::OneLakeMembersElsewhere(n) => count("fabric_studio.governance.gap_onelake_members", n),
    }
}

fn type_word(p: &PrincipalType) -> String {
    match p {
        PrincipalType::User => t("fabric_studio.access.principal_user"),
        PrincipalType::Group => t("fabric_studio.access.principal_group"),
        PrincipalType::ServicePrincipal => t("fabric_studio.access.principal_service_principal"),
        PrincipalType::ServicePrincipalProfile => {
            t("fabric_studio.access.principal_service_principal_profile")
        }
        PrincipalType::EntireTenant => t("fabric_studio.access.principal_entire_tenant"),
        PrincipalType::Other(raw) => raw.clone(),
    }
}

fn role_word(role: &WorkspaceRole) -> String {
    match role {
        WorkspaceRole::Admin => t("fabric_studio.access.role_admin"),
        WorkspaceRole::Member => t("fabric_studio.access.role_member"),
        WorkspaceRole::Contributor => t("fabric_studio.access.role_contributor"),
        WorkspaceRole::Viewer => t("fabric_studio.access.role_viewer"),
        WorkspaceRole::Other(raw) => raw.clone(),
    }
}

fn can_words(p: &PrincipalAccess) -> String {
    let words: Vec<String> = p
        .can
        .iter()
        .map(|(c, reach)| {
            let word = t(match c {
                Capability::Open => "fabric_studio.governance.can_open",
                Capability::ReadWithSql => "fabric_studio.governance.can_read_sql",
                Capability::ReadFiles => "fabric_studio.governance.can_read_files",
                Capability::Write => "fabric_studio.governance.can_write",
                Capability::Share => "fabric_studio.governance.can_share",
            });
            match reach {
                Reach::Whole => word,
                Reach::Part => tf(
                    "fabric_studio.governance.can_part",
                    &[("ability", word.as_str())],
                ),
            }
        })
        .collect();
    words.join(", ")
}

/// Roles and grants in SQL's own words.
fn sql_words(p: &PrincipalAccess) -> String {
    let words: Vec<String> = p
        .sql_roles
        .iter()
        .cloned()
        .chain(p.sql_grants.iter().map(|g| {
            format!(
                "{} {} ON {}",
                if g.denied { "DENY" } else { "GRANT" },
                g.permission,
                g.scope.label()
            )
        }))
        .collect();
    words.join("; ")
}

fn principal_rows(security: &ItemSecurity, needle: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = vec![
        t("fabric_studio.access.col_principal"),
        t("fabric_studio.access.col_principal_type"),
        t("fabric_studio.governance.col_can"),
        t("fabric_studio.governance.col_reached_by"),
        t("fabric_studio.governance.layer_workspace_roles"),
        t("fabric_studio.governance.layer_item_permissions"),
        t("fabric_studio.governance.layer_sql"),
        t("fabric_studio.governance.layer_onelake"),
        t("fabric_studio.access.col_principal_detail"),
    ];
    let rows = security
        .principals
        .iter()
        .filter(|p| needle.is_empty() || p.matches(needle))
        .map(|p| {
            let name = match (&p.principal_type, &p.id) {
                (PrincipalType::EntireTenant, _) => {
                    t("fabric_studio.access.principal_entire_tenant")
                }
                (_, Some(id)) if p.name.is_empty() => id.clone(),
                _ => p.name.clone(),
            };
            vec![
                name,
                type_word(&p.principal_type),
                can_words(p),
                if p.item_only {
                    t("fabric_studio.governance.item_only")
                } else if p.role.is_some() {
                    t("fabric_studio.governance.through_workspace")
                } else {
                    String::new()
                },
                p.role.as_ref().map(role_word).unwrap_or_default(),
                p.item_permissions.join(", "),
                sql_words(p),
                p.onelake_roles.join(", "),
                p.detail
                    .clone()
                    .or_else(|| p.id.clone())
                    .unwrap_or_default(),
            ]
        })
        .collect();
    (headers, rows)
}

fn evidence_rows(report: &RestrictionReport) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = vec![
        t("fabric_studio.governance.col_restriction"),
        t("fabric_studio.governance.col_table"),
        t("fabric_studio.governance.col_rule"),
        t("fabric_studio.governance.col_read_from"),
    ];
    let rows = report
        .evidence
        .iter()
        .map(|e| {
            vec![
                t(crate::results::evidence_key(e.kind)),
                e.table.clone().unwrap_or_default(),
                e.detail.clone(),
                t(match e.basis {
                    Basis::OneLakeRoles => "fabric_studio.governance.layer_onelake",
                    Basis::SqlCatalog => "fabric_studio.governance.basis_sql_catalog",
                }),
            ]
        })
        .collect();
    (headers, rows)
}

fn check_word(kind: CheckKind) -> String {
    t(match kind {
        CheckKind::OneLakeRoles => "fabric_studio.governance.layer_onelake",
        CheckKind::Sql(probe) => crate::results::evidence_key(match probe {
            SqlProbe::RowPolicies => EvidenceKind::RowFilter,
            SqlProbe::Masks => EvidenceKind::MaskedColumn,
            SqlProbe::ColumnPermissions => EvidenceKind::ColumnRule,
            SqlProbe::OneLakeRoles => EvidenceKind::OneLakeRoleInSql,
        }),
    })
}

impl FabricStudioView {
    pub(super) fn check_item_access(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self
            .state
            .selected
            .as_ref()
            .and_then(|key| self.state.item(key))
            .cloned()
        else {
            return;
        };
        if self.panels.governance.access.is_loading() {
            return;
        }
        let admin = self.panels.governance.admin;
        self.panels.governance.forget(false);
        self.panels.governance.access_item = Some(item.key.clone());
        self.panels.governance.rev += 1;
        if self.state.is_sample() {
            let reads = demo::sample_item_reads(&item, admin, Utc::now());
            let restrictions = demo::sample_restrictions(&reads);
            self.panels.governance.access = Load::Ready(AccessData::new(reads, restrictions));
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.check_live_access(item, admin, cx);
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_live_access(&mut self, item: Item, admin: bool, cx: &mut Context<Self>) {
        let workspace = self
            .state
            .inventory
            .ready()
            .and_then(|inv| inv.workspace(&item.key.workspace_id))
            .map_or_else(|| item.key.workspace_id.clone(), |w| w.display_name.clone());
        self.panels.governance.access = Load::Loading;
        let key = item.key.clone();
        self.with_token(
            Op::Panel(Section::Governance),
            cx,
            async move |live, _progress| {
                live.client()
                    .load_item_reads(&item, &workspace, admin, Utc::now())
                    .await
            },
            move |this, result, cx| {
                // Another item was checked meanwhile.
                if this.panels.governance.access_item.as_ref() != Some(&key) {
                    return;
                }
                this.panels.governance.rev += 1;
                let reads = match result {
                    Ok(reads) => reads,
                    Err(f) => {
                        this.panels.governance.access = Load::Failed(f);
                        return;
                    }
                };
                let has_sql = reads.sql != Layer::NotApplicable;
                let mut restrictions = RestrictionReport::default();
                restrictions.add_onelake(&reads);
                this.panels.governance.access = Load::Ready(AccessData::new(reads, restrictions));
                if has_sql {
                    this.ask_sql_access(key, cx);
                }
            },
        );
    }

    /// Reads grants, role members and restriction rules from the item's SQL
    /// endpoint.
    #[cfg(not(target_arch = "wasm32"))]
    fn ask_sql_access(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        self.resolve_endpoint_connection(key.clone(), cx, move |this, conn, cx| {
            if this.panels.governance.access_item.as_ref() != Some(&key) {
                return;
            }
            this.panels.governance.rev += 1;
            let conn = match conn {
                Ok(conn) => conn,
                Err(why) => {
                    let text = endpoint::unavailable_text(&why);
                    if let Load::Ready(data) = &mut this.panels.governance.access {
                        for probe in SqlProbe::ALL {
                            data.restrictions
                                .checks
                                .push((CheckKind::Sql(probe), CheckState::NotRead));
                        }
                        data.sql_unavailable = Some(text);
                    }
                    return;
                }
            };
            if let Load::Ready(data) = &mut this.panels.governance.access {
                data.waiting = 2 + SqlProbe::ALL.len();
            }
            let cap = GRANT_LIMIT + 1;
            this.ask_sql(Asked::Grants, &conn, GRANTS_SQL.to_string(), cap, cx);
            this.ask_sql(Asked::Members, &conn, MEMBERS_SQL.to_string(), cap, cx);
            for probe in SqlProbe::ALL {
                this.ask_sql(
                    Asked::Probe(probe),
                    &conn,
                    probe.sql().to_string(),
                    PROBE_ROWS,
                    cx,
                );
            }
        });
    }

    pub(super) fn apply_access_reply(&mut self, what: Asked, reply: Result<RowSet, String>) {
        let Load::Ready(data) = &mut self.panels.governance.access else {
            return;
        };
        data.waiting = data.waiting.saturating_sub(1);
        match what {
            Asked::Probe(probe) => data.restrictions.add_sql(probe, reply),
            Asked::Grants => {
                data.grants = Some(reply.and_then(|r| parse_grants(&r)).map(|(grants, whole)| {
                    (
                        SqlAccess {
                            grants,
                            members: Vec::new(),
                        },
                        whole,
                    )
                }));
            }
            Asked::Members => {
                data.members = Some(reply.and_then(|r| parse_members(&r)).map(
                    |(members, whole)| {
                        (
                            SqlAccess {
                                grants: Vec::new(),
                                members,
                            },
                            whole,
                        )
                    },
                ));
            }
            Asked::Audit { .. } => {}
        }
        // Both halves decide the layer: one that failed leaves the other
        // on show and marks the layer incomplete.
        if let (Some(grants), Some(members)) = (&data.grants, &data.members) {
            data.reads.sql = match (grants, members) {
                (Err(e), Err(_)) => Layer::Failed(AccessFailure {
                    kind: sqlly_fabric::ListingFailure::Other,
                    code: None,
                    request_id: None,
                    message: e.clone(),
                }),
                _ => {
                    let half = |r: &Result<(SqlAccess, bool), String>| r.clone().ok();
                    let (g, m) = (half(grants), half(members));
                    Layer::Ready {
                        complete: g.as_ref().is_some_and(|g| g.1)
                            && m.as_ref().is_some_and(|m| m.1),
                        value: SqlAccess {
                            grants: g.map(|g| g.0.grants).unwrap_or_default(),
                            members: m.map(|m| m.0.members).unwrap_or_default(),
                        },
                    }
                }
            };
            data.security = item_security(&data.reads);
        }
    }

    pub(super) fn render_item_access(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.governance;
        if self.state.selected.is_none() {
            return self.governance_empty(
                false,
                "fabric_studio.governance.pick_item_title",
                "fabric_studio.governance.pick_item_body",
            );
        }
        // What was read for another item is not shown under this one's name.
        if panel.access_item != self.state.selected {
            return self.governance_empty(
                false,
                "fabric_studio.governance.access_empty_title",
                "fabric_studio.governance.access_empty_body",
            );
        }
        let data = match &panel.access {
            Load::Ready(data) => data,
            Load::Failed(f) => {
                return self.render_failure(f, RetryTarget::Panel(Section::Governance), cx);
            }
            other => {
                return self.governance_empty(
                    other.is_loading(),
                    "fabric_studio.governance.access_empty_title",
                    "fabric_studio.governance.access_empty_body",
                );
            }
        };
        let security = &data.security;
        let mut col = div()
            .flex()
            .flex_col()
            .child(observed(security.source, security.observed_at));
        if data.waiting > 0 {
            col = col.child(note(false, t("fabric_studio.governance.sql_reading")));
        }
        if let Some(why) = &data.sql_unavailable {
            col = col.child(note(
                true,
                tf(
                    "fabric_studio.governance.sql_unavailable",
                    &[("reason", why.as_str())],
                ),
            ));
        }
        if !security.gaps.is_empty() {
            col = col.child(heading(t("fabric_studio.governance.gaps_title")));
            for (ix, gap) in security.gaps.iter().enumerate() {
                let refused = matches!(gap, Gap::NotRead(_) | Gap::Failed(..) | Gap::CutShort(_));
                let mut row = note(refused, gap_text(gap));
                if let Gap::Failed(kind, f) = gap
                    && let Some(mut error) = f.code.as_deref().and_then(ServiceError::parse)
                {
                    error.request_id = f.request_id.clone();
                    if *kind == LayerKind::ItemPermissions {
                        // The code alone does not say it was an admin call.
                        error.url = Some(format!("{}/admin/", sqlly_fabric::rest::FABRIC_API_BASE));
                    }
                    row = row.child(
                        Button::new(("fabric-governance-why", ix))
                            .xsmall()
                            .ghost()
                            .label(t("fabric_studio.governance.why_button"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.explain_error(Some(error.clone()), cx)
                            })),
                    );
                }
                col = col.child(row);
            }
        }

        col = col
            .child(heading(tf(
                "fabric_studio.governance.principals_title",
                &[("count", security.principals.len().to_string().as_str())],
            )))
            .child(note(
                false,
                t("fabric_studio.governance.item_only_explained"),
            ))
            .child(self.governance_filter());
        let sig = self.governance_sig();
        let needle = sig.2.clone();
        col = col.child(grid(&panel.principals, sig, cx, || {
            principal_rows(security, &needle)
        }));
        if security.principals.iter().any(|p| p.has_deny) {
            col = col.child(note(false, t("fabric_studio.governance.deny_note")));
        }
        self.render_restrictions(col, data, cx).into_any_element()
    }

    fn render_restrictions(&self, col: Div, data: &AccessData, cx: &mut Context<Self>) -> Div {
        let report = &data.restrictions;
        let mut col = col.child(heading(t("fabric_studio.governance.restrictions_title")));
        if data.waiting > 0 {
            return col.child(note(false, t("fabric_studio.governance.sql_reading")));
        }
        col = col.child(match report.verdict() {
            Verdict::MayBeRestricted => {
                note(true, t("fabric_studio.governance.verdict_restricted"))
            }
            Verdict::NothingFound { .. } => {
                note(false, t("fabric_studio.governance.verdict_nothing_found"))
            }
            Verdict::NotChecked if report.checks.is_empty() => {
                note(false, t("fabric_studio.governance.verdict_not_applicable"))
            }
            Verdict::NotChecked => note(true, t("fabric_studio.governance.verdict_not_checked")),
        });
        if !report.evidence.is_empty() {
            let sig = (
                self.panels.governance.rev,
                crate::localization::chrome_revision(),
                String::new(),
            );
            col = col.child(grid(&self.panels.governance.evidence, sig, cx, || {
                evidence_rows(report)
            }));
        }
        for (kind, state) in &report.checks {
            let what = check_word(*kind);
            col = match state {
                CheckState::Read => col,
                CheckState::NotRead => col.child(note(
                    true,
                    tf(
                        "fabric_studio.governance.gap_not_read",
                        &[("source", what.as_str())],
                    ),
                )),
                CheckState::Failed(reason) => col.child(note(
                    true,
                    tf(
                        "fabric_studio.governance.gap_failed",
                        &[("source", what.as_str()), ("reason", reason.as_str())],
                    ),
                )),
            };
        }
        col
    }
}
