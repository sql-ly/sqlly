//! Interactive Desktop Approval Modal for MCP write proposals.
//!
//! Displays the proposed SQL, connection/database/client metadata, a live
//! auto-expire countdown, a blast-radius risk badge, asynchronous `COUNT(*)` /
//! `EXPLAIN` preflight estimates, and transactional dry-run simulation results
//! before the user approves once, approves a 15-minute session, or denies with
//! an optional reason.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Task,
    Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::DatabaseType;
use sqlly_services::mcp::ddl_impact::ImpactRisk;
use sqlly_services::mcp::proposals::{PROPOSAL_TTL_SECS, Proposal};
use sqlly_services::mcp::simulate::WriteSimulationResult;
use uuid::Uuid;

use crate::dialog::{Dialog, DialogFrame};
use crate::mcp_preflight::{Preflight, preflight_summary};
use crate::mutation_review::{self, ChangeType};
use crate::theme::Theme;

/// Default duration for "Approve Session (15m)".
pub const APPROVAL_SESSION_DURATION_SECS: u64 = 900;

#[derive(Debug, Clone)]
pub enum McpApprovalModalEvent {
    ApproveOnce {
        proposal_id: Uuid,
        sql: String,
    },
    ApproveSession {
        proposal_id: Uuid,
        sql: String,
        duration_secs: u64,
    },
    Deny {
        proposal_id: Uuid,
        reason: Option<String>,
    },
    Dismiss,
}

impl EventEmitter<McpApprovalModalEvent> for McpApprovalModalView {}

/// What the window says about a trial run: how it ended, then what that means
/// for the data.
fn simulation_texts(sim: &WriteSimulationResult) -> Vec<String> {
    if let Some(error) = &sim.error {
        let failed =
            crate::localization::format("mcp.approval.simulation_error", &[("error", error)]);
        // Without `supported` nothing was sent.
        let unconfirmed = (sim.supported && !sim.rolled_back)
            .then(|| crate::localization::text("mcp.approval.simulation_unconfirmed_note"));
        return std::iter::once(failed).chain(unconfirmed).collect();
    }
    if !sim.supported {
        return vec![crate::localization::text(
            "mcp.approval.simulation_unsupported",
        )];
    }
    let duration = sim.duration_ms.to_string();
    let summary = match sim.affected_rows {
        Some(rows) => crate::localization::format(
            "mcp.approval.simulation_affected_rows",
            &[("rows", &rows.to_string()), ("duration_ms", &duration)],
        ),
        None => crate::localization::format(
            "mcp.approval.simulation_succeeded_unknown_rows",
            &[("duration_ms", &duration)],
        ),
    };
    let note = crate::localization::text("mcp.approval.simulation_rolled_back_note");
    vec![summary, note]
}

/// Compute an initial blast-radius risk tier (`Low` / `Medium` / `High`) and
/// optional target table name from the SQL statement shape.
pub fn assess_blast_radius(db: DatabaseType, sql: &str) -> (ImpactRisk, Option<String>) {
    let trimmed = sql.trim();
    let table = extract_target_table(trimmed);

    if !sqlly_intel::query::safety::is_single_statement_for(db, trimmed) {
        return (ImpactRisk::High, table);
    }

    let words = extract_leading_keywords(trimmed, 4);
    let lead = words.first().map(String::as_str).unwrap_or("");
    let second = words.get(1).map(String::as_str).unwrap_or("");

    if matches!(lead, "DROP" | "TRUNCATE" | "GRANT" | "REVOKE") {
        return (ImpactRisk::High, table);
    }
    if lead == "ALTER" && words.iter().any(|w| w == "DROP") {
        return (ImpactRisk::High, table);
    }

    if let Some(analysis) = mutation_review::analyze_for(db, trimmed) {
        if analysis.has_dangerous_unbounded_change() || analysis.always_confirm {
            return (ImpactRisk::High, table);
        }
        if analysis
            .statements
            .iter()
            .any(|s| matches!(s.change_type, ChangeType::Truncate))
        {
            return (ImpactRisk::High, table);
        }
        if analysis.statements.iter().any(|s| {
            matches!(
                s.change_type,
                ChangeType::Delete | ChangeType::Update | ChangeType::Merge
            )
        }) {
            return (ImpactRisk::Medium, table);
        }
        if analysis
            .statements
            .iter()
            .any(|s| matches!(s.change_type, ChangeType::Insert))
        {
            return (ImpactRisk::Low, table);
        }
    }

    if matches!(lead, "ALTER" | "CREATE" | "RENAME")
        || (lead == "WITH" && matches!(second, "RECURSIVE"))
    {
        return (ImpactRisk::Medium, table);
    }

    (ImpactRisk::Low, table)
}

fn escalate_risk_for_rows(current: ImpactRisk, rows: u64) -> ImpactRisk {
    if rows >= 1_000 {
        ImpactRisk::High
    } else if rows >= 100 && current == ImpactRisk::Low {
        ImpactRisk::Medium
    } else {
        current
    }
}

fn extract_leading_keywords(sql: &str, max_words: usize) -> Vec<String> {
    let mut words = Vec::with_capacity(max_words);
    let mut current = String::new();
    for ch in sql.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch.to_ascii_uppercase());
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
            if words.len() >= max_words {
                break;
            }
        }
    }
    if !current.is_empty() && words.len() < max_words {
        words.push(current);
    }
    words
}

fn extract_target_table(sql: &str) -> Option<String> {
    let tokens: Vec<&str> = sql
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c| matches!(c, '(' | ')' | ';')))
        .filter(|tok| !tok.is_empty())
        .collect();
    let mut idx = 0;
    while idx < tokens.len() {
        let upper = tokens[idx].to_ascii_uppercase();
        let next = tokens.get(idx + 1).copied();
        match upper.as_str() {
            "UPDATE" => {
                if let Some(t) = next {
                    let t_up = t.to_ascii_uppercase();
                    if t_up == "ONLY" {
                        return tokens.get(idx + 2).map(|s| (*s).to_string());
                    }
                    return Some(t.to_string());
                }
            }
            "INTO" | "FROM" | "TABLE" => {
                if let Some(t) = next {
                    let t_up = t.to_ascii_uppercase();
                    if t_up == "IF" {
                        // e.g. DROP TABLE IF EXISTS foo
                        if tokens
                            .get(idx + 2)
                            .is_some_and(|w| w.eq_ignore_ascii_case("EXISTS"))
                        {
                            return tokens.get(idx + 3).map(|s| (*s).to_string());
                        }
                        if tokens
                            .get(idx + 2)
                            .is_some_and(|w| w.eq_ignore_ascii_case("NOT"))
                        {
                            return tokens.get(idx + 4).map(|s| (*s).to_string());
                        }
                    }
                    if t_up == "ONLY" {
                        return tokens.get(idx + 2).map(|s| (*s).to_string());
                    }
                    return Some(t.to_string());
                }
            }
            "TRUNCATE" => {
                if let Some(t) = next {
                    if t.eq_ignore_ascii_case("TABLE") {
                        return tokens.get(idx + 2).map(|s| (*s).to_string());
                    }
                    return Some(t.to_string());
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

/// Format remaining seconds until expiration as `Mm Ss` or `Ss`.
pub fn format_remaining_countdown(remaining_secs: i64) -> String {
    let secs = remaining_secs.max(0);
    let mins = secs / 60;
    let rem = secs % 60;
    if mins > 0 {
        format!("{mins}m {rem:02}s")
    } else {
        format!("{rem}s")
    }
}

pub struct McpApprovalModalView {
    proposal_id: Uuid,
    connection_name: String,
    database: Option<String>,
    client_name: Option<String>,
    sql: String,
    expires_at: DateTime<Utc>,
    blast_radius: ImpactRisk,
    target_table: Option<String>,
    preflight_loading: bool,
    preflight: Option<Preflight>,
    simulation_loading: bool,
    simulation: Option<WriteSimulationResult>,
    /// Whether "approve for 15 minutes" is offered.
    allow_session: bool,
    denial_reason_input: Entity<InputState>,
    denial_reason: String,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    _countdown_task: Task<()>,
}

impl McpApprovalModalView {
    pub fn new(
        proposal: &Proposal,
        connection_name: String,
        db_type: DatabaseType,
        allow_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sql = proposal.sql.clone().unwrap_or_default();
        let created_at = DateTime::parse_from_rfc3339(&proposal.created_at)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        let expires_at = created_at + chrono::Duration::seconds(PROPOSAL_TTL_SECS as i64);
        let (blast_radius, target_table) = assess_blast_radius(db_type, &sql);

        let denial_reason_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "mcp.approval.deny_reason_placeholder",
            ))
        });

        cx.subscribe_in(
            &denial_reason_input,
            window,
            |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.denial_reason = state.read(cx).value().to_string();
                }
            },
        )
        .detach();

        let countdown_task = cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep_going = view
                    .update(cx, |this, cx| {
                        let remaining = (this.expires_at - Utc::now()).num_seconds();
                        cx.notify();
                        remaining > 0
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });

        Self {
            proposal_id: proposal.id,
            connection_name,
            database: proposal.database.clone().filter(|d| !d.is_empty()),
            client_name: proposal.client.clone().filter(|c| !c.is_empty()),
            sql,
            expires_at,
            blast_radius,
            target_table,
            preflight_loading: true,
            preflight: None,
            simulation_loading: true,
            simulation: None,
            allow_session,
            denial_reason_input,
            denial_reason: String::new(),
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new_auto(Theme::scaled(640.0)),
            _countdown_task: countdown_task,
        }
    }

    #[cfg(test)]
    pub(crate) fn simulation_shown(&self) -> Option<Vec<String>> {
        self.simulation.as_ref().map(simulation_texts)
    }

    pub fn proposal_id(&self) -> Uuid {
        self.proposal_id
    }

    pub fn set_preflight(&mut self, preflight: Preflight, cx: &mut Context<Self>) {
        if let Some(rows) = preflight.estimated_rows {
            self.blast_radius = escalate_risk_for_rows(self.blast_radius, rows);
        }
        self.preflight = Some(preflight);
        self.preflight_loading = false;
        cx.notify();
    }

    pub fn set_simulation(&mut self, simulation: WriteSimulationResult, cx: &mut Context<Self>) {
        if let Some(rows) = simulation.affected_rows {
            self.blast_radius = escalate_risk_for_rows(self.blast_radius, rows);
        }
        self.simulation = Some(simulation);
        self.simulation_loading = false;
        cx.notify();
    }

    fn remaining_secs(&self) -> i64 {
        (self.expires_at - Utc::now()).num_seconds()
    }

    fn risk_badge(&self) -> gpui::Div {
        let s = Theme::scaled;
        let (fill, label_key) = match self.blast_radius {
            ImpactRisk::Low => (Theme::success(), "mcp.approval.risk_low"),
            ImpactRisk::Medium => (Theme::warning(), "mcp.approval.risk_medium"),
            ImpactRisk::High => (Theme::error(), "mcp.approval.risk_high"),
        };
        div()
            .px(px(s(8.0)))
            .py(px(s(2.0)))
            .rounded(px(s(4.0)))
            .bg(fill)
            .text_color(Theme::ink_on(fill))
            .text_size(px(Theme::font_size_ratio(0.76)))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(crate::localization::text(label_key))
    }

    fn expiry_badge(&self, remaining_secs: i64) -> gpui::Div {
        let s = Theme::scaled;
        let expired = remaining_secs <= 0;
        let label = if expired {
            crate::localization::text("mcp.approval.expired")
        } else {
            crate::localization::format(
                "mcp.approval.expires_in",
                &[("remaining", &format_remaining_countdown(remaining_secs))],
            )
        };
        let (bg, fg) = if expired {
            (Theme::error(), Theme::ink_on(Theme::error()))
        } else if remaining_secs <= 60 {
            (Theme::warning(), Theme::ink_on(Theme::warning()))
        } else {
            (Theme::panel_bg(), Theme::text_dim())
        };
        div()
            .px(px(s(8.0)))
            .py(px(s(2.0)))
            .rounded(px(s(4.0)))
            .border_1()
            .border_color(if expired || remaining_secs <= 60 {
                bg
            } else {
                Theme::border()
            })
            .bg(bg)
            .text_color(fg)
            .text_size(px(Theme::font_size_ratio(0.76)))
            .child(label)
    }

    fn render_simulation_body(&self) -> gpui::Div {
        let s = Theme::scaled;
        if self.simulation_loading {
            return div()
                .text_size(px(Theme::font_size_ratio(0.80)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text("mcp.approval.simulation_loading"));
        }

        let Some(sim) = &self.simulation else {
            return div()
                .text_size(px(Theme::font_size_ratio(0.80)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(
                    "mcp.approval.simulation_unsupported",
                ));
        };

        let texts = simulation_texts(sim);
        if sim.error.is_some() {
            return div()
                .p(px(s(8.0)))
                .rounded(px(s(5.0)))
                .border_1()
                .border_color(Theme::error())
                .bg(Theme::bg())
                .text_size(px(Theme::font_size_ratio(0.80)))
                .text_color(Theme::error())
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .children(texts.into_iter().map(|text| div().child(text)));
        }

        if !sim.supported {
            return div()
                .text_size(px(Theme::font_size_ratio(0.80)))
                .text_color(Theme::text_dim())
                .children(texts);
        }

        let mut texts = texts.into_iter();
        let mut container = div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::success())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .children(texts.next()),
            )
            .children(texts.map(|note| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::text_dim())
                    .child(note)
            }));

        if !sim.sample_rows.is_empty() {
            let header = sim.sample_columns.join(" | ");
            let mut lines = Vec::new();
            if !header.is_empty() {
                lines.push(header);
            }
            for row in sim.sample_rows.iter().take(5) {
                lines.push(row.join(" | "));
            }
            container = container
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.75)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "mcp.approval.simulation_sample_rows_label",
                        )),
                )
                .child(
                    div()
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.76)))
                        .text_color(Theme::text())
                        .bg(Theme::bg())
                        .border_1()
                        .border_color(Theme::border())
                        .rounded(px(s(4.0)))
                        .p(px(s(6.0)))
                        .max_h(px(s(110.0)))
                        .overflow_hidden()
                        .child(lines.join("\n")),
                );
        }

        container
    }
}

impl Render for McpApprovalModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let remaining_secs = self.remaining_secs();
        let expired = remaining_secs <= 0;
        let proposal_id = self.proposal_id;
        let sql_once = self.sql.clone();
        let sql_session = self.sql.clone();

        let preflight_line = if self.preflight_loading {
            crate::localization::text("mcp.approval.preflight_loading")
        } else if let Some(preflight) = &self.preflight {
            preflight_summary(preflight)
        } else {
            crate::localization::text("mcp.preflight.estimate_unavailable")
        };

        let mut meta_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(10.0)))
            .text_size(px(Theme::font_size_ratio(0.82)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(4.0)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text("mcp.approval.connection_label")),
                    )
                    .child(
                        div()
                            .text_color(Theme::text())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.connection_name.clone()),
                    ),
            );

        if let Some(db) = &self.database {
            meta_row = meta_row.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(4.0)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text("mcp.approval.database_label")),
                    )
                    .child(div().text_color(Theme::text()).child(db.clone())),
            );
        }

        if let Some(client) = &self.client_name {
            meta_row = meta_row.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(4.0)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text("mcp.approval.client_label")),
                    )
                    .child(div().text_color(Theme::text()).child(client.clone())),
            );
        }

        let badges_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(s(8.0)))
            .child(meta_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(self.risk_badge())
                    .child(self.expiry_badge(remaining_secs)),
            );

        let mut sql_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("mcp.approval.sql_label")),
            );
        if let Some(table) = &self.target_table {
            sql_header = sql_header.child(
                div()
                    .px(px(s(6.0)))
                    .py(px(s(1.0)))
                    .rounded(px(s(3.0)))
                    .bg(Theme::panel_bg())
                    .border_1()
                    .border_color(Theme::border())
                    .text_size(px(Theme::font_size_ratio(0.75)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "mcp.approval.target_table",
                        &[("table", table)],
                    )),
            );
        }

        let sql_block = div()
            .id("mcp-approval-sql")
            .font_family(Theme::editor_font_family())
            .text_size(px(Theme::font_size_ratio(0.82)))
            .text_color(Theme::text())
            .bg(Theme::panel_bg())
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(6.0)))
            .p(px(s(10.0)))
            .max_h(px(s(180.0)))
            .overflow_y_scroll()
            .child(self.sql.clone());

        let preflight_card = div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .bg(Theme::panel_bg())
            .border_1()
            .border_color(Theme::border())
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(crate::localization::text(
                        "mcp.approval.preflight_section_title",
                    )),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::text_dim())
                    .child(preflight_line),
            )
            .child(self.render_simulation_body());

        let denial_section = div()
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("mcp.approval.deny_reason_label")),
            )
            .child(Input::new(&self.denial_reason_input).small());

        let focus_handle = self.focus_handle.clone();
        Dialog::new("mcp-approval-modal", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("mcp.approval.title"))
            .use_default_close(false)
            .dismiss_on_scrim_click(false)
            .key_context("McpApprovalModal")
            .track_focus(&focus_handle)
            .on_close(|_this, _window, cx| cx.emit(McpApprovalModalEvent::Dismiss))
            .child(badges_row)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(4.0)))
                    .child(sql_header)
                    .child(sql_block),
            )
            .child(preflight_card)
            .child(denial_section)
            .button(
                Button::new("mcp-approval-deny")
                    .danger()
                    .ghost()
                    .label(crate::localization::text("mcp.approval.deny_button"))
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        let trimmed = this.denial_reason.trim();
                        let reason = (!trimmed.is_empty()).then(|| trimmed.to_string());
                        cx.emit(McpApprovalModalEvent::Deny {
                            proposal_id,
                            reason,
                        });
                    })),
            )
            .button(
                Button::new("mcp-approval-session")
                    .disabled(expired || !self.allow_session)
                    .label(crate::localization::text(
                        "mcp.approval.approve_session_button",
                    ))
                    .on_click(cx.listener(move |_this, _, _window, cx| {
                        if !expired {
                            cx.emit(McpApprovalModalEvent::ApproveSession {
                                proposal_id,
                                sql: sql_session.clone(),
                                duration_secs: APPROVAL_SESSION_DURATION_SECS,
                            });
                        }
                    })),
            )
            .button(
                Button::new("mcp-approval-once")
                    .primary()
                    .disabled(expired)
                    .label(crate::localization::text(
                        "mcp.approval.approve_once_button",
                    ))
                    .on_click(cx.listener(move |_this, _, _window, cx| {
                        if !expired {
                            cx.emit(McpApprovalModalEvent::ApproveOnce {
                                proposal_id,
                                sql: sql_once.clone(),
                            });
                        }
                    })),
            )
            .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blast_radius_classifies_statements() {
        assert_eq!(
            assess_blast_radius(
                DatabaseType::Postgres,
                "INSERT INTO logs (msg) VALUES ('ok')"
            ),
            (ImpactRisk::Low, Some("logs".into()))
        );
        assert_eq!(
            assess_blast_radius(
                DatabaseType::Postgres,
                "UPDATE users SET active = false WHERE id = 42"
            ),
            (ImpactRisk::Medium, Some("users".into()))
        );
        assert_eq!(
            assess_blast_radius(DatabaseType::Postgres, "DELETE FROM users"),
            (ImpactRisk::High, Some("users".into()))
        );
        assert_eq!(
            assess_blast_radius(DatabaseType::Postgres, "DROP TABLE IF EXISTS legacy_orders"),
            (ImpactRisk::High, Some("legacy_orders".into()))
        );
        assert_eq!(
            assess_blast_radius(DatabaseType::Postgres, "TRUNCATE TABLE audit_tmp"),
            (ImpactRisk::High, Some("audit_tmp".into()))
        );
    }

    /// The window has one text, which it shows and which it approves. For a
    /// change in parentheses that is the whole statement, at high risk where
    /// a part has no WHERE, whatever the rest of it looks like.
    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_statement_with_a_change_inside_is_shown_whole(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let sql = "SELECT 0;\nWITH a AS (\n  DELETE FROM t RETURNING id\n)\nUPDATE u SET x = 1 WHERE id = 1;";
        for sql in [sql, sql.trim_start_matches("SELECT 0;\n")] {
            for db in [
                DatabaseType::Postgres,
                DatabaseType::SqlServer,
                DatabaseType::DuckDb,
                DatabaseType::LibSql,
            ] {
                let proposal = sqlly_services::mcp::proposals::new_proposal_with_client(
                    sqlly_services::mcp::proposals::ProposalKind::Write,
                    Uuid::new_v4(),
                    None,
                    Some(sql.to_string()),
                    None,
                );
                // As it comes from the MCP server, through its file.
                let stored = serde_json::to_string(&proposal).unwrap();
                let proposal: Proposal = serde_json::from_str(&stored).unwrap();
                let (view, cx) = cx.add_window_view(|window, cx| {
                    McpApprovalModalView::new(&proposal, "c".into(), db, false, window, cx)
                });
                view.read_with(cx, |view, _| {
                    assert_eq!(view.sql, sql, "{db:?}");
                    assert_eq!(view.blast_radius, ImpactRisk::High, "{db:?}");
                });
            }
        }
    }

    #[test]
    fn a_trial_run_is_shown_with_what_it_means_for_the_data() {
        let text = |key: &str| -> String {
            match key {
                "rolled back" => {
                    crate::localization::text("mcp.approval.simulation_rolled_back_note")
                }
                _ => crate::localization::text("mcp.approval.simulation_unconfirmed_note"),
            }
        };
        let mut sim = WriteSimulationResult {
            supported: true,
            rolled_back: true,
            affected_rows: Some(3),
            error: None,
            sample_columns: Vec::new(),
            sample_rows: Vec::new(),
            notes: Vec::new(),
            duration_ms: 1,
        };
        assert_eq!(simulation_texts(&sim)[1..], [text("rolled back")]);
        sim.affected_rows = None;
        assert_eq!(simulation_texts(&sim)[1..], [text("rolled back")]);
        sim.rolled_back = false;
        sim.error = Some("the connection was lost".into());
        let shown = simulation_texts(&sim);
        assert!(shown[0].contains("the connection was lost"), "{shown:?}");
        assert_eq!(shown[1..], [text("unconfirmed")]);
        // Nothing was sent.
        sim.supported = false;
        assert_eq!(simulation_texts(&sim).len(), 1);
    }

    #[test]
    fn countdown_formats_minutes_and_seconds() {
        assert_eq!(format_remaining_countdown(599), "9m 59s");
        assert_eq!(format_remaining_countdown(60), "1m 00s");
        assert_eq!(format_remaining_countdown(42), "42s");
        assert_eq!(format_remaining_countdown(-5), "0s");
    }
}
